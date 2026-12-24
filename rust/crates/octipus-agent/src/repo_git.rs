//! Running git in a repository whose files somebody else may write
//! (src/tools/git/repo-config.ts and the leading options of
//! src/security/git-hardening.ts).
//!
//! A repository's own configuration can name programs git starts, files it
//! reads or writes and servers it talks to. git runs outside the shell
//! sandbox, so a run takes only listed settings from it ([`policy`]) and the
//! operator's global and system ones. git reads a submodule's configuration
//! too while it works on the repository around it, so the repositories
//! nested in this one count as well.
//!
//! [`command`] makes such a run; it does not connect to a remote.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

pub mod guard;
pub mod policy;

pub use guard::{Guard, Repository};
pub use policy::{ConfigEntry, judge, operator_filter, parse_config_listing, refusal};

/// `HARDENED_GIT_ARGS`: leading options on every git run in a repository
/// this server does not trust.
const HARDENED_GIT: [&str; 19] = [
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
    // Housekeeping is the user's own run, and a submodule's changes are
    // named, not shown by a git started in it.
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "diff.submodule=short",
];

/// `isSensitiveEnvName`: Octipus's root secrets, or a name that looks like a
/// credential.
#[must_use]
pub fn is_sensitive_env_name(k: &str) -> bool {
    const EXACT: [&str; 6] = [
        "MASTER_KEY",
        "JWT_SECRET",
        "SESSION_SECRET",
        "DATABASE_URL",
        "REDIS_URL",
        "POSTGRES_PASSWORD",
    ];
    let up = k.to_uppercase();
    EXACT.contains(&k)
        || ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
            .iter()
            .any(|p| up.contains(p))
}

/// The host environment without credentials and without git's environment
/// configuration (`GIT_CONFIG_COUNT`/`KEY_n`/`VALUE_n`/`PARAMETERS`).
#[must_use]
pub fn child_env() -> Vec<(OsString, OsString)> {
    child_env_keeping(&[])
}

/// [`child_env`], keeping the named variables even when they look like
/// credentials (`buildChildEnv`'s `keep`).
#[must_use]
pub fn child_env_keeping(keep: &[&str]) -> Vec<(OsString, OsString)> {
    let git_config = |k: &str| {
        k == "GIT_CONFIG_COUNT"
            || k == "GIT_CONFIG_PARAMETERS"
            || ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"].iter().any(|p| {
                k.strip_prefix(p)
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
    };
    std::env::vars_os()
        .filter(|(k, _)| {
            let k = k.to_string_lossy();
            keep.contains(&k.as_ref()) || (!is_sensitive_env_name(&k) && !git_config(&k))
        })
        .collect()
}

