//! The `git` tool group (src/tools/git/index.ts, src/tools/git/repo-config.ts,
//! the remote parser of src/security/git-egress.ts and the leading options of
//! src/security/git-hardening.ts).
//!
//! git runs on the host, outside the shell sandbox, and the model can write
//! `.git/config` and `.git/hooks`. So every run switches hooks, fsmonitor,
//! pagers, editors and `ext::` off on the command line, neutralises the
//! repository's own program-running settings with `-c` (the operator's
//! global/system values put back), and refuses the action where no `-c` can
//! switch a program off. No user value becomes a git option.
//!
//! Under an egress policy ([`EgressJudge`]) the URLs git will contact are
//! judged before it starts (after `insteadOf`, and for a push after
//! `pushurl`/`pushInsteadOf`), and repository settings that reroute a
//! network run are refused.
//!
//! In a selected execution environment every git run goes through its
//! runtime ([`crate::environment`]: host, bubblewrap sandbox or SSH, vault
//! bindings, credential masking, the environment's tool home).
//!
//! Not here yet: a space's tool home; the policy evaluator itself (rules,
//! CIDRs, roles, DNS) is the caller's [`EgressJudge`].

use std::cell::RefCell;
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};

use octipus_models::js;
use regress::Regex;
use serde_json::{Map, Value, json};

use crate::paths::resolve;
use crate::permissions::{Level, Permission};
use crate::shell::policy::tokenize_safe;
use crate::shell::tool::resolve_shell_cwd;
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "git";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "Read git repository status, commit history, diffs, and branch info",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Stage files, create commits, switch branches, stash changes, reset HEAD, and clone repositories",
        default_level: Level::Ask,
        dangerous: false,
    },
    Permission {
        action: "push",
        description: "Push local commits to remote repositories (e.g. GitHub, GitLab)",
        default_level: Level::Ask,
        dangerous: true,
    },
];

/// `HARDENED_GIT_ARGS`: leading options on every git run of the tool.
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

const ADD_FLAGS: [&str; 4] = ["-A", "--all", "-u", "--update"];

fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

struct Patterns {
    status_branch: Regex,
    refused_key: Regex,
    rerouting_key: Regex,
    credential_helper: Regex,
    filter_part: Regex,
    interactive: Regex,
    push_instead_of: Regex,
    single: Vec<(Regex, &'static str)>,
}

static RE: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    status_branch: re(
        r"## ([^\s.]+)(?:\.\.\.(\S+?)(?:\s+\[ahead (\d+)(?:, behind (\d+))?\])?)?\s*$",
        "",
    ),
    refused_key: re(
        r"^(?:core\.(?:gitproxy|alternaterefscommand)|remote\..+\.(?:vcs|uploadpack|receivepack)|gpg\.ssh\.defaultkeycommand|hook\..+\.(?:command|event))$",
        "",
    ),
    rerouting_key: re(
        r"^(?:https?\.proxy|http\..+\.proxy|http\.(?:.+\.)?curloptresolve|remote\..+\.(?:proxy|proxyauthmethod|vcs)|core\.gitproxy|protocol\..+|ssh\.variant|fetch\.recursesubmodules|rebase\..+|push\.gpgsign)$",
        "",
    ),
    credential_helper: re(r"^credential(?:\..+)?\.helper$", ""),
    filter_part: re(r"^filter\.(.+)\.(clean|smudge|process|required)$", ""),
    interactive: re(r"^i(?:nteractive)?$", "i"),
    push_instead_of: re(r"^url\.(.+)\.pushinsteadof\s+(.*)$", "i"),
    single: [
        (r"^core\.sshcommand$", "ssh"),
        (r"^core\.askpass$", ""),
        (r"^gpg\.program$", "gpg"),
        (r"^gpg\.openpgp\.program$", "gpg"),
        (r"^gpg\.x509\.program$", "gpgsm"),
        (r"^gpg\.ssh\.program$", "ssh-keygen"),
        (r"^submodule\..+\.update$", "checkout"),
        (r"^submodule\.recurse$", "false"),
        (r"^merge\..+\.driver$", ""),
        (r"^interactive\.difffilter$", ""),
    ]
    .into_iter()
    .map(|(p, d)| (re(p, ""), d))
    .collect(),
});

fn matches(re: &Regex, text: &str) -> bool {
    re.find(text).is_some()
}

fn not_executed(msg: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(msg.into())
}

// ─── Repository configuration (repo-config.ts) ──────────────────────────────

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
/// switches off (`uploadpack`/`receivepack` take the FIRST value).
#[must_use]
pub fn refused_keys(entries: &[ConfigEntry]) -> Vec<String> {
    unique_keys(
        entries
            .iter()
            .filter(|e| repo_scope(e) && matches(&RE.refused_key, &e.key)),
    )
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

/// `shellQuote`: one argument for `sh -c`.
#[must_use]
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

// ─── Remotes (git-egress.ts) ────────────────────────────────────────────────

/// A git remote's network target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressTarget {
    pub host: String,
    pub port: u32,
    /// `https`, `http` or `ssh`.
    pub scheme: &'static str,
}

/// `gitRemoteTarget`'s answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTarget {
    /// A local path (not network).
    Local,
    Network(EgressTarget),
    /// A transport or spelling the policy cannot judge with certainty.
    Unjudgeable,
}

fn js_space_or_control(c: char) -> bool {
    js::js_space(c) || c == '\\' || c <= '\u{1f}' || c == '\u{7f}'
}

/// `^[a-z][a-z0-9+.-]*` followed by `suffix`, case-insensitively: the name.
fn scheme_before<'a>(remote: &'a str, suffix: &str) -> Option<&'a str> {
    let end = remote
        .char_indices()
        .find(|&(i, c)| {
            !(if i == 0 {
                c.is_ascii_alphabetic()
            } else {
                c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')
            })
        })
        .map_or(remote.len(), |(i, _)| i);
    (end > 0 && remote[end..].starts_with(suffix)).then(|| &remote[..end])
}

/// `gitRemoteTarget` (POSIX: no DOS drive paths).
#[must_use]
pub fn git_remote_target(spec: &str) -> RemoteTarget {
    let remote = js::trim(spec);
    if remote.is_empty() {
        return RemoteTarget::Local;
    }
    if remote != spec || remote.chars().any(js_space_or_control) {
        return RemoteTarget::Unjudgeable;
    }
    if scheme_before(remote, "::").is_some() {
        return RemoteTarget::Unjudgeable;
    }
    if let Some(scheme) = scheme_before(remote, "://") {
        return url_target(remote, &scheme.to_ascii_lowercase());
    }
    // git's `url_is_local_not_ssh`: no colon, or a slash before it.
    let Some(colon) = remote.find(':') else {
        return RemoteTarget::Local;
    };
    if remote.find('/').is_some_and(|slash| slash < colon) {
        return RemoteTarget::Local;
    }
    scp_target(remote)
}

