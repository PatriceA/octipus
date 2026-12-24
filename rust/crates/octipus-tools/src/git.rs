//! The `git` tool group (src/tools/git/index.ts, src/tools/git/repo-config.ts,
//! the remote parser of src/security/git-egress.ts and the leading options of
//! src/security/git-hardening.ts).
//!
//! git runs on the host, outside the shell sandbox, and the model can write
//! `.git/config` and `.git/hooks`. So every run switches hooks, fsmonitor,
//! pagers, editors and `ext::` off on the command line, and takes only
//! listed settings from the repository: some get the operator's value or a
//! harmless one, any other refuses the action
//! ([`octipus_agent::repo_git::policy`]). No user value becomes a git option.
//!
//! Under an egress policy ([`EgressJudge`]) the URLs git will contact are
//! judged before it starts (after `insteadOf`, and for a push after
//! `pushurl`/`pushInsteadOf`).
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

use octipus_agent::repo_git::{
    ConfigEntry, NO_NETWORK, changes_index, config_of, environment, hardened, judge,
    nested_repositories, operator_filter, read_config, refusal,
};
pub use octipus_agent::repo_git::{child_env, child_env_keeping, is_sensitive_env_name};
use octipus_models::js;
use regress::Regex;
use serde_json::{Map, Value, json};

use self::repository::Repository;
use crate::paths::resolve;
use crate::permissions::{Level, Permission};
use crate::shell::policy::tokenize_safe;
use crate::shell::tool::resolve_shell_cwd;
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

pub mod repository;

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

const ADD_FLAGS: [&str; 4] = ["-A", "--all", "-u", "--update"];

fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

struct Patterns {
    status_branch: Regex,
    push_instead_of: Regex,
}

static RE: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    status_branch: re(
        r"## ([^\s.]+)(?:\.\.\.(\S+?)(?:\s+\[ahead (\d+)(?:, behind (\d+))?\])?)?\s*$",
        "",
    ),
    push_instead_of: re(r"^url\.(.+)\.pushinsteadof\s+(.*)$", "i"),
});