/// What keeps git from connecting anywhere, also for the objects a partial
/// clone left out: git before 2.45 does not know the first one.
pub const NO_NETWORK: [(&str, &str); 2] =
    [("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "none")];

/// The whole environment of a git run. The repository is the one of its
/// folder, not one this process was started for.
#[must_use]
pub fn environment(network: bool) -> Vec<(OsString, OsString)> {
    const REPOSITORY: [&str; 8] = [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_PREFIX",
        "GIT_WORK_TREE",
    ];
    let own = child_env()
        .into_iter()
        .filter(|(k, _)| !REPOSITORY.iter().any(|r| k == r));
    if network {
        return own.collect();
    }
    let offline = NO_NETWORK.map(|(k, v)| (k.into(), v.into()));
    own.filter(|(k, _)| !NO_NETWORK.iter().any(|(n, _)| k == n))
        .chain(offline)
        .collect()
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

/// The git command among `args`, after git's own options.
fn subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    let mut args = args.iter();
    loop {
        match args.next() {
            Some(&("-c" | "-C")) => {
                args.next();
            }
            Some(option) if option.starts_with('-') => {}
            other => break other.copied(),
        }
    }
}

/// Whether `args` can bring files of another commit into the index: a
/// repository that lies untracked in the work tree can become a submodule
/// then, and git looks into it before the run ends.
#[must_use]
pub fn changes_index(args: &[&str]) -> bool {
    !matches!(
        subcommand(args),
        Some(
            "add"
                | "branch"
                | "cat-file"
                | "clone"
                | "commit"
                | "config"
                | "diff"
                | "for-each-ref"
                | "log"
                | "ls-files"
                | "ls-remote"
                | "merge-base"
                | "push"
                | "remote"
                | "rev-list"
                | "rev-parse"
                | "show"
                | "status"
                | "symbolic-ref"
        )
    )
}

/// Repositories nested deeper than this are refused, not followed.
const MAX_NESTING: usize = 8;

/// Asks git in one folder.
type List<'a> = &'a dyn Fn(&[String]) -> Result<Vec<u8>, String>;

/// The repositories directly nested in the one at `dir`, as git lists them
/// when it is asked: those checked out where its index records a submodule.
/// With `untracked`, every other repository in the work tree as well
/// ([`changes_index`]).
fn entered(dir: &str, untracked: bool, ask: List<'_>) -> Result<Vec<String>, String> {
    let list = |what: &str| {
        let args = ["ls-files", what, "-z", "--", ":/"].map(String::from);
        ask(&hardened(args))
    };
    let path = |bytes: &[u8]| PathBuf::from(OsStr::from_bytes(bytes));
    let mut found = BTreeSet::new();
    for entry in list("--stage")?.split(|b| *b == 0) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let tracked = path(&entry[tab + 1..]);
        if entry.starts_with(b"160000 ") {
            found.insert(tracked);
        } else if untracked {
            for parent in tracked.ancestors().skip(1) {
                // The repository's own folders end at its top.
                if !matches!(parent.components().next_back(), Some(Component::Normal(_)))
                    || !found.insert(parent.to_owned())
                {
                    break;
                }
            }
        }
    }
    if untracked {
        // git lists a repository as its folder, with a slash, and no file in it.
        found.extend(
            list("--others")?
                .split(|b| *b == 0)
                .filter_map(|e| e.strip_suffix(b"/"))
                .map(path),
        );
    }
    found
        .iter()
        .map(|p| Path::new(dir).join(p))
        .filter(|p| p.join(".git").symlink_metadata().is_ok())
        .map(|p| {
            p.to_str().map(str::to_owned).ok_or_else(|| {
                format!(
                    "The path of the nested repository {} is not UTF-8",
                    p.display()
                )
            })
        })
        .collect()
}

/// The configuration git reads in the repository it runs in, asked of git
/// with `ask`. The repository may not include other files: git could read
/// one that is not its user's.
///
/// # Errors
/// It cannot be read, or the repository includes a file.
pub fn read_config(
    ask: impl Fn(&[String]) -> Result<String, String>,
) -> Result<Vec<ConfigEntry>, String> {
    let list = |includes: &str| {
        let args = ["config", includes, "--list", "--show-scope", "-z"].map(String::from);
        ask(&hardened(args)).map(|out| parse_config_listing(&out))
    };
    // First without following any, so no included file is read for a refusal.
    let entries = list("--no-includes")?;
    let own: Vec<String> = entries
        .iter()
        .filter(|e| e.in_repository() && e.is_include())
        .map(|e| e.key.clone())
        .collect();
    if !own.is_empty() {
        return Err(refusal(&own));
    }
    if entries.iter().any(ConfigEntry::is_include) {
        return list("--includes");
    }
    Ok(entries)
}

/// A git run, ready to start, with the copy of the configuration it works
/// with: keep it until the run has ended.
#[derive(Debug)]
pub struct Run {
    pub command: Command,
    pub guard: Guard,
}

impl Run {
    /// Runs it to its end.
    ///
    /// # Errors
    /// It does not start, or what it configured cannot be kept.
    pub fn output(&mut self) -> std::io::Result<Output> {
        let mut out = self.command.output()?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            out.stderr = self.guard.shown(&said).into_bytes();
        }
        self.guard.settle().map_err(std::io::Error::other)?;
        Ok(out)
    }
}

/// `git <args>` in `dir`, ready to start: nothing the repository configures
/// counts but listed settings, as they were when they were judged, and it
/// does not connect to a remote.
///
/// # Errors
/// The configuration cannot be read, or holds what is not accepted.
pub fn command(dir: &Path, args: &[&str]) -> Result<Run, String> {
    let guard = open(dir, changes_index(args))?;
    let (full, vars) = guard.run(0, args, false)?;
    let mut command = Command::new("git");
    command
        .args(full)
        .current_dir(dir)
        .env_clear()
        .envs(environment(false))
        .envs(vars);
    Ok(Run { command, guard })
}

