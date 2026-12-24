//! Running git in a repository whose files somebody else may write
//! (src/tools/git/repo-config.ts and the leading options of
//! src/security/git-hardening.ts).
//!
//! A repository's own configuration can name programs git starts: hooks,
//! fsmonitor, filters, drivers, helpers. git runs outside the shell sandbox,
//! so every run switches those off on the command line ([`trusted_args`]):
//! the operator's global and system values stay, and a repository setting no
//! option can switch off refuses the run. git reads a submodule's
//! configuration too while it works on the repository around it, so the
//! repositories nested in this one count as well.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use octipus_models::js;
use regress::Regex;

/// `HARDENED_GIT_ARGS`: leading options on every git run in a repository
/// this server does not trust.
const HARDENED_GIT: [&str; 13] = [
    "--no-pager",
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.pager=cat",
    "-c",
    "core.editor=true",
    "-c",
    "sequence.editor=true",
    "-c",
    "protocol.ext.allow=never",
];

fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

struct Patterns {
    refused_key: Regex,
    rerouting_key: Regex,
    credential_helper: Regex,
    filter_part: Regex,
    interactive: Regex,
    single: Vec<(Regex, &'static str)>,
}

// `[^]`, not `.`: a subsection name may hold a carriage return or U+2028.
static RE: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    refused_key: re(
        r"^(?:core\.(?:gitproxy|alternaterefscommand)|remote\.[^]+\.(?:vcs|uploadpack|receivepack)|gpg\.ssh\.defaultkeycommand|hook\.[^]+\.(?:command|event))$",
        "",
    ),
    rerouting_key: re(
        r"^(?:https?\.proxy|http\.[^]+\.proxy|http\.(?:[^]+\.)?curloptresolve|remote\.[^]+\.(?:proxy|proxyauthmethod|vcs)|core\.gitproxy|protocol\.[^]+|ssh\.variant|fetch\.recursesubmodules|rebase\.[^]+|push\.gpgsign)$",
        "",
    ),
    credential_helper: re(r"^credential(?:\.[^]+)?\.helper$", ""),
    filter_part: re(r"^filter\.([^]+)\.(clean|smudge|process|required)$", ""),
    interactive: re(r"^i(?:nteractive)?$", "i"),
    single: [
        (r"^core\.sshcommand$", "ssh"),
        (r"^core\.askpass$", ""),
        (r"^gpg\.program$", "gpg"),
        (r"^gpg\.openpgp\.program$", "gpg"),
        (r"^gpg\.x509\.program$", "gpgsm"),
        (r"^gpg\.ssh\.program$", "ssh-keygen"),
        (r"^submodule\.[^]+\.update$", "checkout"),
        (r"^submodule\.recurse$", "false"),
        (r"^merge\.[^]+\.driver$", ""),
        (r"^interactive\.difffilter$", ""),
    ]
    .into_iter()
    .map(|(p, d)| (re(p, ""), d))
    .collect(),
});

fn matches(re: &Regex, text: &str) -> bool {
    re.find(text).is_some()
}

/// One line of `git config --list --show-scope`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    pub scope: String,
    pub key: String,
    pub value: String,
}

/// `git config --list --show-scope -z` as entries: records are
/// `scope NUL key LF value NUL` (a bare key has no LF). Keys lower-cased as git
/// normalises them (section and variable; a subsection kept as written).
///
/// `-z` is required: in the line-based listing a value containing a newline
/// (`"x\nglobal\tcredential.helper=…"` in `.git/config`) forges a whole
/// operator-scope line, which `neutralizing_args` then puts back as the
/// operator's own program. Node's line parser has the same flaw.
#[must_use]
pub fn parse_config_listing(listing: &str) -> Vec<ConfigEntry> {
    let mut parts = listing.split('\0');
    let mut out = Vec::new();
    while let (Some(scope), Some(kv)) = (parts.next(), parts.next()) {
        let (key, value) = kv.split_once('\n').unwrap_or((kv, ""));
        if scope.is_empty() || key.is_empty() {
            continue;
        }
        out.push(ConfigEntry {
            scope: scope.to_owned(),
            key: lower_key(key),
            value: value.to_owned(),
        });
    }
    out
}

fn lower_key(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) if first != last => format!(
            "{}{}{}",
            key[..first].to_lowercase(),
            &key[first..last],
            key[last..].to_lowercase()
        ),
        _ => key.to_lowercase(),
    }
}

fn repo_scope(e: &ConfigEntry) -> bool {
    e.scope == "local" || e.scope == "worktree"
}

fn unique_keys<'a>(entries: impl Iterator<Item = &'a ConfigEntry>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in entries {
        if !out.contains(&e.key) {
            out.push(e.key.clone());
        }
    }
    out
}