/// An scp-style remote, cut where git cuts it (connect.c `host_end`).
fn scp_target(remote: &str) -> RemoteTarget {
    let start = remote.find("@[").map_or(0, |at| at + 1);
    let (host_part, rest, bracketed) = if remote[start..].starts_with('[') {
        let Some(close) = remote[start + 1..].find(']').map(|i| i + start + 1) else {
            return RemoteTarget::Unjudgeable;
        };
        if remote[close + 1..].find(':') != Some(0) {
            return RemoteTarget::Unjudgeable;
        }
        (
            format!("{}{}", &remote[..start], &remote[start + 1..close]),
            &remote[close + 2..],
            true,
        )
    } else {
        let sep = remote.find(':').unwrap_or(remote.len());
        (
            remote[..sep].to_owned(),
            remote.get(sep + 1..).unwrap_or(""),
            false,
        )
    };
    if !bracketed && host_part.contains(['[', ']']) {
        return RemoteTarget::Unjudgeable;
    }
    let first_segment = rest.split('/').next().unwrap_or("");
    if first_segment.contains(['@', ':']) {
        return RemoteTarget::Unjudgeable;
    }
    let mut host = host_part
        .rfind('@')
        .map_or(host_part.as_str(), |at| &host_part[at + 1..]);
    let mut port = 22;
    if bracketed {
        // `[user@host:port]:path`: one colon is a port; several, IPv6.
        if host.matches(':').count() == 1 {
            let (h, p) = host.split_once(':').unwrap_or((host, ""));
            let Some(n) = (p.len() <= 5 && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse::<u32>().ok())
                .flatten()
                .filter(|n| (1..=65535).contains(n))
            else {
                return RemoteTarget::Unjudgeable;
            };
            host = h;
            port = n;
        }
    } else if host.contains(':') {
        return RemoteTarget::Unjudgeable;
    }
    if host.is_empty() || host.contains(['@', '[', ']', '/']) || host.starts_with('-') {
        return RemoteTarget::Unjudgeable;
    }
    RemoteTarget::Network(EgressTarget {
        host: host.to_owned(),
        port,
        scheme: "ssh",
    })
}

/// An `http(s)://` or `ssh://` remote, read by the WHATWG parser.
fn url_target(remote: &str, scheme: &str) -> RemoteTarget {
    if scheme == "file" {
        return RemoteTarget::Local;
    }
    let ssh = matches!(scheme, "ssh" | "git+ssh" | "ssh+git");
    if !ssh && scheme != "https" && scheme != "http" {
        return RemoteTarget::Unjudgeable;
    }
    let after = &remote[remote.find("://").map_or(0, |i| i + 3)..];
    let authority = after.split('/').next().unwrap_or("");
    if authority.matches('@').count() > 1 || authority.contains(['%', '?', '#']) {
        return RemoteTarget::Unjudgeable;
    }
    let text = if ssh {
        format!("http://{after}")
    } else {
        remote.to_owned()
    };
    let Ok(url) = url::Url::parse(&text) else {
        return RemoteTarget::Unjudgeable;
    };
    let host = url.host_str().unwrap_or("");
    if host.is_empty() || host.starts_with('-') {
        return RemoteTarget::Unjudgeable;
    }
    let default = match (ssh, scheme) {
        (true, _) => 22,
        (false, "https") => 443,
        _ => 80,
    };
    RemoteTarget::Network(EgressTarget {
        host: host.to_owned(),
        port: url.port().map_or(default, u32::from),
        scheme: if ssh {
            "ssh"
        } else if scheme == "https" {
            "https"
        } else {
            "http"
        },
    })
}

/// `rewriteInsteadOf`: `url` rewritten by the longest matching
/// `url.<base>.pushInsteadOf <prefix>` rule (`--get-regexp` lines).
#[must_use]
pub fn rewrite_insteadof(url: &str, rules: &[&str]) -> Option<String> {
    let mut best: Option<(&str, &str)> = None;
    for line in rules {
        let Some(m) = RE.push_instead_of.find(line) else {
            continue;
        };
        let (Some(base), Some(prefix)) = (m.group(1), m.group(2)) else {
            continue;
        };
        let (base, prefix) = (&line[base], &line[prefix]);
        if url.starts_with(prefix) && best.is_none_or(|(_, p)| prefix.len() > p.len()) {
            best = Some((base, prefix));
        }
    }
    best.map(|(base, prefix)| format!("{base}{}", &url[prefix.len()..]))
}

/// A refusal of the operator's egress policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    /// The canonical host, as the policy names it.
    pub host: String,
    /// The rule that refused (`default (deny)`, `global rule 1 (deny …)`).
    pub rule: String,
}

/// The operator's egress policy for one tool call. Its presence on [`Git`]
/// is Node's "a subject is set and the policy is active".
pub trait EgressJudge: Send + Sync {
    /// `Some` when the policy refuses `target` for this call.
    fn refuses(&self, ctx: &ToolContext, target: &EgressTarget) -> Option<Denial>;
    /// One hop of a guarded fetch: `None` for the name-only precheck
    /// (`precheckEgressName`), `Some` with the addresses the connection is
    /// pinned to (`enforceEgress`). By default the name is judged; a policy
    /// judge overrides this so the addresses it judges are the ones
    /// connected to.
    fn refuses_hop(
        &self,
        ctx: &ToolContext,
        target: &EgressTarget,
        _resolved: Option<&[String]>,
    ) -> Option<Denial> {
        self.refuses(ctx, target)
    }
    /// [`Self::refuses`] judged on `addresses`, the ones the caller connects
    /// to (`None`: not known), so no second lookup can answer differently.
    /// A judge that ignores addresses keeps the default.
    fn refuses_resolved(
        &self,
        ctx: &ToolContext,
        target: &EgressTarget,
        _addresses: Option<&[String]>,
    ) -> Option<Denial> {
        self.refuses(ctx, target)
    }
    /// The subject's role as `EgressDeniedError` names it.
    fn role(&self, _ctx: &ToolContext) -> Option<String> {
        None
    }
    /// `activeEgressPolicy().requireEnforcement`: a path the policy cannot
    /// judge (the browser extension) must be refused.
    fn require_enforcement(&self) -> bool {
        false
    }
    /// Log and audit one refusal (`reportEgressDenial`); nothing by default.
    fn report(
        &self,
        _ctx: &ToolContext,
        _tool: &str,
        _host: &str,
        _port: u32,
        _scheme: &str,
        _rule: &str,
    ) {
    }
    /// [`Self::report`] under another `EgressPath` than the judge's own: a
    /// `github` group's `repo_clone` remotes are audited as `git`, as
    /// Node's `enforceGitRemotes` does.
    #[allow(clippy::too_many_arguments)]
    fn report_as(
        &self,
        _path: &'static str,
        ctx: &ToolContext,
        tool: &str,
        host: &str,
        port: u32,
        scheme: &str,
        rule: &str,
    ) {
        self.report(ctx, tool, host, port, scheme, rule);
    }
}