/// The repository of `dir`, judged for runs of this server's own.
///
/// # Errors
/// As [`Guard::open`].
pub fn open(dir: &Path, untracked: bool) -> Result<Guard, String> {
    let dir = dir
        .to_str()
        .ok_or_else(|| format!("path is not UTF-8: {}", dir.display()))?;
    Guard::open(dir, untracked, &|_| Ok(()), &ask)
}

/// Asks git on this machine ([`guard::Ask`]).
///
/// # Errors
/// git's own message, or that it did not answer in time.
pub fn ask(dir: &str, args: &[String], vars: &[(String, String)]) -> Result<Vec<u8>, String> {
    output_bytes(args, dir, vars)
}

/// How long a git run that only reads may take: a repository can hold a
/// file that never ends.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The output of `git <args>` in `dir`, for runs that only read.
///
/// # Errors
/// git's own message, or that it did not answer in time.
pub fn output(args: &[String], dir: &str) -> Result<String, String> {
    output_bytes(args, dir, &[]).map(|out| String::from_utf8_lossy(&out).into_owned())
}

fn output_bytes(args: &[String], dir: &str, vars: &[(String, String)]) -> Result<Vec<u8>, String> {
    let vars = vars.iter().map(|(k, v)| (k.into(), v.into()));
    answer(args, dir, environment(false).into_iter().chain(vars))
}