/// `refusedKeys`: repository-scope keys that run a program and that no `-c`
/// switches off: `uploadpack`/`receivepack` take the FIRST value, and `-c`
/// cannot spell a name that holds `=` or is not UTF-8.
#[must_use]
pub fn refused_keys(entries: &[ConfigEntry]) -> Vec<String> {
    unique_keys(entries.iter().filter(|e| {
        repo_scope(e)
            && (matches(&RE.refused_key, &e.key)
                || (e.key.contains(['=', char::REPLACEMENT_CHARACTER])
                    && (matches(&RE.credential_helper, &e.key)
                        || matches(&RE.filter_part, &e.key)
                        || RE.single.iter().any(|(p, _)| matches(p, &e.key)))))
    }))
}

/// `reroutingRepoConfig`: repository-scope keys that can reroute a network
/// run around the egress policy.
#[must_use]
pub fn rerouting_repo_config(entries: &[ConfigEntry]) -> Vec<String> {
    unique_keys(
        entries
            .iter()
            .filter(|e| repo_scope(e) && matches(&RE.rerouting_key, &e.key)),
    )
}

/// `neutralizingArgs`: the `-c` options that neutralise the repository's
/// program-running settings, the operator's own values put back.
#[must_use]
pub fn neutralizing_args(entries: &[ConfigEntry]) -> Vec<String> {
    let operator = |key: &str| -> Vec<&str> {
        entries
            .iter()
            .filter(|e| (e.scope == "system" || e.scope == "global") && e.key == key)
            .map(|e| e.value.as_str())
            .collect()
    };
    let mut args = Vec::new();
    let mut c = |key: &str, value: &str| {
        args.push("-c".to_owned());
        args.push(format!("{key}={value}"));
    };
    let mut done: Vec<&str> = Vec::new();
    for e in entries.iter().filter(|e| repo_scope(e)) {
        let key = e.key.as_str();
        if done.contains(&key) {
            continue;
        }
        // A list: an empty value resets it, the operator's helpers follow.
        if matches(&RE.credential_helper, key) {
            done.push(key);
            c(key, "");
            for value in operator(key) {
                c(key, value);
            }
            continue;
        }
        // A filter part the repository sets is emptied (a `required` one made
        // not required), so its filter is absent; the operator's value wins.
        if let Some(m) = RE.filter_part.find(key) {
            done.push(key);
            let part = m.group(2).map_or("", |r| &key[r]);
            let fallback = if part == "required" { "false" } else { "" };
            c(key, operator(key).last().copied().unwrap_or(fallback));
            continue;
        }
        if key == "pull.rebase" {
            done.push(key);
            let interactive = entries
                .iter()
                .filter(|x| repo_scope(x))
                .any(|x| x.key == key && matches(&RE.interactive, js::trim(&x.value)));
            if interactive {
                c(key, operator(key).last().copied().unwrap_or("false"));
            }
            continue;
        }
        if let Some((_, default)) = RE.single.iter().find(|(p, _)| matches(p, key)) {
            done.push(key);
            c(key, operator(key).last().copied().unwrap_or(default));
        }
    }
    args
}

/// `rest` after the leading options of every run ([`HARDENED_GIT`]).
#[must_use]
pub fn hardened(rest: impl IntoIterator<Item = String>) -> Vec<String> {
    HARDENED_GIT
        .iter()
        .map(|s| (*s).to_owned())
        .chain(rest)
        .collect()
}

/// Repositories nested deeper than this are refused, not followed.
const MAX_NESTING: usize = 8;

/// The repositories git enters from the one at `top` (none outside a
/// repository): those checked out where its index records a submodule,
/// theirs included.
///
/// # Errors
/// An index cannot be read, or nesting beyond [`MAX_NESTING`].
pub fn nested_repositories(top: &str) -> Result<Vec<String>, String> {
    let list = hardened(["ls-files", "--stage", "-z", "--", ":/"].map(String::from));
    let mut found = Vec::new();
    // Outside a repository there is no index to list.
    if output(&hardened(["rev-parse", "--git-dir"].map(String::from)), top).is_err() {
        return Ok(found);
    }
    let mut level = vec![top.to_owned()];
    for _ in 0..=MAX_NESTING {
        let mut next = Vec::new();
        for dir in &level {
            for entry in output(&list, dir)?.split('\0') {
                let Some((_, path)) = entry
                    .split_once('\t')
                    .filter(|_| entry.starts_with("160000 "))
                else {
                    continue;
                };
                if path.contains(char::REPLACEMENT_CHARACTER) {
                    return Err(format!("The path of submodule {path} is not UTF-8"));
                }
                let path = Path::new(dir).join(path);
                if path.join(".git").symlink_metadata().is_ok() {
                    next.push(path.to_string_lossy().into_owned());
                }
            }
        }
        if next.is_empty() {
            return Ok(found);
        }
        found.extend(next.iter().cloned());
        level = next;
    }
    Err(format!("The repository {top} nests submodules too deeply"))
}