pub(crate) fn egress_denied(
    judge: &dyn EgressJudge,
    ctx: &ToolContext,
    tool: &str,
    host: &str,
    port: u32,
    scheme: &str,
    rule: &str,
) -> ToolError {
    egress_denied_as(judge, None, ctx, tool, host, port, scheme, rule)
}

/// [`egress_denied`], audited under `path` instead of the judge's own.
#[allow(clippy::too_many_arguments)]
fn egress_denied_as(
    judge: &dyn EgressJudge,
    path: Option<&'static str>,
    ctx: &ToolContext,
    tool: &str,
    host: &str,
    port: u32,
    scheme: &str,
    rule: &str,
) -> ToolError {
    let as_role = judge
        .role(ctx)
        .map(|r| format!(" as role {r}"))
        .unwrap_or_default();
    tracing::warn!(host, port, scheme, tool, rule, "Egress refused by policy");
    match path {
        Some(path) => judge.report_as(path, ctx, tool, host, port, scheme, rule),
        None => judge.report(ctx, tool, host, port, scheme, rule),
    }
    ToolError::Failed(format!(
        "Network access to {host}:{port} ({scheme}) is denied by the operator's egress policy for tool {tool}{as_role} — {rule}. Do not retry this host; use an allowed source or ask the user."
    ))
}

/// `enforceGitRemotes`, judged by name, for the call's tool (`git`, or
/// `github` for `repo_clone`).
pub(crate) fn enforce_git_remotes(
    judge: &dyn EgressJudge,
    ctx: &ToolContext,
    tool: &str,
    urls: &[String],
) -> Result<(), ToolError> {
    for url in urls {
        match git_remote_target(url) {
            RemoteTarget::Local => {}
            RemoteTarget::Unjudgeable => {
                let host: String = url.chars().take(80).collect();
                return Err(egress_denied_as(
                    judge,
                    Some("git"),
                    ctx,
                    tool,
                    &host,
                    0,
                    "ssh",
                    "a git transport the egress policy cannot judge",
                ));
            }
            RemoteTarget::Network(target) => {
                if let Some(d) = judge.refuses(ctx, &target) {
                    return Err(egress_denied_as(
                        judge,
                        Some("git"),
                        ctx,
                        tool,
                        &d.host,
                        target.port,
                        target.scheme,
                        &d.rule,
                    ));
                }
            }
        }
    }
    Ok(())
}

// ─── Arguments ──────────────────────────────────────────────────────────────

/// JavaScript `String(v)` for the JSON values a call can carry.
pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => js::number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// `parseAddFiles`.
///
/// # Errors
/// An empty list, or a string with metacharacters or unbalanced quotes.
pub fn parse_add_files(files: Option<&Value>) -> Result<Vec<String>, ToolError> {
    let list = match files {
        Some(Value::Array(a)) => Some(
            a.iter()
                .map(js_string)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>(),
        ),
        None | Some(Value::Null) => tokenize_safe(""),
        Some(v) => tokenize_safe(&js_string(v)),
    };
    list.filter(|l| !l.is_empty()).ok_or_else(|| {
        ToolError::Failed("git add: `files` must be a non-empty list of paths (quote paths with spaces; no shell metacharacters)".into())
    })
}

/// `gitArgument`: a positional git cannot read as an option.
///
/// # Errors
/// Missing, leading `-`, or a control character.
pub fn git_argument(value: Option<&Value>, what: &str) -> Result<String, ToolError> {
    let Some(Value::String(s)) = value else {
        return Err(not_executed(format!("Missing {what}")));
    };
    if js::trim(s).is_empty() {
        return Err(not_executed(format!("Missing {what}")));
    }
    if s.starts_with('-') {
        return Err(not_executed(format!(
            "The {what} must not start with \"-\" (it would be read as a git option)"
        )));
    }
    if s.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}') {
        return Err(not_executed(format!(
            "The {what} contains a control character"
        )));
    }
    Ok(s.clone())
}

/// `gitRefName`: `git check-ref-format`, simplified and stricter.
#[allow(clippy::case_sensitive_file_extension_comparisons)] // `.lock` is git's rule, case-sensitive
///
/// # Errors
/// What `git_argument` refuses, or an invalid ref name.
pub fn git_ref_name(value: Option<&Value>, what: &str) -> Result<String, ToolError> {
    let name = git_argument(value, what)?;
    let bad = name == "@"
        || ["..", "@{", "//", "/."].iter().any(|p| name.contains(p))
        || name
            .chars()
            .any(|c| js::js_space(c) || "~^:?*[\\".contains(c))
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock");
    if bad {
        return Err(not_executed(format!("Not a valid {what}: {name}")));
    }
    Ok(name)
}

/// `gitRefspec`: `name` or `[+]src:dst`, both sides valid ref names.
///
/// # Errors
/// More than one `:`, or an invalid side.
pub fn git_refspec(value: Option<&Value>) -> Result<String, ToolError> {
    let spec = git_argument(value, "branch")?;
    let body = spec.strip_prefix('+').unwrap_or(&spec);
    let sides: Vec<&str> = body.split(':').collect();
    if sides.len() > 2 {
        return Err(not_executed(format!("Not a valid refspec: {spec}")));
    }
    for side in sides {
        git_ref_name(Some(&Value::from(side)), "branch")?;
    }
    Ok(spec)
}

/// `gitCount`: a positive integer up to a million, as `String(Number(v))`.
///
/// # Errors
/// Anything else.
pub fn git_count(value: &Value, what: &str) -> Result<String, ToolError> {
    let n = match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => js::string_to_number(s),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Null => Some(0.0),
        Value::Array(_) | Value::Object(_) => js::string_to_number(&js_string(value)),
    };
    match n {
        Some(n) if n.fract() == 0.0 && (1.0..=1_000_000.0).contains(&n) => {
            Ok(js::number_to_string(n))
        }
        _ => Err(not_executed(format!(
            "The {what} must be a positive integer"
        ))),
    }
}