fn not_executed(msg: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(msg.into())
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

fn lines(out: &str) -> Vec<String> {
    out.split('\n')
        .map(js::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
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

    /// The folders a run without an execution environment may use.
    fn files(&self, ctx: &ToolContext) -> Result<Option<WorkspaceFs>, ToolError> {
        self.workspace
            .as_ref()
            .filter(|_| ctx.environment.is_none())
            .map(|config| WorkspaceFs::for_agent(config, ctx).map_err(ToolError::Failed))
            .transpose()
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
        let files = self.files(ctx)?;
        // The folder is allowed; the repository git finds from it must be too.
        let repository = match (&files, &cwd) {
            (Some(fs), Some(dir)) if name != "clone" => {
                // These can turn a repository in the work tree into a submodule.
                let changes = matches!(name, "checkout" | "pull" | "stash" | "reset");
                repository::contained(fs, dir, changes).map_err(not_executed)?
            }
            _ => None,
        };
        let call = Call {
            args,
            ctx,
            files,
            repository,
            egress: self.egress.as_deref(),
            cwd: cwd.as_deref(),
        };
        call.contain_promisors()?;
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
    /// The folders this run may use ([`Git::files`]).
    files: Option<WorkspaceFs>,
    /// The repository git found from `cwd`, checked against `files`.
    repository: Option<Repository>,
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
/// `network`: it may connect to a remote.
fn run_git(args: &[String], cwd: Option<&str>, network: bool) -> Result<String, ToolError> {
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
        .envs(environment(network))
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

/// Whether the handler on this thread runs git in an execution environment.
fn in_environment() -> bool {
    CALLER.with(|c| c.borrow().is_some())
}

/// The configuration git reads in `cwd`, with scopes.
// ponytail: needs git ≥ 2.26 (`--show-scope`); Node's per-file fallback for
// older git is not ported.
fn repo_config(cwd: Option<&str>) -> Result<Vec<ConfigEntry>, ToolError> {
    if !in_environment() {
        let dir = cwd.unwrap_or(".");
        if !std::path::Path::new(dir).exists() {
            return Err(ToolError::Failed("spawn git ENOENT".into()));
        }
        return config_of(dir).map_err(not_executed);
    }
    let mut entries = read_config(|args| {
        Ok(run_git(args, cwd, false).unwrap_or_else(|e| {
            tracing::debug!(err = e.message(), "git config --show-scope failed");
            String::new()
        }))
    })
    .map_err(not_executed)?;
    entries.retain(|e| e.key != "core.worktree");
    Ok(entries)
}

/// [`repo_config`] with that of the repositories git enters
/// ([`nested_repositories`]). In an execution environment git runs behind
/// that environment's own boundary.
fn config_with_nested(cwd: Option<&str>, untracked: bool) -> Result<Vec<ConfigEntry>, ToolError> {
    let mut entries = repo_config(cwd)?;
    if !in_environment() {
        for nested in nested_repositories(cwd.unwrap_or("."), untracked).map_err(not_executed)? {
            entries.extend(repo_config(Some(&nested))?);
        }
    }
    Ok(entries)
}

/// The name of a remote that promised the objects a partial clone misses.
fn promisor(entry: &ConfigEntry) -> Option<&str> {
    if entry.key == "extensions.partialclone" {
        return Some(&entry.value);
    }
    entry.key.strip_prefix("remote.")?.strip_suffix(".promisor")
}

/// The URLs git contacts for `remote`, as git resolves them after
/// `insteadOf`, for a push with `pushurl` and `pushInsteadOf` too. Asking git
/// touches no network.
fn remote_urls(push: bool, remote: &str, cwd: Option<&str>) -> Result<Vec<String>, ToolError> {
    let named = named_remote(remote);
    let mut urls = lines(&git(
        &["ls-remote", "--get-url", "--", remote],
        cwd,
        Reach::Nowhere,
    )?);
    if push {
        if named {
            urls.extend(lines(&git(
                &["remote", "get-url", "--push", "--all", "--", remote],
                cwd,
                Reach::Nowhere,
            )?));
        } else {
            let rules = lines(
                &git(
                    &["config", "--get-regexp", "^url\\..*\\.pushinsteadof$"],
                    cwd,
                    Reach::Nowhere,
                )
                .unwrap_or_default(),
            );
            let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
            urls.extend(rewrite_insteadof(remote, &rules));
        }
    }
    Ok(urls)
}

/// Where a git run may connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Nowhere,
    /// Only to the remote that promised what a partial clone misses.
    Promisor,
    Remote,
}

/// Every git run of the tool: it takes only the listed settings of the
/// repository.
fn git(args: &[&str], cwd: Option<&str>, reach: Reach) -> Result<String, ToolError> {
    let changes = changes_index(args);
    let entries = config_with_nested(cwd, changes)?;
    let network = match reach {
        Reach::Nowhere => false,
        Reach::Promisor => entries.iter().any(|e| promisor(e).is_some()),
        Reach::Remote => true,
    };
    let connects = network || (changes && operator_filter(&entries));
    let options = judge(&entries, connects).map_err(|keys| not_executed(refusal(&keys)))?;
    let full = hardened(
        options
            .into_iter()
            .chain(args.iter().map(|s| (*s).to_owned())),
    );
    run_git(&full, cwd, network)
}

impl Call<'_> {
    fn arg(&self, key: &str) -> Option<&Value> {
        self.args.get(key)
    }

    /// A run that is no pull, push or clone. Under a policy it connects
    /// nowhere: what it would fetch was not judged.
    fn git(&self, args: &[&str]) -> Result<String, ToolError> {
        let reach = if self.egress.is_some() {
            Reach::Nowhere
        } else {
            Reach::Promisor
        };
        git(args, self.cwd, reach)
    }

    fn status(&self) -> Result<Value, ToolError> {
        Ok(parse_status(&self.git(&["status", "--porcelain", "-b"])?))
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
        let out = self.git(&["log", &format!("-{count}"), format])?;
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
        Ok(json!(self.git(&refs(&args))?))
    }

    fn add(&self) -> Result<Value, ToolError> {
        let files = parse_add_files(self.arg("files"))?;
        let (flags, paths): (Vec<&String>, Vec<&String>) =
            files.iter().partition(|f| ADD_FLAGS.contains(&f.as_str()));
        let mut args = vec!["add"];
        args.extend(flags.iter().map(|s| s.as_str()));
        args.push("--");
        args.extend(paths.iter().map(|s| s.as_str()));
        self.git(&args)?;
        Ok(json!({ "staged": files }))
    }

    fn commit(&self) -> Result<Value, ToolError> {
        let message = self.arg("message").map(js_string).unwrap_or_default();
        let out = self.git(&["commit", "-m", &message])?;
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
            self.git(args)?;
            let mut o = Map::new();
            o.insert("created".into(), self.args["name"].clone());
            if let Some(c) = self.arg("checkout") {
                o.insert("checkedOut".into(), c.clone());
            }
            return Ok(Value::Object(o));
        }
        let out = self.git(&["branch", "-a"])?;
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
        self.git(&["checkout", &target])?;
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
        // A submodule has remotes of its own, which are not judged here.
        let mut args = vec![
            "pull".to_owned(),
            "--no-recurse-submodules".into(),
            "--".into(),
            remote.clone(),
        ];
        if truthy(self.arg("branch")) {
            args.push(git_refspec(self.arg("branch"))?);
        }
        let contained = self.contain_remote(false, &remote)?;
        self.judge_remote(false, &remote, self.cwd)?;
        let service = self.service_option(false, &remote, contained)?;
        args.splice(1..1, service);
        let out = git(&refs(&args), self.cwd, Reach::Remote)?;
        Ok(json!({ "success": true, "output": out }))
    }

    fn push(&self) -> Result<Value, ToolError> {
        let remote = self.remote()?;
        let mut args = vec!["push".to_owned(), "--no-recurse-submodules".into()];
        if truthy(self.arg("setUpstream")) {
            args.push("-u".into());
        }
        args.push("--".into());
        args.push(remote.clone());
        if truthy(self.arg("branch")) {
            args.push(git_refspec(self.arg("branch"))?);
        }
        let contained = self.contain_remote(true, &remote)?;
        self.judge_remote(true, &remote, self.cwd)?;
        let service = self.service_option(true, &remote, contained)?;
        args.splice(1..1, service);
        let out = git(&refs(&args), self.cwd, Reach::Remote)?;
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
        let out = self.git(&args)?;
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
        let out = self.git(&["reset", &format!("--{mode}"), &target])?;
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
                let mut target = resolve(&[base, &path]);
                if let Some(fs) = &self.files {
                    // git gets the path that was checked, not the spelling.
                    if local_push_url(&url) {
                        if scheme_before(&url, "://").is_some() {
                            // What a `file:` URL asks for: `depth` applies.
                            args.push("--no-local".into());
                        }
                        url = repository::local_source(fs, base, &url).map_err(not_executed)?;
                    }
                    target = fs
                        .resolve(&target)
                        .map_err(|_| not_executed(fs.refusal_message(&target)))?;
                }
                (Some(target), Some("/"))
            }
            // The execution environment, or the process's directory.
            None => (dest, None),
        };
        args.push("--".into());
        args.push(url.clone());
        args.extend(dest);
        self.judge_remote(false, &url, cwd)?;
        if !in_environment() {
            let sources = self.local_repositories(std::slice::from_ref(&url))?;
            if let Some(service) = Self::local_service("upload-pack", &sources)? {
                args.insert(1, format!("--upload-pack={service}"));
            }
        }
        git(&refs(&args), cwd, Reach::Remote)?;
        Ok(json!({ "cloned": self.args["url"], "path": path }))
    }

    /// In a partial clone any command may fetch from the remote that promised
    /// the missing objects, a submodule's from its own.
    fn contain_promisors(&self) -> Result<(), ToolError> {
        let (Some(fs), Some(_), Some(cwd)) = (&self.files, &self.repository, self.cwd) else {
            return Ok(());
        };
        let nested = nested_repositories(cwd, false).map_err(not_executed)?;
        for dir in std::iter::once(cwd.to_owned()).chain(nested) {
            for entry in repo_config(Some(&dir))? {
                let Some(remote) = promisor(&entry) else {
                    continue;
                };
                for url in remote_urls(false, remote, Some(&dir))? {
                    if local_push_url(&url) {
                        repository::local_source(fs, &dir, &url).map_err(not_executed)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Every repository on this machine that `remote` stands for lies in the
    /// folders this run may use: their paths, `None` when nothing bounds it.
    fn contain_remote(&self, push: bool, remote: &str) -> Result<Option<Vec<String>>, ToolError> {
        let (Some(fs), Some(repository)) = (&self.files, &self.repository) else {
            return Ok(None);
        };
        // A group (`remotes.<name>`) stands for several remotes.
        let group = format!("remotes.{}", remote.to_lowercase());
        if repo_config(self.cwd)?.iter().any(|e| e.key == group) {
            return Err(not_executed(format!(
                "{remote} is a group of remotes; name one of them"
            )));
        }
        // git goes to the top of the work tree before it reads a path.
        let base = repository.top.as_ref().unwrap_or(&repository.git_dir);
        remote_urls(push, remote, self.cwd)?
            .iter()
            .filter(|url| local_push_url(url))
            .map(|url| repository::local_source(fs, base, url).map_err(not_executed))
            .collect::<Result<_, _>>()
            .map(Some)
    }

    /// `judgeRemote`: under a policy, the URLs git will contact, as git
    /// resolves them (asking git touches no network).
    fn judge_remote(&self, push: bool, remote: &str, cwd: Option<&str>) -> Result<(), ToolError> {
        let Some(judge) = self.egress else {
            return Ok(());
        };
        let urls = remote_urls(push, remote, cwd)?;
        enforce_git_remotes(judge, self.ctx, ID, &urls)
    }

    /// The option that starts [`Self::local_service`] for a push, else a
    /// pull, to `remote`; `contained` as [`Self::contain_remote`] answers.
    fn service_option(
        &self,
        push: bool,
        remote: &str,
        contained: Option<Vec<String>>,
    ) -> Result<Option<String>, ToolError> {
        if !push && in_environment() {
            return Ok(None);
        }
        let paths = match contained {
            Some(paths) => paths
                .into_iter()
                .filter(|p| std::path::Path::new(p).is_dir())
                .collect(),
            None => self.local_repositories(&remote_urls(push, remote, self.cwd)?)?,
        };
        let service = if push { "receive-pack" } else { "upload-pack" };
        Ok(Self::local_service(service, &paths)?.map(|s| format!("--{service}={s}")))
    }

    /// `localReceivePack`: for a run that reaches repositories on this
    /// machine, git's other half (`service`), which does not inherit our
    /// `-c`: as [`git`], with their settings judged, and connecting nowhere.
    /// `None` off-machine.
    fn local_service(service: &str, paths: &[String]) -> Result<Option<String>, ToolError> {
        let mut options = Vec::new();
        for path in paths {
            let entries = config_with_nested(Some(path), true)?;
            options.extend(judge(&entries, false).map_err(|keys| {
                not_executed(format!(
                    "The repository {path} on this machine: {}",
                    refusal(&keys)
                ))
            })?);
        }
        if paths.is_empty() {
            return Ok(None);
        }
        let git: Vec<String> = std::iter::once("git".to_owned())
            .chain(hardened(options))
            .chain(std::iter::once(service.to_owned()))
            .map(|a| shell_quote(&a))
            .collect();
        let offline = NO_NETWORK.map(|(name, value)| format!("{name}={value}"));
        Ok(Some(format!("{} {}", offline.join(" "), git.join(" "))))
    }

    /// The repositories on this machine among `urls`, where no folders bound
    /// the run.
    fn local_repositories(&self, urls: &[String]) -> Result<Vec<String>, ToolError> {
        let mut out = Vec::new();
        for url in urls.iter().filter(|u| local_push_url(u)) {
            let path = if scheme_before(url, "://").is_some() {
                repository::file_url_path(url).map_err(not_executed)?
            } else {
                // Node resolves against `args.path` and throws without one;
                // the process directory is what git itself uses then.
                resolve(&[self.cwd.unwrap_or(""), url])
            };
            if in_environment() {
                out.push(path);
                continue;
            }
            // git also tries the name with `.git` added; a bundle has no settings.
            let short = format!("{}.git", path.trim_end_matches('/'));
            out.extend(
                [path, short]
                    .into_iter()
                    .filter(|p| std::path::Path::new(p).is_dir()),
            );
        }
        Ok(out)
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
        let entries = repo_config(Some(&repo)).unwrap();
        let bar = entries.iter().find(|e| e.key == "foo.bar").unwrap();
        assert_eq!(bar.scope, "local");
        assert!(bar.value.contains("forged-helper"));
        assert_eq!(judge(&entries, false), Err(vec!["foo.bar".to_owned()]));
        let rest: Vec<_> = entries.into_iter().filter(|e| e.key != "foo.bar").collect();
        let args = judge(&rest, false).unwrap().join(" ");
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
}