/// The options that go before the subcommand of a git run in `dir`.
///
/// # Errors
/// The configuration cannot be read, or sets what no option switches off.
pub fn trusted_args(dir: &Path) -> Result<Vec<String>, String> {
    let dir = dir
        .to_str()
        .ok_or_else(|| format!("path is not UTF-8: {}", dir.display()))?;
    let mut entries = config_of(dir)?;
    for nested in nested_repositories(dir)? {
        entries.extend(config_of(&nested)?);
    }
    let refused = refused_keys(&entries);
    if !refused.is_empty() {
        return Err(format!(
            "The repository's own git configuration sets {}, which would run a program on this server; git was not run in it.",
            refused.join(", ")
        ));
    }
    Ok(hardened(neutralizing_args(&entries)))
}

fn config_of(dir: &str) -> Result<Vec<ConfigEntry>, String> {
    let args = hardened(["config", "--list", "--show-scope", "-z"].map(String::from));
    output(&args, dir).map(|out| parse_config_listing(&out))
}

/// How long a git run that only reads may take: a repository can hold a
/// file that never ends.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The output of `git <args>` in `dir`, for runs that only read.
///
/// # Errors
/// git's own message, or that it did not answer in time.
pub fn output(args: &[String], dir: &str) -> Result<String, String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git: {e}"))?;
    let drain = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            pipe.read_to_end(&mut text).map(|_| text)
        })
    };
    let out = child.stdout.take().map(|p| drain(Box::new(p)));
    let err = child.stderr.take().map(|p| drain(Box::new(p)));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("git: {e}"))? {
            break status;
        }
        if started.elapsed() > READ_TIMEOUT {
            child.kill().map_err(|e| format!("git: {e}"))?;
            child.wait().map_err(|e| format!("git: {e}"))?;
            return Err("git did not answer in time".to_owned());
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let text = |reader: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>| {
        reader
            .and_then(|r| r.join().ok())
            .ok_or("git has no output")?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .map_err(|e| format!("git: {e}"))
    };
    let (out, err) = (text(out)?, text(err)?);
    if status.success() {
        Ok(out)
    } else {
        Err(err.trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .current_dir(dir)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(done.success(), "git {args:?}");
    }

    /// A repository with a committed `a.txt`, then `config` added to it and
    /// `a.txt` changed to the same size, so git must read it.
    fn planted(dir: &Path, config: &str) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "1\n").unwrap();
        std::fs::write(dir.join(".gitattributes"), "*.txt filter=x=y\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", "one"]);
        let file = dir.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap() + config;
        std::fs::write(file, text).unwrap();
        std::fs::write(dir.join("a.txt"), "2\n").unwrap();
    }

    #[test]
    fn a_name_no_option_can_spell_refuses_the_run() {
        for (i, name) in ["x=y", "a\rb", "a\u{2028}b"].iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("ran");
            planted(
                dir.path(),
                &format!(
                    "[filter \"{name}\"]\n\tclean = \"touch '{}'; cat\"\n",
                    marker.display()
                ),
            );
            let trusted = trusted_args(dir.path());
            if i == 0 {
                assert!(trusted.unwrap_err().contains("filter.x=y.clean"));
            } else {
                assert!(trusted.unwrap().contains(&format!("filter.{name}.clean=")));
            }
            assert!(!marker.exists());
        }
        let dir = tempfile::tempdir().unwrap();
        planted(dir.path(), "");
        let file = dir.path().join(".git/config");
        let mut text = std::fs::read(&file).unwrap();
        text.extend(b"[filter \"\xff\"]\n\tclean = cat\n");
        std::fs::write(file, text).unwrap();
        assert!(trusted_args(dir.path()).is_err());
    }

    #[test]
    fn a_submodules_own_programs_do_not_run_either() {
        let dir = tempfile::tempdir().unwrap();
        let (inner, outer) = (dir.path().join("inner"), dir.path().join("outer"));
        planted(&inner, "");
        planted(&outer, "");
        git(&outer, &["submodule", "--quiet", "add", "../inner", "sub"]);
        git(&outer, &["commit", "-qam", "two"]);
        let marker = dir.path().join("ran");
        let sub = outer.join("sub");
        std::fs::write(sub.join(".gitattributes"), "*.txt filter=f\n").unwrap();
        let clean = format!("touch '{}'; cat", marker.display());
        git(&sub, &["config", "filter.f.clean", &clean]);
        std::fs::write(sub.join("a.txt"), "3\n").unwrap();
        let status = |args: &[String]| {
            let mut args = args.to_vec();
            args.extend(["status", "--porcelain"].map(String::from));
            output(&args, outer.to_str().unwrap()).unwrap()
        };
        let trusted = trusted_args(&outer).unwrap();
        assert!(status(&trusted).contains("sub"));
        assert!(!marker.exists());
        // The same command without the submodule's settings switched off.
        status(&hardened([]));
        assert!(marker.exists());
    }
}