/// A remote name or plain local path git resolves itself.
fn named_remote(remote: &str) -> bool {
    !remote.is_empty()
        && remote
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && git_remote_target(remote) == RemoteTarget::Local
}

/// Git's local-path classification, independent of the egress parser's
/// conservative refusal of whitespace. A local receiver with spaces must
/// still get hooks disabled and its repository configuration checked.
fn local_push_url(remote: &str) -> bool {
    if let Some(scheme) = scheme_before(remote, "://") {
        return scheme.eq_ignore_ascii_case("file");
    }
    remote
        .find(':')
        .is_none_or(|colon| remote.find('/').is_some_and(|slash| slash < colon))
}

/// The path a `file:` URL names on this machine.
fn file_url_path(url: &str) -> Result<String, ToolError> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| ToolError::Failed(format!("Invalid file URL: {url}")))
}

fn lines(out: &str) -> Vec<String> {
    out.split('\n')
        .map(js::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

// ─── Child environment (src/security/child-env.ts `buildChildEnv`) ──────────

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
pub fn child_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    child_env_keeping(&[])
}

/// [`child_env`], keeping the named variables even when they look like
/// credentials (`buildChildEnv`'s `keep`).
#[must_use]
pub fn child_env_keeping(keep: &[&str]) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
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

// ─── The group ──────────────────────────────────────────────────────────────

pub struct Git {
    handlers: Vec<Handler>,
    egress: Option<Arc<dyn EgressJudge>>,
    workspace: Option<WorkspaceConfig>,
}

impl Default for Git {
    fn default() -> Self {
        Self::new()
    }
}

impl Git {
    #[must_use]
    pub fn new() -> Self {
        Self {
            handlers: handlers(),
            egress: None,
            workspace: None,
        }
    }

    /// The group with an active egress policy.
    #[must_use]
    pub fn with_egress(judge: Arc<dyn EgressJudge>) -> Self {
        Self {
            handlers: handlers(),
            egress: Some(judge),
            workspace: None,
        }
    }

    /// Where a run without an execution environment works, by the shell's
    /// rule ([`resolve_shell_cwd`]): the project or worktree, else the
    /// workspace files, and never outside the allowed folders. Without this
    /// a path is taken as given, relative to the process's directory.
    #[must_use]
    pub fn in_workspace(mut self, config: WorkspaceConfig) -> Self {
        self.workspace = Some(config);
        self
    }

    /// `target` (absolute) as a folder a clone may read or create.
    fn contained(&self, target: &str, ctx: &ToolContext) -> Result<String, ToolError> {
        let Some(config) = &self.workspace else {
            return Ok(target.to_owned());
        };
        let fs = WorkspaceFs::for_agent(config, ctx).map_err(ToolError::Failed)?;
        fs.resolve(target)
            .map_err(|_| not_executed(fs.refusal_message(target)))
    }

    /// The directory `requested` names for this run; `None` leaves it to the
    /// execution environment, or to the process without a workspace.
    fn directory(
        &self,
        requested: Option<&str>,
        ctx: &ToolContext,
    ) -> Result<Option<String>, ToolError> {
        let Some(config) = self
            .workspace
            .as_ref()
            .filter(|_| ctx.environment.is_none())
        else {
            return Ok(requested.map(str::to_owned));
        };
        WorkspaceFs::for_agent(config, ctx)
            .and_then(|fs| fs.ensure_root().map_err(|e| e.to_string()))
            .map_err(ToolError::Failed)?;
        let requested = requested.map(|p| Value::String(p.to_owned()));
        resolve_shell_cwd(requested.as_ref(), ctx, config).map(Some)
    }
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let path = || ("path", "string", "Repository path", false, Some(json!(".")));
    let h =
        |name, description, params: &[(&str, &str, &str, bool, Option<Value>)], action| Handler {
            name,
            description,
            parameters: parameter_schema(params),
            permission_action: action,
        };
    let with_enum = |mut handler: Handler, prop: &str, values: &[&str]| {
        if let Some(p) = handler.parameters["properties"][prop].as_object_mut() {
            p.insert("enum".into(), json!(values));
        }
        handler
    };
    vec![
        h("status", "Get git repository status", &[path()], "read"),
        h(
            "log",
            "Get git commit history",
            &[
                path(),
                (
                    "count",
                    "number",
                    "Number of commits",
                    false,
                    Some(json!(10)),
                ),
                (
                    "oneline",
                    "boolean",
                    "One line format",
                    false,
                    Some(json!(false)),
                ),
            ],
            "read",
        ),
        h(
            "diff",
            "Show file differences",
            &[
                path(),
                ("file", "string", "Specific file to diff", false, None),
                (
                    "staged",
                    "boolean",
                    "Show staged changes",
                    false,
                    Some(json!(false)),
                ),
            ],
            "read",
        ),
        h(
            "add",
            "Stage files for commit",
            &[
                path(),
                (
                    "files",
                    "string",
                    "Files to stage: space-separated, or \".\" for all. Quote paths containing spaces (\"my file.txt\").",
                    true,
                    None,
                ),
            ],
            "write",
        ),
        h(
            "commit",
            "Create a commit",
            &[path(), ("message", "string", "Commit message", true, None)],
            "write",
        ),
        h(
            "branch",
            "List or create branches",
            &[
                path(),
                (
                    "name",
                    "string",
                    "New branch name (if creating)",
                    false,
                    None,
                ),
                (
                    "checkout",
                    "boolean",
                    "Checkout new branch",
                    false,
                    Some(json!(false)),
                ),
            ],
            "read",
        ),
        h(
            "checkout",
            "Switch branches or restore files",
            &[
                path(),
                ("target", "string", "Branch name or commit hash", true, None),
            ],
            "write",
        ),
        h(
            "pull",
            "Pull changes from remote",
            &[
                path(),
                (
                    "remote",
                    "string",
                    "Remote name",
                    false,
                    Some(json!("origin")),
                ),
                ("branch", "string", "Branch name", false, None),
            ],
            "write",
        ),
        h(
            "push",
            "Push changes to remote",
            &[
                path(),
                (
                    "remote",
                    "string",
                    "Remote name",
                    false,
                    Some(json!("origin")),
                ),
                ("branch", "string", "Branch name", false, None),
                (
                    "setUpstream",
                    "boolean",
                    "Set upstream",
                    false,
                    Some(json!(false)),
                ),
            ],
            "push",
        ),
        with_enum(
            h(
                "stash",
                "Stash changes",
                &[
                    path(),
                    (
                        "action",
                        "string",
                        "Action: save, pop, list, drop",
                        false,
                        Some(json!("save")),
                    ),
                    ("message", "string", "Stash message (for save)", false, None),
                ],
                "write",
            ),
            "action",
            &["save", "pop", "list", "drop"],
        ),
        with_enum(
            h(
                "reset",
                "Reset current HEAD to specified state",
                &[
                    path(),
                    ("mode", "string", "Reset mode", false, Some(json!("mixed"))),
                    (
                        "target",
                        "string",
                        "Commit to reset to",
                        false,
                        Some(json!("HEAD")),
                    ),
                ],
                "write",
            ),
            "mode",
            &["soft", "mixed", "hard"],
        ),
        h(
            "clone",
            "Clone a repository",
            &[
                ("url", "string", "Repository URL", true, None),
                ("path", "string", "Destination path", false, None),
                ("depth", "number", "Shallow clone depth", false, None),
            ],
            "write",
        ),
    ]
}

impl ToolGroup for Git {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn permission_action(&self, handler: &Handler, args: &Map<String, Value>) -> &'static str {
        match handler.name {
            // Listing reads; a `name` creates a branch.
            "branch" if truthy(args.get("name")) => "write",
            // `list` only reads; save, pop and drop change the working tree.
            "stash" if args.get("action").and_then(Value::as_str) == Some("list") => "read",
            "stash" => "write",
            _ => handler.permission_action,
        }
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let _caller = CallerScope::enter(ctx);
        let path = match args.get("path") {
            Some(Value::String(p)) if !p.is_empty() => Some(p.as_str()),
            _ => None,
        };
        // A clone's `path` is its destination, checked there.
        let cwd = self.directory(path.filter(|_| name != "clone"), ctx)?;
        let call = Call {
            args,
            ctx,
            group: self,
            egress: self.egress.as_deref(),
            cwd: cwd.as_deref(),
        };
        match name {
            "status" => call.status(),
            "log" => call.log(),
            "diff" => call.diff(),
            "add" => call.add(),
            "commit" => call.commit(),
            "branch" => call.branch(),
            "checkout" => call.checkout(),
            "pull" => call.pull(),
            "push" => call.push(),
            "stash" => call.stash(),
            "reset" => call.reset(),
            "clone" => call.clone_repo(),
            _ => Err(ToolError::Failed(format!("unknown git handler {name}"))),
        }
    }
}