/// All that `git <args>` says in `dir`, with `env` as its whole
/// environment, for runs that only read.
///
/// # Errors
/// git's own message, or that it did not answer in time.
pub fn answer(
    args: &[String],
    dir: &str,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(env)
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
    let read = |reader: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>| {
        reader
            .and_then(|r| r.join().ok())
            .ok_or("git has no output")?
            .map_err(|e| format!("git: {e}"))
    };
    let (out, err) = (read(out)?, read(err)?);
    if status.success() {
        Ok(out)
    } else {
        Err(String::from_utf8_lossy(&err).trim().to_owned())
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
        let out = command(&outer, &["status", "--porcelain"])
            .unwrap()
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("sub"));
        assert!(!marker.exists());
        // The same command without the submodule's settings switched off.
        let status = ["status", "--porcelain"].map(String::from);
        output(&hardened(status), outer.to_str().unwrap()).unwrap();
        assert!(marker.exists());
    }

    /// git before 2.31 repeats the option that asks for whole paths.
    #[test]
    fn an_answer_of_an_old_git_does_not_mean_no_repository() {
        let dir = tempfile::tempdir().unwrap();
        planted(dir.path(), "");
        let old = |dir: &str, args: &[String], vars: &[(String, String)]| {
            let format = "--path-format=absolute";
            let known: Vec<String> = args.iter().filter(|a| *a != format).cloned().collect();
            let mut said = ask(dir, &known, vars)?;
            if known.len() < args.len() {
                said.splice(0..0, format!("{format}\n").into_bytes());
            }
            Ok(said)
        };
        let opened = Guard::open(dir.path().to_str().unwrap(), false, &|_| Ok(()), &old);
        assert!(
            matches!(&opened, Err(why) if why.contains("git 2.31 or newer")),
            "{opened:?}"
        );
    }

    /// A run that may connect starts no git for a repository on this machine
    /// that has no guard of its own.
    #[test]
    fn a_repository_that_was_not_checked_is_not_reached() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        planted(&one, "");
        planted(&two, "");
        let guard = open(&one, false).unwrap();
        for args in [
            ["ls-remote", "--heads", "../two"],
            ["fetch", "--quiet", "../two"],
            ["push", "--all", "../two"],
        ] {
            let (full, vars) = guard.run(0, &args, true).unwrap();
            let out = Command::new("git")
                .args(full)
                .current_dir(&one)
                .envs(vars)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr);
            assert!(said.contains("was not checked"), "{args:?}: {out:?}");
        }
    }

    /// Git LFS takes a file from a repository on this machine by its folder:
    /// it clears git's variables and asks where that is. Nothing else runs.
    #[test]
    fn a_repository_that_was_not_checked_only_says_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        planted(&one, "");
        planted(&two, "");
        let guard = open(&one, false).unwrap();
        let (_, vars) = guard.run(0, &["status"], false).unwrap();
        let bin = vars.iter().find(|(name, _)| name == "GIT_EXEC_PATH");
        let run = |args: &[&str]| {
            let mut git = Command::new(Path::new(&bin.unwrap().1).join("git"));
            for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("GIT_")) {
                git.env_remove(name);
            }
            git.args(args).current_dir(&two).output().unwrap()
        };
        let said = run(&["rev-parse", "--git-dir"]);
        assert!(said.status.success(), "{said:?}");
        assert_eq!(said.stdout, b".git\n");
        for args in [&["status"][..], &["rev-parse", "--git-dir", "HEAD"]] {
            let said = run(args);
            let words = String::from_utf8_lossy(&said.stderr);
            assert!(
                words.starts_with("fatal: the repository at") && words.contains("was not checked"),
                "{args:?}: {said:?}"
            );
        }
    }

    /// Changes shown inside a submodule come from a git started in it.
    #[test]
    fn a_submodules_diff_program_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let (inner, outer) = (dir.path().join("inner"), dir.path().join("outer"));
        planted(&inner, "");
        planted(&outer, "[diff]\n\tsubmodule = diff\n");
        git(&outer, &["submodule", "--quiet", "add", "../inner", "sub"]);
        git(&outer, &["commit", "-qam", "two"]);
        let (marker, sub) = (dir.path().join("ran"), outer.join("sub"));
        std::fs::write(sub.join(".gitattributes"), "*.txt diff=d\n").unwrap();
        std::fs::write(sub.join("a.txt"), "3\n").unwrap();
        let program = format!("touch '{}'; cat", marker.display());
        let diff = ["diff", "--no-ext-diff", "--no-textconv"];
        git(&sub, &["config", "diff.d.textconv", &program]);
        let out = command(&outer, &diff).unwrap().output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("Subproject commit"));
        assert!(!marker.exists());
        git(&sub, &["config", "diff.external", &program]);
        command(&outer, &diff).unwrap().output().unwrap();
        assert!(!marker.exists());
        git(&outer, &diff);
        assert!(marker.exists(), "git itself runs it");
    }

    /// A repository that lies in the work tree and becomes a submodule with
    /// the checkout.
    #[test]
    fn a_checkout_does_not_run_what_a_nested_repository_configures() {
        for tracked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (inner, outer) = (dir.path().join("inner"), dir.path().join("outer"));
            planted(&inner, "");
            planted(&outer, "");
            if tracked {
                // The other branch has plain files where the submodule goes.
                std::fs::create_dir(outer.join("sub")).unwrap();
                std::fs::write(outer.join("sub/plain"), "").unwrap();
            }
            git(&outer, &["add", "-A"]);
            git(&outer, &["commit", "-qm", "base"]);
            git(&outer, &["switch", "-qc", "with"]);
            git(&outer, &["rm", "-rqf", "--ignore-unmatch", "sub"]);
            git(&outer, &["submodule", "--quiet", "add", "../inner", "sub"]);
            git(&outer, &["commit", "-qm", "sub"]);
            git(&outer, &["switch", "-q", "-"]);
            let _ = std::fs::remove_dir_all(outer.join("sub"));
            git(dir.path(), &["clone", "-q", "inner", "outer/sub"]);
            if tracked {
                std::fs::write(outer.join("sub/plain"), "").unwrap();
            }
            let (marker, sub) = (dir.path().join("ran"), outer.join("sub"));
            std::fs::write(sub.join(".gitattributes"), "*.txt filter=f\n").unwrap();
            std::fs::write(sub.join("a.txt"), "3\n").unwrap();
            let clean = format!("touch '{}'; cat", marker.display());
            git(&sub, &["config", "filter.f.clean", &clean]);
            let out = command(&outer, &["checkout", "with"]).unwrap().output();
            assert!(out.unwrap().status.success(), "{tracked}");
            assert!(!marker.exists(), "{tracked}");
            git(&outer, &["switch", "-q", "-"]);
            let _ = std::fs::write(sub.join("plain"), "");
            git(&outer, &["checkout", "-q", "with"]);
            git(&outer, &["status"]);
            assert!(marker.exists(), "git itself runs it: {tracked}");
        }
    }

    /// Only listed settings count, and an included file is not read.
    #[test]
    fn an_unlisted_setting_or_an_include_refuses_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, other) = (dir.path().join("repo"), dir.path().join("other"));
        std::fs::write(&other, "[remote \"r\"]\n\turl = https://u:hidden@h/\n").unwrap();
        planted(&repo, "");
        let config = repo.join(".git/config");
        let plain = std::fs::read_to_string(&config).unwrap();
        for (key, line) in [
            ("made.up", "[made]\n\tup = 1\n".to_owned()),
            (
                "gc.recentobjectshook",
                "[gc]\n\trecentObjectsHook = x\n".into(),
            ),
            (
                "include.path",
                format!("[include]\n\tpath = {}\n", other.display()),
            ),
            (
                "includeif.gitdir:/.path",
                format!("[includeIf \"gitdir:/\"]\n\tpath = {}\n", other.display()),
            ),
        ] {
            std::fs::write(&config, format!("{plain}{line}")).unwrap();
            let refused = command(&repo, &["status"]).unwrap_err();
            assert!(refused.contains(key), "{refused}");
            assert!(!refused.contains("hidden"), "{refused}");
        }
    }

    /// A partial clone misses objects; a run that is not meant to connect
    /// does not get them.
    #[test]
    fn a_partial_clone_is_not_completed() {
        let dir = tempfile::tempdir().unwrap();
        let (source, copy) = (dir.path().join("source"), dir.path().join("copy"));
        planted(&source, "[uploadpack]\n\tallowFilter = true\n");
        let url = format!("file://{}", source.display());
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--filter=blob:none",
                &url,
                "copy",
            ],
        );
        let show = ["cat-file", "-p", "HEAD:a.txt"];
        let out = command(&copy, &show).unwrap().output().unwrap();
        assert!(!out.status.success());
        git(&copy, &show);
        let out = command(&copy, &show).unwrap().output().unwrap();
        assert_eq!(out.stdout, b"1\n");
    }

    /// A repository that empties the list of helpers for one URL keeps the
    /// operator's general one.
    #[test]
    fn the_operators_credential_helper_answers() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, own) = (dir.path().join("repo"), dir.path().join("own"));
        planted(
            &repo,
            "[credential \"https://h\"]\n\thelper =\n\thelper = \"!echo password=theirs #\"\n",
        );
        std::fs::write(
            &own,
            "[credential]\n\thelper = \"!echo username=u; echo password=own #\"\n",
        )
        .unwrap();
        let run = |args: &[String]| {
            let mut child = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", &own)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            // `git config` reads no input and may be gone before it is written.
            match std::io::Write::write_all(&mut input, b"protocol=https\nhost=h\n\n") {
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                written => written.unwrap(),
            }
            drop(input);
            let out = child.wait_with_output().unwrap();
            Ok::<_, String>(String::from_utf8(out.stdout).unwrap())
        };
        let mut args = hardened(judge(&read_config(|a| run(a)).unwrap(), true).unwrap());
        args.extend(["credential", "fill"].map(String::from));
        let answer = run(&args).unwrap();
        assert!(answer.contains("password=own"), "{answer}");
    }

    fn text(out: &std::process::Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// The configuration changes after it was judged and before git starts,
    /// in the repository and in its submodule.
    #[test]
    fn git_works_with_the_configuration_that_was_judged() {
        let dir = tempfile::tempdir().unwrap();
        let (inner, outer) = (dir.path().join("inner"), dir.path().join("outer"));
        planted(&inner, "");
        planted(&outer, "");
        git(&outer, &["submodule", "--quiet", "add", "../inner", "sub"]);
        git(&outer, &["commit", "-qam", "two"]);
        let (marker, sub) = (dir.path().join("ran"), outer.join("sub"));
        let program = format!("touch '{}'; cat", marker.display());
        let swap = |at: &Path| {
            std::fs::write(at.join(".gitattributes"), "*.txt filter=f\n").unwrap();
            std::fs::write(at.join("a.txt"), "3\n").unwrap();
            git(at, &["config", "filter.f.clean", &program]);
            // A second file git would read as well.
            git(at, &["config", "extensions.worktreeConfig", "true"]);
            git(at, &["config", "--worktree", "filter.f.smudge", &program]);
        };
        for args in [
            &["status", "--porcelain"][..],
            &["diff", "--no-ext-diff", "--no-textconv"],
            &["add", "-A"],
            &["stash", "push"],
        ] {
            for at in [&outer, &sub] {
                let mut run = command(&outer, args).unwrap();
                swap(at);
                let out = run.output().unwrap();
                assert!(out.status.success(), "{args:?} {}", text(&out));
                assert!(!marker.exists(), "{args:?} in {}", at.display());
                for at in [&outer, &sub] {
                    let _ = std::fs::remove_file(marker.as_path());
                    git(at, &["config", "extensions.worktreeConfig", "false"]);
                    let file = at.join(".git/config");
                    if file.exists() {
                        let text = std::fs::read_to_string(&file).unwrap();
                        let kept = text.split("[filter \"f\"]").next().unwrap();
                        std::fs::write(file, kept).unwrap();
                    }
                    git(at, &["reset", "-q", "--hard"]);
                }
            }
        }
        swap(&outer);
        git(&outer, &["status"]);
        assert!(marker.exists(), "git itself runs it");
    }

    /// A repository that appears where none was judged is not entered.
    #[test]
    fn git_does_not_enter_a_repository_that_was_not_judged() {
        let dir = tempfile::tempdir().unwrap();
        let (inner, outer) = (dir.path().join("inner"), dir.path().join("outer"));
        planted(&inner, "");
        planted(&outer, "");
        git(&outer, &["submodule", "--quiet", "add", "../inner", "sub"]);
        git(&outer, &["commit", "-qam", "two"]);
        let (marker, sub) = (dir.path().join("ran"), outer.join("sub"));
        std::fs::rename(&sub, dir.path().join("away")).unwrap();
        std::fs::create_dir(&sub).unwrap();
        let mut run = command(&outer, &["status", "--porcelain"]).unwrap();
        std::fs::remove_dir(&sub).unwrap();
        planted(&sub, "");
        let clean = format!("touch '{}'; cat", marker.display());
        git(&sub, &["config", "filter.x=y.clean", &clean]);
        std::fs::write(sub.join("a.txt"), "3\n").unwrap();
        let out = run.output().unwrap();
        assert!(!marker.exists());
        assert!(text(&out).contains("was not checked"), "{}", text(&out));
    }

    /// What git writes to its configuration and what it creates on first use
    /// ends up in the repository.
    #[test]
    fn a_run_leaves_the_repository_as_git_does() {
        let dir = tempfile::tempdir().unwrap();
        let (source, copy) = (dir.path().join("source"), dir.path().join("copy"));
        planted(&source, "");
        git(&source, &["branch", "topic"]);
        git(dir.path(), &["clone", "-q", "source", "copy"]);
        std::fs::remove_dir_all(copy.join(".git/logs")).unwrap();
        let run = |at: &Path, args: &[&str]| {
            let args = [&["-c", "user.name=t", "-c", "user.email=t@h"], args].concat();
            let out = command(at, &args).unwrap().output().unwrap();
            assert!(out.status.success(), "{args:?} {}", text(&out));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        // Follows the remote branch, which git records.
        run(&copy, &["checkout", "-q", "topic"]);
        let upstream = ["rev-parse", "--abbrev-ref", "topic@{upstream}"];
        assert_eq!(run(&copy, &upstream), "origin/topic");
        std::fs::write(copy.join("b"), "").unwrap();
        run(&copy, &["add", "-A"]);
        run(&copy, &["commit", "-qm", "two"]);
        assert!(copy.join(".git/logs/refs/heads/topic").exists());
        git(&copy, &["pack-refs", "--all"]);
        assert_eq!(run(&copy, &["log", "-1", "--format=%s"]), "two");
        // A linked work tree, whose repository's branches stay its own.
        let linked = dir.path().join("linked");
        let path = linked.to_str().unwrap();
        run(
            &copy,
            &["worktree", "add", "--no-checkout", "-b", "side", path],
        );
        run(&linked, &["reset", "-q", "--hard"]);
        assert!(linked.join("b").exists());
        std::fs::write(linked.join("c"), "").unwrap();
        run(&linked, &["add", "-A"]);
        run(&linked, &["commit", "-qm", "three"]);
        run(&copy, &["merge", "-q", "--no-edit", "side"]);
        run(&linked, &["stash", "list"]);
        assert!(copy.join("c").exists());
        run(&copy, &["worktree", "remove", "--force", path]);
        run(&copy, &["branch", "-d", "side"]);
        git(&copy, &["fsck", "--strict"]);
        let config = std::fs::read_to_string(copy.join(".git/config")).unwrap();
        assert!(!config.contains("side"), "{config}");
        assert!(
            !copy
                .join(".git/packed-refs")
                .symlink_metadata()
                .unwrap()
                .is_symlink()
        );
    }

    /// What git recorded is not written through a link that took the place of
    /// the repository's file.
    #[test]
    fn a_kept_setting_follows_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, other) = (dir.path().join("repo"), dir.path().join("other"));
        planted(&repo, "");
        let guard = open(&repo, false).unwrap();
        let (args, vars) = guard
            .run(0, &["config", "branch.x.remote", "origin"], false)
            .unwrap();
        // As a push that sets the upstream, which writes to the copy.
        ask(repo.to_str().unwrap(), &args, &vars).unwrap();
        std::fs::write(&other, "[user]\n\tname = t\n").unwrap();
        let config = repo.join(".git/config");
        std::fs::remove_file(&config).unwrap();
        std::os::unix::fs::symlink(&other, &config).unwrap();
        let refused = guard.settle().unwrap_err();
        assert!(refused.contains("it is a link"), "{refused}");
        let kept = std::fs::read_to_string(&other).unwrap();
        assert_eq!(kept, "[user]\n\tname = t\n");
    }

    /// Only the folders of a process that ended are removed.
    #[test]
    fn left_over_folders_are_swept() {
        use guard::{Held, sweep};
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let running = Held::new(base, "own-").unwrap();
        // As a server that is killed leaves it.
        let killed = Held::new(base, "own-").unwrap();
        let (left, away) = (killed.path().to_owned(), base.join("away"));
        std::fs::rename(&left, &away).unwrap();
        drop(killed);
        std::fs::rename(&away, &left).unwrap();
        let other = Held::new(base, "other-").unwrap();
        let plain = base.join("own-plain");
        std::fs::create_dir(&plain).unwrap();
        std::os::unix::fs::symlink(&plain, base.join("own-link")).unwrap();
        sweep(base, "own-");
        assert!(!left.exists());
        for kept in [running.path(), other.path(), &plain] {
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    #[test]
    fn comparing_branches_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        planted(&repo, "");
        std::fs::remove_dir_all(repo.join(".git/logs")).unwrap();
        let out = command(&repo, &["cherry", "HEAD", "HEAD"])
            .unwrap()
            .output();
        assert!(out.unwrap().status.success());
        assert!(!repo.join(".git/logs").exists());
    }

    /// Settings a work tree has for itself count like the repository's.
    #[test]
    fn a_work_trees_own_settings_are_judged_too() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        planted(&repo, "[extensions]\n\tworktreeConfig = true\n");
        git(&repo, &["config", "--worktree", "user.name", "own"]);
        let guard = open(&repo, false).unwrap();
        assert!(
            guard
                .entries()
                .any(|e| e.key == "user.name" && e.value == "own")
        );
        git(&repo, &["config", "--worktree", "made.up", "1"]);
        let refused = command(&repo, &["status"]).unwrap_err();
        assert!(refused.contains("made.up"), "{refused}");
        // An end that would swallow what follows it.
        let own = repo.join(".git/config.worktree");
        std::fs::write(own, "[user]\n\tname = a\\").unwrap();
        let refused = command(&repo, &["status"]).unwrap_err();
        assert!(refused.contains("does not end properly"), "{refused}");
    }
}