struct Call<'a> {
    args: &'a Map<String, Value>,
    ctx: &'a ToolContext,
    group: &'a Git,
    egress: Option<&'a dyn EgressJudge>,
    /// The run's directory ([`Git::directory`]).
    cwd: Option<&'a str>,
}

thread_local! {
    /// The context of the handler running on this thread when it selected an
    /// execution environment (Node's `caller` `AsyncLocalStorage`).
    static CALLER: RefCell<Option<ToolContext>> = const { RefCell::new(None) };
}

/// Holds [`CALLER`] for one handler call.
struct CallerScope;

impl CallerScope {
    fn enter(ctx: &ToolContext) -> Self {
        let caller = ctx.environment.is_some().then(|| ctx.clone());
        CALLER.with(|c| *c.borrow_mut() = caller);
        Self
    }
}

impl Drop for CallerScope {
    fn drop(&mut self) {
        CALLER.with(|c| *c.borrow_mut() = None);
    }
}

/// `runGit` in the caller's execution environment: its cwd, its tool home's
/// git options and identity, its vault bindings, masked output.
fn run_git_in_environment(
    ctx: &ToolContext,
    environment: &crate::environment::ExecutionEnvironment,
    args: &[String],
    cwd: Option<&str>,
) -> Result<String, ToolError> {
    use crate::environment as env;
    let home = env::environment_tool_home(environment)?;
    let requested = cwd.map(|c| Value::String(c.to_owned()));
    let directory = env::resolve_environment_cwd(requested.as_ref(), ctx)?.unwrap_or_default();
    let command: Vec<String> = std::iter::once("git".to_owned())
        .chain(home.iter().flat_map(|h| h.git_args.iter().cloned()))
        .chain(args.iter().cloned())
        .collect();
    let mut options = env::environment_shell_options(environment);
    options.timeout = Some(std::time::Duration::from_mins(2));
    if let Some(h) = &home {
        options.env.clone_from(&h.env);
        options.unset_env = env::HOST_IDENTITY_ENV
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        options
            .extra_read_write
            .push(h.dir.to_string_lossy().into_owned());
    }
    let run = env::exec_in_environment(
        environment,
        "git",
        &env::runtime_command(&command),
        &directory,
        options,
        ctx.account_authority,
    )?;
    if run.exit_code != Some(0) || run.killed {
        return Err(ToolError::Failed(if run.stderr.is_empty() {
            "Git did not complete".into()
        } else {
            run.stderr
        }));
    }
    Ok(js::trim(&run.stdout).to_owned())
}

/// Spawn `git` with `args` in `cwd`; stdout trimmed, or stderr as the error.
fn run_git(args: &[String], cwd: Option<&str>) -> Result<String, ToolError> {
    let in_environment = CALLER.with(|c| {
        c.borrow().as_ref().and_then(|ctx| {
            let environment = ctx.environment.as_ref()?;
            Some(run_git_in_environment(ctx, environment, args, cwd))
        })
    });
    if let Some(result) = in_environment {
        return result;
    }
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env_clear()
        .envs(child_env())
        .stdin(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let out = cmd.output().map_err(|e| {
        ToolError::Failed(if e.kind() == std::io::ErrorKind::NotFound {
            "spawn git ENOENT".into()
        } else {
            format!("spawn git: {e}")
        })
    })?;
    if out.status.success() {
        return Ok(js::trim(&String::from_utf8_lossy(&out.stdout)).to_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(ToolError::Failed(if stderr.is_empty() {
        format!(
            "Git command failed with code {}",
            out.status
                .code()
                .map_or_else(|| "null".into(), |c| c.to_string())
        )
    } else {
        stderr.into_owned()
    }))
}

fn hardened(rest: impl IntoIterator<Item = String>) -> Vec<String> {
    HARDENED_GIT
        .iter()
        .map(|s| (*s).to_owned())
        .chain(rest)
        .collect()
}

/// The configuration git reads in `cwd`, with scopes; empty where it cannot
/// be listed.
// ponytail: needs git ≥ 2.26 (`--show-scope`); Node's per-file fallback for
// older git is not ported (refuse there if such a git ever has to be served).
fn repo_config(cwd: Option<&str>) -> Vec<ConfigEntry> {
    let args = hardened(["config", "--list", "--show-scope", "-z"].map(String::from));
    match run_git(&args, cwd) {
        Ok(out) => parse_config_listing(&out),
        Err(e) => {
            tracing::debug!(err = e.message(), "git config --show-scope failed");
            Vec::new()
        }
    }
}

/// Every git run of the tool: refused for unswitchable repository programs,
/// the rest neutralised.
fn git(args: &[&str], cwd: Option<&str>) -> Result<String, ToolError> {
    let entries = repo_config(cwd);
    let refused = refused_keys(&entries);
    if !refused.is_empty() {
        return Err(not_executed(format!(
            "The repository's own git configuration sets {}, which would run a program on the host outside the sandbox and cannot be switched off; the git tool does not run in it. Remove those keys from .git/config (or run git through the sandboxed shell).",
            refused.join(", ")
        )));
    }
    let full = hardened(
        neutralizing_args(&entries)
            .into_iter()
            .chain(args.iter().map(|s| (*s).to_owned())),
    );
    run_git(&full, cwd)
}

impl Call<'_> {
    fn arg(&self, key: &str) -> Option<&Value> {
        self.args.get(key)
    }

    fn status(&self) -> Result<Value, ToolError> {
        Ok(parse_status(&git(
            &["status", "--porcelain", "-b"],
            self.cwd,
        )?))
    }

    fn log(&self) -> Result<Value, ToolError> {
        let oneline = truthy(self.arg("oneline"));
        let count = git_count(
            self.arg("count")
                .filter(|v| !v.is_null())
                .unwrap_or(&json!(10)),
            "count",
        )?;
        let format = if oneline {
            "--oneline"
        } else {
            "--format=%H|%an|%ae|%at|%s"
        };
        let out = git(&["log", &format!("-{count}"), format], self.cwd)?;
        let rows = out.split('\n').filter(|l| !l.is_empty());
        if oneline {
            return Ok(json!(rows.collect::<Vec<_>>()));
        }
        let entries = rows
            .map(|line| {
                let parts: Vec<&str> = line.split('|').collect();
                let mut o = Map::new();
                for (i, key) in ["hash", "author", "email"].iter().enumerate() {
                    if let Some(p) = parts.get(i) {
                        o.insert((*key).into(), json!(p));
                    }
                }
                o.insert("date".into(), json!(iso_date(parts.get(3).copied())?));
                if let Some(p) = parts.get(4) {
                    o.insert("subject".into(), json!(p));
                }
                Ok(Value::Object(o))
            })
            .collect::<Result<Vec<_>, ToolError>>()?;
        Ok(Value::Array(entries))
    }

    fn diff(&self) -> Result<Value, ToolError> {
        // No external diff program, whatever the configuration says.
        let mut args = vec![
            "diff".to_owned(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
        ];
        if truthy(self.arg("staged")) {
            args.push("--staged".into());
        }
        if truthy(self.arg("file")) {
            args.push("--".into());
            args.push(git_argument(self.arg("file"), "file")?);
        }
        Ok(json!(git(&refs(&args), self.cwd)?))
    }

    fn add(&self) -> Result<Value, ToolError> {
        let files = parse_add_files(self.arg("files"))?;
        let (flags, paths): (Vec<&String>, Vec<&String>) =
            files.iter().partition(|f| ADD_FLAGS.contains(&f.as_str()));
        let mut args = vec!["add"];
        args.extend(flags.iter().map(|s| s.as_str()));
        args.push("--");
        args.extend(paths.iter().map(|s| s.as_str()));
        git(&args, self.cwd)?;
        Ok(json!({ "staged": files }))
    }

    fn commit(&self) -> Result<Value, ToolError> {
        let message = self.arg("message").map(js_string).unwrap_or_default();
        let out = git(&["commit", "-m", &message], self.cwd)?;
        Ok(json!({ "success": true, "output": out }))
    }

    fn branch(&self) -> Result<Value, ToolError> {
        if truthy(self.arg("name")) {
            let name = git_ref_name(self.arg("name"), "branch name")?;
            let checkout = truthy(self.arg("checkout"));
            let args: &[&str] = if checkout {
                &["checkout", "-b", &name]
            } else {
                &["branch", &name]
            };
            git(args, self.cwd)?;
            let mut o = Map::new();
            o.insert("created".into(), self.args["name"].clone());
            if let Some(c) = self.arg("checkout") {
                o.insert("checkedOut".into(), c.clone());
            }
            return Ok(Value::Object(o));
        }
        let out = git(&["branch", "-a"], self.cwd)?;
        Ok(Value::Array(
            out.split('\n')
                .filter(|b| !b.is_empty())
                .map(|b| {
                    // `b.replace(/^\*?\s+/, '')`
                    let rest = b.strip_prefix('*').unwrap_or(b);
                    let trimmed = rest.trim_start_matches(js::js_space);
                    let name = if trimmed.len() < rest.len() {
                        trimmed
                    } else {
                        b
                    };
                    json!({ "name": name, "current": b.starts_with('*') })
                })
                .collect(),
        ))
    }

    fn checkout(&self) -> Result<Value, ToolError> {
        let target = git_argument(self.arg("target"), "target")?;
        git(&["checkout", &target], self.cwd)?;
        Ok(json!({ "checkedOut": self.args["target"] }))
    }

    /// `args.remote ?? 'origin'`, checked.
    fn remote(&self) -> Result<String, ToolError> {
        let origin = json!("origin");
        git_argument(
            Some(
                self.arg("remote")
                    .filter(|v| !v.is_null())
                    .unwrap_or(&origin),
            ),
            "remote",
        )
    }

    fn pull(&self) -> Result<Value, ToolError> {
        let remote = self.remote()?;
        let mut args = vec!["pull".to_owned(), "--".into(), remote.clone()];
        if truthy(self.arg("branch")) {
            args.push(git_refspec(self.arg("branch"))?);
        }
        self.judge_remote(false, &remote, self.cwd)?;
        let out = self.network_git(&args, self.cwd, true)?;
        Ok(json!({ "success": true, "output": out }))
    }

    fn push(&self) -> Result<Value, ToolError> {
        let remote = self.remote()?;
        let mut args = vec!["push".to_owned()];
        if truthy(self.arg("setUpstream")) {
            args.push("-u".into());
        }
        args.push("--".into());
        args.push(remote.clone());
        if truthy(self.arg("branch")) {
            args.push(git_refspec(self.arg("branch"))?);
        }
        self.judge_remote(true, &remote, self.cwd)?;
        // A push into a repository on this machine runs ITS hooks in a
        // receive-pack that does not inherit our `-c`.
        if let Some(receive_pack) = self.local_receive_pack(&remote)? {
            args.insert(1, format!("--receive-pack={receive_pack}"));
        }
        let out = self.network_git(&args, self.cwd, true)?;
        Ok(json!({ "success": true, "output": out }))
    }

    fn stash(&self) -> Result<Value, ToolError> {
        let action = match self.arg("action") {
            Some(v) if truthy(Some(v)) => js_string(v),
            _ => "save".into(),
        };
        if !["save", "pop", "list", "drop"].contains(&action.as_str()) {
            return Err(not_executed(format!("Unknown stash action: {action}")));
        }
        let message = self
            .arg("message")
            .filter(|v| truthy(Some(v)))
            .map(js_string);
        let args: Vec<&str> = match (&*action, &message) {
            ("save", Some(m)) => vec!["stash", "push", "-m", m],
            _ => vec!["stash", &action],
        };
        let out = git(&args, self.cwd)?;
        Ok(json!({ "action": action, "output": out }))
    }

    fn reset(&self) -> Result<Value, ToolError> {
        let mode = match self.arg("mode") {
            Some(v) if truthy(Some(v)) => js_string(v),
            _ => "mixed".into(),
        };
        if !["soft", "mixed", "hard"].contains(&mode.as_str()) {
            return Err(not_executed(format!("Unknown reset mode: {mode}")));
        }
        let head = json!("HEAD");
        let target = git_argument(
            Some(
                self.arg("target")
                    .filter(|v| truthy(Some(v)))
                    .unwrap_or(&head),
            ),
            "target",
        )?;
        let out = git(&["reset", &format!("--{mode}"), &target], self.cwd)?;
        let mut o = Map::new();
        for key in ["mode", "target"] {
            if let Some(v) = self.arg(key) {
                o.insert(key.into(), v.clone());
            }
        }
        o.insert("output".into(), json!(out));
        Ok(Value::Object(o))
    }

    fn clone_repo(&self) -> Result<Value, ToolError> {
        let mut url = git_argument(self.arg("url"), "url")?;
        let mut args = vec!["clone".to_owned()];
        if let Some(depth) = self.arg("depth").filter(|v| truthy(Some(v))) {
            args.push("--depth".into());
            args.push(git_count(depth, "depth")?);
        }
        let dest = if truthy(self.arg("path")) {
            Some(git_argument(self.arg("path"), "path")?)
        } else {
            None
        };
        let path = dest
            .clone()
            .unwrap_or_else(|| url.rsplit('/').next().unwrap_or("").replacen(".git", "", 1));
        // The destination and a local source start in the run's directory.
        // git itself starts in `/`, so it reads no repository's configuration
        // but the new one's: the URL judged is the URL cloned.
        let (dest, cwd) = match self.cwd {
            Some(base) => {
                if path.is_empty() {
                    return Err(not_executed(
                        "Name the folder to clone into (path): the URL does not end in a repository name",
                    ));
                }
                if scheme_before(&url, "://").is_some_and(|s| s.eq_ignore_ascii_case("file")) {
                    self.group.contained(&file_url_path(&url)?, self.ctx)?;
                } else if local_push_url(&url) {
                    url = self.group.contained(&resolve(&[base, &url]), self.ctx)?;
                }
                let target = self.group.contained(&resolve(&[base, &path]), self.ctx)?;
                (Some(target), Some("/"))
            }
            // The execution environment, or the process's directory.
            None => (dest, None),
        };
        args.push("--".into());
        args.push(url.clone());
        args.extend(dest);
        self.judge_remote(false, &url, cwd)?;
        self.network_git(&args, cwd, false)?;
        Ok(json!({ "cloned": self.args["url"], "path": path }))
    }

    /// `judgeRemote`: under a policy, the URLs git will contact, as git
    /// resolves them (asking git touches no network).
    fn judge_remote(&self, push: bool, remote: &str, cwd: Option<&str>) -> Result<(), ToolError> {
        let Some(judge) = self.egress else {
            return Ok(());
        };
        let named = named_remote(remote);
        let mut urls = lines(&git(&["ls-remote", "--get-url", "--", remote], cwd)?);
        if push {
            if named {
                urls.extend(lines(&git(
                    &["remote", "get-url", "--push", "--all", "--", remote],
                    cwd,
                )?));
            } else {
                let rules = lines(
                    &git(
                        &["config", "--get-regexp", "^url\\..*\\.pushinsteadof$"],
                        cwd,
                    )
                    .unwrap_or_default(),
                );
                let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
                urls.extend(rewrite_insteadof(remote, &rules));
            }
        }
        enforce_git_remotes(judge, self.ctx, ID, &urls)
    }

    /// `localReceivePack`: for a push into a repository on this machine, the
    /// receive-pack command with hooks off and that repository's programs
    /// neutralised; refused for keys that cannot be. `None` off-machine.
    fn local_receive_pack(&self, remote: &str) -> Result<Option<String>, ToolError> {
        let urls = if named_remote(remote) {
            let out = git(
                &["remote", "get-url", "--push", "--all", "--", remote],
                self.cwd,
            )
            .unwrap_or_else(|_| remote.to_owned());
            lines(&out)
        } else {
            vec![remote.to_owned()]
        };
        let local: Vec<&String> = urls.iter().filter(|u| local_push_url(u)).collect();
        if local.is_empty() {
            return Ok(None);
        }
        let mut neutralize = Vec::new();
        for url in local {
            let path = if scheme_before(url, "://")
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file"))
            {
                file_url_path(url)?
            } else {
                // Node resolves against `args.path` and throws without one;
                // the process directory is what git itself uses then.
                crate::paths::resolve(&[self.cwd.unwrap_or(""), url])
            };
            let entries = repo_config(Some(&path));
            let refused = refused_keys(&entries);
            if !refused.is_empty() {
                return Err(not_executed(format!(
                    "The repository this pushes into sets {}, which would run a program on the host; not pushed.",
                    refused.join(", ")
                )));
            }
            neutralize.extend(neutralizing_args(&entries));
        }
        let parts: Vec<String> = std::iter::once("git".to_owned())
            .chain(hardened(neutralize))
            .chain(std::iter::once("receive-pack".to_owned()))
            .map(|a| shell_quote(&a))
            .collect();
        Ok(Some(parts.join(" ")))
    }

    /// `networkGit`: under a policy, repository settings that reroute the
    /// run are refused first.
    fn network_git(
        &self,
        args: &[String],
        cwd: Option<&str>,
        in_repo: bool,
    ) -> Result<String, ToolError> {
        if self.egress.is_some() && in_repo {
            let risky = rerouting_repo_config(&repo_config(cwd));
            if !risky.is_empty() {
                return Err(not_executed(format!(
                    "The repository's own git configuration sets {}, which can reroute this {} around the egress policy or run a command; it was not run. Remove those keys from .git/config.",
                    risky.join(", "),
                    args.first().map_or("", String::as_str)
                )));
            }
        }
        git(&refs(args), cwd)
    }
}

fn refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// `new Date(parseInt(ts) * 1000).toISOString()`.
fn iso_date(timestamp: Option<&str>) -> Result<String, ToolError> {
    let invalid = || ToolError::Failed("Invalid time value".into());
    let t = js::trim(timestamp.unwrap_or(""));
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let secs: i64 = digits[..end].parse().map_err(|_| invalid())?;
    chrono::DateTime::from_timestamp(sign * secs, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .ok_or_else(invalid)
}

/// `parseStatus` over `git status --porcelain -b`.
#[must_use]
pub fn parse_status(output: &str) -> Value {
    let mut branch = String::new();
    let (mut ahead, mut behind) = (None, None);
    let (mut staged, mut modified, mut untracked) = (Vec::new(), Vec::new(), Vec::new());
    for line in output.split('\n').filter(|l| !l.is_empty()) {
        if line.starts_with("##") {
            if let Some(m) = RE.status_branch.find(line) {
                let g = |i| m.group(i).map(|r| &line[r]);
                g(1).unwrap_or("").clone_into(&mut branch);
                ahead = g(3).and_then(|n| n.parse::<u64>().ok());
                behind = g(4).and_then(|n| n.parse::<u64>().ok());
            }
            continue;
        }
        let mut chars = line.chars();
        let (x, y) = (chars.next(), chars.next());
        let file: String = line.chars().skip(3).collect();
        if x != Some(' ') && x != Some('?') {
            staged.push(file.clone());
        }
        if y == Some('M') {
            modified.push(file.clone());
        }
        if x == Some('?') && y == Some('?') && line.chars().count() >= 2 {
            untracked.push(file);
        }
    }
    let mut o = Map::new();
    o.insert("branch".into(), json!(branch));
    o.insert("staged".into(), json!(staged));
    o.insert("modified".into(), json!(modified));
    o.insert("untracked".into(), json!(untracked));
    if let Some(n) = ahead {
        o.insert("ahead".into(), json!(n));
    }
    if let Some(n) = behind {
        o.insert("behind".into(), json!(n));
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_in_a_repo_value_cannot_forge_operator_config() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_string_lossy().into_owned();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q", &repo])
                .status()
                .unwrap()
                .success()
        );
        let config = dir.path().join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(concat!(
            "[foo]\n\tbar = \"x\\nglobal\\tcredential.helper=!forged-helper",
            "\\nglobal\\tcore.sshcommand=forged-ssh\"\n",
            "[credential]\n\thelper = repo-helper\n",
            "[core]\n\tsshCommand = repo-ssh\n",
        ));
        std::fs::write(&config, text).unwrap();
        let entries = repo_config(Some(&repo));
        let bar = entries.iter().find(|e| e.key == "foo.bar").unwrap();
        assert_eq!(bar.scope, "local");
        assert!(bar.value.contains("forged-helper"));
        let args = neutralizing_args(&entries).join(" ");
        assert!(!args.contains("forged"), "{args}");
        assert!(args.contains("credential.helper="), "{args}");
    }

    #[test]
    fn status_parses_branch_tracking_and_files() {
        assert_eq!(
            parse_status(""),
            json!({ "branch": "", "staged": [], "modified": [], "untracked": [] })
        );
        let s = parse_status(
            "## main...origin/main [ahead 2, behind 1]\nA  staged-file.txt\n M modified-file.txt\n?? untracked-file.txt",
        );
        assert_eq!(s["branch"], "main");
        assert_eq!(
            (s["ahead"].clone(), s["behind"].clone()),
            (json!(2), json!(1))
        );
        assert_eq!(s["staged"], json!(["staged-file.txt"]));
        assert_eq!(s["modified"], json!(["modified-file.txt"]));
        assert_eq!(s["untracked"], json!(["untracked-file.txt"]));
        // `[behind n]` alone does not match Node's pattern: no branch.
        assert_eq!(parse_status("## main...o/main [behind 1]")["branch"], "");
    }

    #[test]
    fn add_files_tokenise_and_refuse() {
        assert_eq!(
            parse_add_files(Some(&json!("a.txt \"My Docs/b.txt\""))).unwrap(),
            ["a.txt", "My Docs/b.txt"]
        );
        assert_eq!(
            parse_add_files(Some(&json!(["my file.txt", "."]))).unwrap(),
            ["my file.txt", "."]
        );
        assert!(parse_add_files(Some(&json!(""))).is_err());
        assert!(parse_add_files(Some(&json!("a.txt; rm -rf ~"))).is_err());
    }

    #[test]
    fn refspecs_and_hosts() {
        for ok in [
            "main",
            "HEAD:main",
            "+feature:feature",
            "refs/heads/a:refs/heads/b",
        ] {
            assert_eq!(git_refspec(Some(&json!(ok))).unwrap(), ok);
        }
        for bad in ["a:b:c", ":main", "main:", "-x:y", "a..b:c", "+"] {
            assert!(git_refspec(Some(&json!(bad))).is_err(), "{bad}");
        }
        for r in [
            "u@-oProxyCommand=x:r",
            "ssh://-oProxyCommand=x/r",
            "https://a@b@denied.example/r",
            "https://allowed.example\\@denied.example/r",
        ] {
            assert_eq!(git_remote_target(r), RemoteTarget::Unjudgeable, "{r}");
        }
    }

    #[test]
    fn neutralising_puts_the_operators_values_back() {
        let entries = parse_config_listing(
            "global\0credential.helper\nop\0local\0credential.helper\nrepo\0local\0filter.lfs.required\ntrue\0local\0pull.rebase\nI\0local\0core.sshCommand\nx\0local\0remote.o.uploadpack\nx\0",
        );
        assert_eq!(
            neutralizing_args(&entries),
            [
                "-c",
                "credential.helper=",
                "-c",
                "credential.helper=op",
                "-c",
                "filter.lfs.required=false",
                "-c",
                "pull.rebase=false",
                "-c",
                "core.sshcommand=ssh"
            ]
        );
        assert_eq!(refused_keys(&entries), ["remote.o.uploadpack"]);
    }
}
