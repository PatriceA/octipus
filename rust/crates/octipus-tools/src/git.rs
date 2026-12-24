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
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use octipus_agent::repo_git::guard::Vars;
use octipus_agent::repo_git::{
    ConfigEntry, Guard, NO_NETWORK, environment, hardened, judge, read_config, refusal,
};
pub use octipus_agent::repo_git::{child_env, child_env_keeping, is_sensitive_env_name};
use octipus_models::js;
use regress::Regex;
use serde_json::{Map, Value, json};

use self::repository::Source;
use crate::environment::{Backend, ExecutionEnvironment};
use crate::paths::resolve;
use crate::permissions::{Level, Permission};
use crate::shell::exec::{ExecOptions, MAX_OUTPUT_SIZE, Stream};
use crate::shell::policy::tokenize_safe;
use crate::shell::tool::resolve_shell_cwd;
use crate::workspace_fs::{WorkspaceConfig, WorkspaceFs};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

pub mod repository;
pub(crate) mod staged;

pub use staged::sweep_clones;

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

    /// The folders a run on this machine may use: those of a host
    /// environment, else the workspace's; everything without a workspace.
    /// `None` where git runs behind an environment's own boundary.
    pub(crate) fn files(&self, ctx: &ToolContext) -> Result<Option<WorkspaceFs>, ToolError> {
        run_files(self.workspace.as_ref(), ctx)
    }

    /// The directory `requested` names for this run; `None` leaves it to the
    /// execution environment, or to the process without a workspace.
    fn directory(
        &self,
        requested: Option<&str>,
        ctx: &ToolContext,
    ) -> Result<Option<String>, ToolError> {
        run_directory(self.workspace.as_ref(), requested, ctx)
    }
}

/// [`Git::files`] for a tool that starts git another way.
pub(crate) fn run_files(
    workspace: Option<&WorkspaceConfig>,
    ctx: &ToolContext,
) -> Result<Option<WorkspaceFs>, ToolError> {
    match (&ctx.environment, workspace) {
        (Some(environment), _) if environment.backend == Backend::Host => {
            WorkspaceFs::for_environment(
                environment,
                ctx.project_path.as_deref(),
                ctx.account_authority,
            )
            .map(Some)
            .map_err(ToolError::Failed)
        }
        (Some(_), _) => Ok(None),
        (None, Some(config)) => WorkspaceFs::for_agent(config, ctx)
            .map(Some)
            .map_err(ToolError::Failed),
        (None, None) => Ok(Some(WorkspaceFs::with_root("/", &[]))),
    }
}

/// [`Git::directory`] for a tool that starts git another way.
pub(crate) fn run_directory(
    workspace: Option<&WorkspaceConfig>,
    requested: Option<&str>,
    ctx: &ToolContext,
) -> Result<Option<String>, ToolError> {
    let asked = requested.map(|p| Value::String(p.to_owned()));
    match (&ctx.environment, workspace) {
        (Some(environment), _) if environment.backend == Backend::Host => {
            crate::environment::resolve_environment_cwd(asked.as_ref(), ctx)
        }
        (None, Some(config)) => {
            WorkspaceFs::for_agent(config, ctx)
                .and_then(|fs| fs.ensure_root().map_err(|e| e.to_string()))
                .map_err(ToolError::Failed)?;
            resolve_shell_cwd(asked.as_ref(), ctx, config).map(Some)
        }
        _ => Ok(requested.map(str::to_owned)),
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
        // The folder is allowed; the repository git finds from it must be
        // too. What is judged here is what every run of this call works with.
        let guard = match &files {
            None => None,
            Some(fs) => {
                let dir = match &cwd {
                    // [`Call::place`]
                    _ if name == "clone" => "/",
                    Some(dir) if !std::path::Path::new(dir).exists() => {
                        return Err(ToolError::Failed("spawn git ENOENT".into()));
                    }
                    Some(dir) => dir,
                    None => ".",
                };
                // These can turn a repository in the work tree into a submodule.
                let changes = matches!(name, "checkout" | "pull" | "stash" | "reset")
                    || (name == "branch" && truthy(args.get("checkout")));
                Some(open_guard(fs, dir, changes).map_err(not_executed)?)
            }
        };
        let connects = matches!(name, "pull" | "push" | "clone");
        let (mut lazy, mut unreached) = (Vec::new(), None);
        if let (Some(fs), Some(guard)) = (&files, &guard)
            && (connects || self.egress.is_none())
        {
            match promisors(fs, guard, cwd.as_deref().unwrap_or(".")) {
                Ok(found) => lazy = found,
                Err(e) if connects => return Err(e),
                // Most of them need nothing from there.
                Err(e) => unreached = Some(e.message().to_owned()),
            }
        }
        let call = Call {
            args,
            ctx,
            clones: name == "clone",
            files,
            guard,
            lazy,
            unreached,
            data_root: self.workspace.as_ref().map(|w| w.root_path.clone()),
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
    /// The folders this run may use ([`Git::files`]).
    files: Option<WorkspaceFs>,
    /// The repository git found from `cwd`, checked against `files`; `None`
    /// behind an execution environment's own boundary.
    guard: Option<Guard>,
    /// What a partial clone on this machine is completed from
    /// ([`promisors`]).
    lazy: Vec<Service>,
    /// Why nothing can be fetched for a partial clone.
    unreached: Option<String>,
    /// The call is a clone.
    clones: bool,
    /// The folder that holds the workspaces.
    data_root: Option<String>,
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

/// git's leading options in an execution environment, and how it is started
/// there: with the identity of the environment's tool home.
fn environment_git(
    environment: &ExecutionEnvironment,
) -> Result<(Vec<String>, ExecOptions), ToolError> {
    use crate::environment as env;
    let home = env::environment_tool_home(environment)?;
    let mut options = env::environment_shell_options(environment);
    options.timeout = Some(std::time::Duration::from_mins(2));
    let Some(home) = home else {
        return Ok((Vec::new(), options));
    };
    options.env.clone_from(&home.env);
    options.unset_env = env::HOST_IDENTITY_ENV
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    options
        .extra_read_write
        .push(home.dir.to_string_lossy().into_owned());
    Ok((home.git_args, options))
}

/// All that git answers in an execution environment on this machine, as
/// [`run_git_in_environment`] starts it: that one's output is for the model,
/// cut and masked, and nothing can be judged by it.
fn answer_in_environment(
    environment: &ExecutionEnvironment,
    args: &[String],
    cwd: &str,
    vars: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let words = |e: ToolError| js::trim(e.message()).to_owned();
    let (leading, mut options) = environment_git(environment).map_err(words)?;
    let offline = NO_NETWORK.map(|(k, v)| (k.to_owned(), v.to_owned()));
    let vars = vars.iter().cloned().chain(offline);
    crate::environment::set_all(&mut options.env, vars);
    let (env, mask) =
        crate::environment::whole_environment(environment, ID, options).map_err(words)?;
    let env = env.into_iter().map(|(k, v)| (k.into(), v.into()));
    octipus_agent::repo_git::answer(&[&leading[..], args].concat(), cwd, env)
        .map_err(|said| mask.text(&said))
}

/// `runGit` in the caller's execution environment: its cwd, its tool home's
/// git options and identity, its vault bindings, masked output. On this
/// host `cwd` was checked, and `vars` are laid over the environment.
/// `whole`: output that would be cut is an error.
fn run_git_in_environment(
    ctx: &ToolContext,
    environment: &ExecutionEnvironment,
    args: &[String],
    cwd: Option<&str>,
    vars: &[(String, String)],
    whole: bool,
) -> Result<String, ToolError> {
    use crate::environment as env;
    let directory = match cwd {
        Some(dir) if environment.backend == Backend::Host => dir.to_owned(),
        _ => {
            let requested = cwd.map(|c| Value::String(c.to_owned()));
            env::resolve_environment_cwd(requested.as_ref(), ctx)?.unwrap_or_default()
        }
    };
    let (leading, mut options) = environment_git(environment)?;
    let command: Vec<String> = std::iter::once("git".to_owned())
        .chain(leading)
        .chain(args.iter().cloned())
        .collect();
    env::set_all(&mut options.env, vars.iter().cloned());
    let said = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&said);
    options.on_data = Some(Arc::new(move |stream, bytes: &[u8]| {
        if stream == Stream::Stdout {
            count.fetch_add(bytes.len(), Ordering::Relaxed);
        }
    }));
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
    if whole && said.load(Ordering::Relaxed) > MAX_OUTPUT_SIZE {
        return Err(not_executed(
            "What git says about the repository is too long to be checked",
        ));
    }
    Ok(run.stdout)
}

/// Spawn `git` with `args` in `cwd`; its output, or stderr as the error.
/// `network`: it may connect to a remote; `whole` as in
/// [`run_git_in_environment`].
fn run_git(
    args: &[String],
    cwd: Option<&str>,
    vars: &[(String, String)],
    network: bool,
    whole: bool,
) -> Result<String, ToolError> {
    let in_environment = CALLER.with(|c| {
        c.borrow().as_ref().and_then(|ctx| {
            let environment = ctx.environment.as_ref()?;
            let mut vars = vars.to_vec();
            if !network {
                vars.extend(NO_NETWORK.map(|(k, v)| (k.to_owned(), v.to_owned())));
            }
            Some(run_git_in_environment(
                ctx,
                environment,
                args,
                cwd,
                &vars,
                whole,
            ))
        })
    });
    if let Some(result) = in_environment {
        return result;
    }
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env_clear()
        .envs(environment(network))
        .envs(vars.iter().map(|(k, v)| (k, v)))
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
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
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

/// Asks git on this machine, as the handler on this thread runs it.
fn ask(dir: &str, args: &[String], vars: &[(String, String)]) -> Result<Vec<u8>, String> {
    let environment = CALLER.with(|c| c.borrow().as_ref().and_then(|x| x.environment.clone()));
    match environment {
        None => octipus_agent::repo_git::ask(dir, args, vars),
        Some(environment) => answer_in_environment(&environment, args, dir, vars),
    }
}

/// The repository at `dir`, judged for the runs of one call.
fn open_guard(fs: &WorkspaceFs, dir: &str, untracked: bool) -> Result<Guard, String> {
    Guard::open(dir, untracked, &|repo| repository::allowed(fs, repo), &ask)
}

/// The configuration git reads in `cwd` of an execution environment with a
/// boundary of its own, with scopes.
// ponytail: needs git ≥ 2.26 (`--show-scope`); Node's per-file fallback for
// older git is not ported.
fn environment_config(cwd: Option<&str>) -> Result<Vec<ConfigEntry>, ToolError> {
    let failed = RefCell::new(None);
    let mut entries = read_config(|args| match run_git(args, cwd, &[], false, true) {
        Err(ToolError::Failed(e)) if e.contains("show-scope") => {
            tracing::debug!(err = e, "git config --show-scope failed");
            Ok(String::new())
        }
        said => said.map_err(|e| {
            let words = js::trim(e.message()).to_owned();
            failed.replace(Some(e));
            words
        }),
    })
    // The environment's own answer, else what the configuration holds.
    .map_err(|why| failed.take().unwrap_or_else(|| not_executed(why)))?;
    entries.retain(|e| e.key != "core.worktree");
    Ok(entries)
}

/// Whether anything is set for a remote of this name.
fn configured(entries: &[ConfigEntry], remote: &str) -> bool {
    let prefix = format!("remote.{remote}.");
    entries.iter().any(|e| {
        e.key
            .strip_prefix(&prefix)
            .is_some_and(|k| !k.contains('.'))
    })
}

/// The name of a remote that promised the objects a partial clone misses, by
/// any setting that makes git take it for one.
fn promisor(entry: &ConfigEntry) -> Option<&str> {
    if entry.key == "extensions.partialclone" {
        return Some(entry.value.as_str()).filter(|name| !name.is_empty());
    }
    let key = entry.key.strip_prefix("remote.")?;
    let off = matches!(
        entry.value.to_ascii_lowercase().as_str(),
        "false" | "no" | "off" | "0"
    );
    key.strip_suffix(".partialclonefilter")
        .or_else(|| key.strip_suffix(".promisor").filter(|_| !off))
}

/// Whether a remote that promised objects is gone: git takes its name for a
/// path then.
fn gone(remote: &str, urls: &[String]) -> bool {
    !remote.contains(['/', ':']) && urls == [remote]
}

/// A group (`remotes.<name>`) stands for several remotes, which are not
/// checked one by one.
fn no_group<'a>(
    mut entries: impl Iterator<Item = &'a ConfigEntry>,
    remote: &str,
) -> Result<(), ToolError> {
    let group = format!("remotes.{remote}");
    if entries.any(|e| e.key.eq_ignore_ascii_case(&group)) {
        return Err(not_executed(format!(
            "{remote} is a group of remotes; name one of them"
        )));
    }
    Ok(())
}

fn promisor_names(entries: &[ConfigEntry]) -> BTreeSet<&str> {
    entries.iter().filter_map(promisor).collect()
}

/// Where a git run may connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Nowhere,
    /// Only to the remote that promised what a partial clone misses.
    Promisor,
    Remote,
}

/// [`Guard::run`], with its refusals as the tool gives them.
fn judged(
    guard: &Guard,
    at: usize,
    args: &[&str],
    network: bool,
) -> Result<(Vec<String>, Vars), ToolError> {
    guard
        .run(at, args, network)
        .map_err(|e| match guard.repository() {
            // git's own words where there is no repository.
            Err(missing) if missing == e => ToolError::Failed(format!("{e}\n")),
            _ => not_executed(e),
        })
}

/// For answers this server reads: git's messages as they are written.
fn plain_words() -> (String, String) {
    ("LC_ALL".to_owned(), "C".to_owned())
}

/// What git says about a judged repository, the `at`th of the guard's, for a
/// decision of this server: all of it. git connects nowhere.
fn told(guard: &Guard, at: usize, dir: &str, args: &[&str]) -> Result<String, ToolError> {
    let (full, mut vars) = judged(guard, at, args, false)?;
    vars.push(plain_words());
    ask(dir, &full, &vars)
        .map(|said| js::trim(&String::from_utf8_lossy(&said)).to_owned())
        .map_err(|said| ToolError::Failed(guard.shown(&said)))
}

/// [`told`] behind the boundary of an execution environment.
fn told_in_environment(cwd: Option<&str>, args: &[&str]) -> Result<String, ToolError> {
    let full = hardened(args.iter().map(|a| (*a).to_owned()));
    run_git(&full, cwd, &[plain_words()], false, true).map(|out| js::trim(&out).to_owned())
}

/// Every git run in a judged repository: it takes only the listed settings
/// of the repository. `lazy`: git's options for a run that may fetch what a
/// partial clone misses ([`promisors`]).
fn guarded(
    guard: &Guard,
    cwd: &str,
    args: &[&str],
    reach: Reach,
    lazy: &[Service],
) -> Result<String, ToolError> {
    let network = match reach {
        Reach::Nowhere => false,
        Reach::Promisor => guard.entries().any(|e| promisor(e).is_some()),
        Reach::Remote => true,
    };
    let (mut full, vars) = judged(guard, 0, args, network)?;
    if network {
        // Before the command, after the options every run gets.
        let command = full.len() - args.len();
        let options = lazy
            .iter()
            .flat_map(|s| ["-c".to_owned(), s.option.clone()]);
        full.splice(command..command, options);
    }
    let out = run_git(&full, Some(cwd), &vars, network, false);
    guard.settle().map_err(ToolError::Failed)?;
    match out {
        Ok(out) => Ok(js::trim(&out).to_owned()),
        Err(ToolError::Failed(said)) => Err(ToolError::Failed(guard.shown(&said))),
        Err(ToolError::NotExecuted(m)) => Err(ToolError::NotExecuted(m)),
    }
}

impl Call<'_> {
    fn arg(&self, key: &str) -> Option<&Value> {
        self.args.get(key)
    }

    /// A git run in the call's directory.
    fn run(&self, args: &[&str], reach: Reach) -> Result<String, ToolError> {
        if let Some(guard) = &self.guard {
            return guarded(guard, self.place(), args, reach, &self.lazy);
        }
        self.run_behind_boundary(args, reach)
    }

    /// What git says for a decision of this server ([`told`]). In an
    /// environment with a boundary of its own the questions start no program
    /// and connect nowhere, whatever the repository configures.
    fn told(&self, args: &[&str]) -> Result<String, ToolError> {
        match &self.guard {
            Some(guard) => told(guard, 0, self.place(), args),
            None => told_in_environment(self.cwd, args),
        }
    }

    /// Where git runs on this machine: a clone in `/`, so that it reads no
    /// repository's configuration but the new one's, like the `Guard` of it.
    fn place(&self) -> &str {
        if self.clones {
            return "/";
        }
        self.cwd.unwrap_or(".")
    }

    /// A git run in an execution environment with a boundary of its own.
    fn run_behind_boundary(&self, args: &[&str], reach: Reach) -> Result<String, ToolError> {
        let entries = environment_config(self.cwd)?;
        let network = match reach {
            Reach::Nowhere => false,
            Reach::Promisor => !promisor_names(&entries).is_empty(),
            Reach::Remote => true,
        };
        let options = judge(&entries, network).map_err(|keys| not_executed(refusal(&keys)))?;
        let mut lazy = Vec::new();
        if network && !self.clones {
            for remote in promisor_names(&entries) {
                let urls = lines(&self.told(&["ls-remote", "--get-url", "--", remote])?);
                // No option can be set for a name with "=" in it.
                let must = remote.contains('=') || (reach == Reach::Remote && !gone(remote, &urls));
                match self.environment_service("upload-pack", &urls) {
                    Ok(None) => {}
                    Ok(Some(service)) => {
                        let option = service.for_remote(remote)?.option;
                        lazy.extend(["-c".to_owned(), option]);
                    }
                    Err(e) if must => return Err(e),
                    // It is said when git needs something from there.
                    Err(e) => {
                        let why = format!("echo {} >&2; exit 128 #", shell_quote(e.message()));
                        lazy.extend(["-c".to_owned(), format!("remote.{remote}.uploadpack={why}")]);
                    }
                }
            }
        }
        let full = hardened(
            options
                .into_iter()
                .chain(lazy)
                .chain(args.iter().map(|s| (*s).to_owned())),
        );
        run_git(&full, self.cwd, &[], network, false).map(|out| js::trim(&out).to_owned())
    }

    /// The URLs git contacts for `remote`, as git resolves them after
    /// `insteadOf`, for a push all of them, with `pushurl` and
    /// `pushInsteadOf`. Asking git touches no network.
    fn remote_urls(&self, push: bool, remote: &str) -> Result<Vec<String>, ToolError> {
        let mut ask = vec!["ls-remote", "--get-url", "--", remote];
        if self.clones {
            // A clone reads no repository's configuration but the new one's.
            ask.insert(0, "--git-dir=/dev/null");
        }
        let mut urls = lines(&self.told(&ask)?);
        if !push {
            return Ok(urls);
        }
        let entries = match &self.guard {
            Some(guard) => guard
                .repositories()
                .next()
                .map_or_else(Vec::new, |(_, entries)| entries.to_vec()),
            None => environment_config(self.cwd)?,
        };
        // A path or URL can be the name of a remote too: git decides, also
        // by the files it kept remotes in once.
        let pushed = ["remote", "get-url", "--push", "--all", "--", remote];
        match self.told(&pushed) {
            Ok(found) => urls.extend(lines(&found)),
            Err(e)
                if remote.contains(['/', ':'])
                    && e.message().contains("No such remote")
                    && !configured(&entries, remote) =>
            {
                let rules: Vec<String> = entries
                    .iter()
                    .filter(|e| e.key.starts_with("url.") && e.key.ends_with(".pushinsteadof"))
                    .map(|e| format!("{} {}", e.key, e.value))
                    .collect();
                let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
                urls.extend(rewrite_insteadof(remote, &rules));
            }
            Err(e) => return Err(e),
        }
        Ok(urls)
    }

    /// A run that is no pull, push or clone. Under a policy it connects
    /// nowhere: what it would fetch was not judged. Nor does it when the
    /// source of a partial clone cannot be used.
    fn git(&self, args: &[&str]) -> Result<String, ToolError> {
        let reach = if self.egress.is_some() || self.unreached.is_some() {
            Reach::Nowhere
        } else {
            Reach::Promisor
        };
        self.run(args, reach)
            .map_err(|e| match (e, &self.unreached) {
                (ToolError::Failed(said), Some(why)) => ToolError::Failed(format!(
                    "{}\nThis is a partial clone, and what it left out cannot be fetched: {why}",
                    said.trim_end()
                )),
                (e, _) => e,
            })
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
        let service = self.service_option(false, &remote)?;
        self.judge_remote(false, &remote)?;
        args.splice(1..1, service.iter().map(|s| s.option.clone()));
        let out = self.run(&refs(&args), Reach::Remote)?;
        Ok(json!({ "success": true, "output": out }))
    }

    fn push(&self) -> Result<Value, ToolError> {
        let remote = self.remote()?;
        // git would look the push URL up as the name of a remote to negotiate.
        let negotiate = ["-c", "push.negotiate=false"].map(str::to_owned);
        let mut args = vec!["push".to_owned(), "--no-recurse-submodules".into()];
        if truthy(self.arg("setUpstream")) {
            args.push("-u".into());
        }
        args.push("--".into());
        args.push(remote.clone());
        if truthy(self.arg("branch")) {
            args.push(git_refspec(self.arg("branch"))?);
        }
        let service = self.service_option(true, &remote)?;
        self.judge_remote(true, &remote)?;
        args.splice(1..1, service.iter().map(|s| s.option.clone()));
        args.splice(0..0, negotiate);
        let out = self.run(&refs(&args), Reach::Remote)?;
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
        let url = git_argument(self.arg("url"), "url")?;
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
        if let Some(fs) = &self.files {
            self.clone_here(fs, args, &url, &path)?;
        } else {
            let service = self.environment_service("upload-pack", std::slice::from_ref(&url))?;
            args.extend(service.map(|s| s.option));
            args.extend(["--".to_owned(), url.clone()]);
            args.extend(dest);
            self.judge_remote(false, &url)?;
            self.run(&refs(&args), Reach::Remote)?;
        }
        Ok(json!({ "cloned": self.args["url"], "path": path }))
    }

    /// `git <args> <url>` into `path`, both from the run's directory and
    /// where `fs` allows. The URL that is judged is the one that is cloned.
    fn clone_here(
        &self,
        fs: &WorkspaceFs,
        mut args: Vec<String>,
        url: &str,
        path: &str,
    ) -> Result<(), ToolError> {
        let target = clone_target(fs, self.cwd, path)?;
        let mut url = url.to_owned();
        let mut service = None;
        if local_push_url(&url) {
            if scheme_before(&url, "://").is_some() {
                // What a `file:` URL asks for: `depth` applies.
                args.push("--no-local".into());
            }
            let base = self
                .cwd
                .map_or_else(process_directory, |d| Ok(d.to_owned()))?;
            let source =
                repository::local_source(fs, &base, &url, false, &ask).map_err(not_executed)?;
            url.clone_from(&source.path);
            service = Service::new("upload-pack", vec![(url.clone(), source)])?;
        }
        args.extend(service.iter().map(|s| s.option.clone()));
        self.judge_remote(false, &url)?;
        let staged = staged::Staged::new(fs, self.data_root.as_deref(), &target)
            .map_err(ToolError::Failed)?;
        let made = staged.path();
        // The files follow once the repository is where it belongs.
        args.extend(["--no-checkout", "--quiet", "--", &url, &made].map(str::to_owned));
        self.run(&refs(&args), Reach::Remote).map_err(|e| match e {
            ToolError::Failed(m) => ToolError::Failed(staged.shown(&m)),
            ToolError::NotExecuted(m) => ToolError::NotExecuted(m),
        })?;
        finish_clone(self.ctx, fs, staged, self.egress)
    }

    /// `judgeRemote`: under a policy, the URLs git will contact, as git
    /// resolves them (asking git touches no network).
    fn judge_remote(&self, push: bool, remote: &str) -> Result<(), ToolError> {
        let Some(judge) = self.egress else {
            return Ok(());
        };
        let mut urls = self.remote_urls(push, remote)?;
        // Those a partial clone may fetch from on the way.
        match &self.guard {
            Some(guard) => {
                for (.., found) in promised(guard, self.place())? {
                    urls.extend(found);
                }
            }
            None if self.clones => {}
            None => {
                let entries = environment_config(self.cwd)?;
                no_group(entries.iter(), remote)?;
                for name in promisor_names(&entries) {
                    let ask = ["ls-remote", "--get-url", "--", name];
                    urls.extend(lines(&self.told(&ask)?));
                }
            }
        }
        enforce_git_remotes(judge, self.ctx, ID, &urls)
    }

    /// The option that starts git's other half ([`Service`]) for a push,
    /// else a pull, to `remote`: every repository on this machine that it
    /// stands for lies in the folders this run may use.
    fn service_option(&self, push: bool, remote: &str) -> Result<Option<Service>, ToolError> {
        let service = if push { "receive-pack" } else { "upload-pack" };
        let (Some(fs), Some(guard)) = (&self.files, &self.guard) else {
            return self.environment_service(service, &self.remote_urls(push, remote)?);
        };
        let Ok(repo) = guard.repository() else {
            // git says so itself.
            return Ok(None);
        };
        no_group(guard.entries(), remote)?;
        // git goes to the top of the work tree before it reads a path, and
        // stays where it is in a bare repository.
        let base = repo.top.as_deref().unwrap_or_else(|| self.place());
        let sources = local_sources(fs, base, self.remote_urls(push, remote)?, push)?;
        Service::new(service, sources)
    }

    /// [`Service`] in an execution environment with a boundary of its own, for
    /// the paths among `urls`.
    fn environment_service(
        &self,
        name: &str,
        urls: &[String],
    ) -> Result<Option<Service>, ToolError> {
        let local: Vec<&String> = urls.iter().filter(|u| local_push_url(u)).collect();
        if local.is_empty() {
            return Ok(None);
        }
        let cwd = || {
            let requested = self.cwd.map(|c| Value::String(c.to_owned()));
            crate::environment::resolve_environment_cwd(requested.as_ref(), self.ctx)
                .map(Option::unwrap_or_default)
        };
        // git goes to the top of the work tree before it reads a path; a clone
        // and a bare repository stay where they are.
        let base = if self.clones {
            cwd()?
        } else {
            match told_in_environment(self.cwd, &["rev-parse", "--show-toplevel"]) {
                Err(e) if e.message().contains("must be run in a work tree") => cwd()?,
                top => top?,
            }
        };
        let mut options = Vec::new();
        for url in local {
            options.extend(environment_source(&base, url)?);
        }
        let git: Vec<String> = std::iter::once("git".to_owned())
            .chain(hardened(options))
            .chain(std::iter::once(name.to_owned()))
            .map(|a| shell_quote(&a))
            .collect();
        let offline = NO_NETWORK.map(|(name, value)| format!("{name}={value}"));
        Ok(Some(Service {
            option: format!("--{name}={} {}", offline.join(" "), git.join(" ")),
            _sources: Vec::new(),
        }))
    }
}

/// The options that switch off what the repository at `url`, a path from
/// `base` or a `file:` URL, configures behind an environment's boundary.
fn environment_source(base: &str, url: &str) -> Result<Vec<String>, ToolError> {
    let path = if scheme_before(url, "://").is_some() {
        repository::file_url_path(url).map_err(not_executed)?
    } else {
        url.to_owned()
    };
    // Links are there, not here: what a later `..` leaves is not known.
    let up = |part: &&str| matches!(*part, "" | "." | "..");
    if path.split('/').skip_while(up).any(|part| part == "..") || path.starts_with('~') {
        return Err(not_executed(format!(
            "{url} cannot be checked in this environment; use an absolute path without \"..\""
        )));
    }
    let path = resolve(&[base, &path]);
    // git tries the name with `.git` too, and looks for no repository above.
    let ask = [
        "rev-parse",
        "--git-dir",
        "--is-inside-work-tree",
        "--show-prefix",
    ];
    let itself = match told_in_environment(Some(&path), &ask) {
        // A folder below the top of a work tree has a prefix as well.
        Ok(said) => {
            matches!(said.split('\n').next(), Some("." | ".git")) || said.ends_with("\ntrue")
        }
        Err(e) => {
            // A bundle configures nothing.
            let heads = ["bundle", "list-heads", &path];
            return match told_in_environment(Some(base), &heads) {
                Ok(_) => Ok(Vec::new()),
                Err(_) => Err(e),
            };
        }
    };
    if !itself {
        return Err(not_executed(format!(
            "{url} is not a git repository itself; name its folder in full"
        )));
    }
    judge(&environment_config(Some(&path))?, false).map_err(|keys| {
        not_executed(format!(
            "The repository {path} on this machine: {}",
            refusal(&keys)
        ))
    })
}

/// The repositories on this machine among `urls`, by the path git gives its
/// other half; each lies where `fs` allows.
fn local_sources(
    fs: &WorkspaceFs,
    base: &str,
    urls: Vec<String>,
    push: bool,
) -> Result<Vec<(String, Source)>, ToolError> {
    urls.into_iter()
        .filter(|url| local_push_url(url))
        .map(|url| {
            let source = repository::local_source(fs, base, &url, push, &ask)?;
            let given = match scheme_before(&url, "://") {
                Some(_) => repository::file_url_path(&url)?,
                None => url,
            };
            Ok((given, source))
        })
        .collect::<Result<_, String>>()
        .map_err(not_executed)
}

/// The remotes that promised objects to the repositories of `guard`, whose
/// first is asked in `place`: the folder git reads their paths from, the name
/// and the URLs.
type Promised = (String, String, Vec<String>);

fn promised(guard: &Guard, place: &str) -> Result<Vec<Promised>, ToolError> {
    let mut out = Vec::new();
    for (at, (repo, entries)) in guard.repositories().enumerate() {
        let dir = repo.top.as_deref().unwrap_or(place);
        for remote in promisor_names(entries) {
            let urls = told(guard, at, dir, &["ls-remote", "--get-url", "--", remote])?;
            out.push((dir.to_owned(), remote.to_owned(), lines(&urls)));
        }
    }
    Ok(out)
}

/// In a partial clone any command may fetch from the remote that promised
/// the missing objects, a submodule's from its own. For each on this machine,
/// the git option (`key=value`) with which that runs the checked [`Service`].
fn promisors(fs: &WorkspaceFs, guard: &Guard, place: &str) -> Result<Vec<Service>, ToolError> {
    // The options count in submodules too, so one name stands for all.
    let mut named: BTreeMap<String, Vec<(String, Source)>> = BTreeMap::new();
    for (dir, remote, urls) in promised(guard, place)? {
        let gone = gone(&remote, &urls);
        let found = match local_sources(fs, &dir, urls, false) {
            Err(_) if gone => continue,
            found => found?,
        };
        named.entry(remote).or_default().extend(found);
    }
    let mut out = Vec::new();
    for (remote, sources) in named {
        let Some(service) = Service::new("upload-pack", sources)? else {
            continue;
        };
        out.push(service.for_remote(&remote)?);
    }
    Ok(out)
}

/// `localReceivePack`: for a run that reaches repositories on this machine,
/// git's other half, which does not inherit the options of the run: with
/// their settings judged, and connecting nowhere.
struct Service {
    option: String,
    /// What the other half works with.
    _sources: Vec<Source>,
}

impl Service {
    /// The option that uses an upload-pack for whatever is fetched from
    /// `remote`.
    fn for_remote(mut self, remote: &str) -> Result<Self, ToolError> {
        // `-c` ends the key at the first of these.
        if remote.contains('=') {
            return Err(not_executed(format!(
                "The remote {remote} of a partial clone has a name with \"=\" in it"
            )));
        }
        let command = self.option.trim_start_matches("--upload-pack=");
        self.option = format!("remote.{remote}.uploadpack={command}");
        Ok(self)
    }

    /// `sources`: the repositories, each by the path git gives the service.
    /// Whatever that path leads to by then, the service opens the one that
    /// was judged. `None` off-machine.
    fn new(name: &str, sources: Vec<(String, Source)>) -> Result<Option<Self>, ToolError> {
        let mut cases = String::new();
        for (given, source) in &sources {
            let Some(guard) = &source.guard else {
                continue;
            };
            let command = guard.service(name).map_err(|e| {
                not_executed(format!(
                    "The repository {} on this machine: {e}",
                    source.path
                ))
            })?;
            // A clone names the git directory itself.
            let _ = write!(
                cases,
                "{}|{}) exec {command} {};; ",
                shell_quote(given),
                shell_quote(&format!("{}/.git", given.trim_end_matches('/'))),
                shell_quote(&source.path)
            );
        }
        if cases.is_empty() {
            return Ok(None);
        }
        let script = format!(
            "case \"$1\" in {cases}esac; echo \"The repository $1 was not checked\" >&2; exit 128"
        );
        Ok(Some(Self {
            option: format!("--{name}=sh -c {} git-service", shell_quote(&script)),
            _sources: sources.into_iter().map(|(_, s)| s).collect(),
        }))
    }
}

fn process_directory() -> Result<String, ToolError> {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| ToolError::Failed(format!("The working directory cannot be read: {e}")))
}

/// Where a clone goes that is asked for at `path`, from the run's directory
/// `cwd`: the canonical path, where `fs` allows.
pub(crate) fn clone_target(
    fs: &WorkspaceFs,
    cwd: Option<&str>,
    path: &str,
) -> Result<String, ToolError> {
    if path.is_empty() {
        return Err(not_executed(
            "Name the folder to clone into (path): the URL does not end in a repository name",
        ));
    }
    let base = cwd.map_or_else(process_directory, |d| Ok(d.to_owned()))?;
    let target = resolve(&[&base, path]);
    fs.resolve(&target)
        .map_err(|_| not_executed(fs.refusal_message(&target)))
}

/// [`finish_clone`] for a tool that made the clone in another way.
pub(crate) fn place_clone(
    ctx: &ToolContext,
    fs: &WorkspaceFs,
    staged: staged::Staged,
    egress: Option<&dyn EgressJudge>,
) -> Result<(), ToolError> {
    let _caller = CallerScope::enter(ctx);
    finish_clone(ctx, fs, staged, egress)
}

/// Puts a finished clone in its folder and writes its files there, as `git
/// clone` does at its end. That may connect once more, for the operator's
/// filter (Git LFS) or for what a partial clone left out, so the remotes are
/// checked as the repository has them now.
fn finish_clone(
    ctx: &ToolContext,
    fs: &WorkspaceFs,
    staged: staged::Staged,
    egress: Option<&dyn EgressJudge>,
) -> Result<(), ToolError> {
    let target = staged.settle(fs).map_err(ToolError::Failed)?;
    let unfinished = |e: ToolError| {
        ToolError::Failed(format!(
            "The clone succeeded, but its files could not be written: {}",
            e.message()
        ))
    };
    let guard = open_guard(fs, &target, true).map_err(ToolError::Failed)?;
    let head = ["rev-parse", "--verify", "-q", "HEAD"];
    match told(&guard, 0, &target, &head) {
        Ok(_) => {}
        // A repository without commits has no files.
        Err(e) if e.message().is_empty() => return Ok(()),
        Err(e) => return Err(unfinished(e)),
    }
    for (at, (repo, entries)) in guard.repositories().enumerate() {
        let dir = repo.top.as_deref().unwrap_or(&target);
        let remotes: BTreeMap<&str, &str> = entries
            .iter()
            .filter(|e| e.in_repository())
            .filter_map(|e| {
                let name = e.key.strip_prefix("remote.")?.strip_suffix(".url")?;
                Some((name, e.value.as_str()))
            })
            .collect();
        for (remote, url) in remotes {
            // The operator may keep a copy elsewhere (`insteadOf`).
            local_sources(fs, dir, vec![url.to_owned()], false).map_err(unfinished)?;
            if let Some(judge) = egress {
                let ask = ["ls-remote", "--get-url", "--", remote];
                let urls = told(&guard, at, dir, &ask)?;
                enforce_git_remotes(judge, ctx, ID, &lines(&urls)).map_err(unfinished)?;
            }
        }
    }
    let lazy = promisors(fs, &guard, &target).map_err(unfinished)?;
    let files = ["read-tree", "-m", "-u", "HEAD"];
    guarded(&guard, &target, &files, Reach::Remote, &lazy)
        .map(drop)
        .map_err(unfinished)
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

    /// A run in an environment cuts long output, which is no answer.
    #[test]
    fn an_answer_that_would_be_cut_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().to_str().unwrap();
        let file = dir.path().join("config");
        let long = "d".repeat(MAX_OUTPUT_SIZE);
        std::fs::write(file, format!("[a]\n\tb = {long}\n")).unwrap();
        let environment = ExecutionEnvironment {
            backend: Backend::Host,
            host_identity: true,
            roots: vec![at.to_owned()],
            ..ExecutionEnvironment::default()
        };
        let ctx = ToolContext::default();
        let run = |whole: bool| {
            let args = ["config", "--file", "config", "--list"].map(String::from);
            run_git_in_environment(&ctx, &environment, &args, Some(at), &[], whole)
        };
        assert_eq!(run(false).unwrap().len(), MAX_OUTPUT_SIZE);
        assert!(matches!(run(true), Err(ToolError::NotExecuted(m)) if m.contains("too long")));
    }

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
        let guard = octipus_agent::repo_git::open(dir.path(), false).unwrap();
        let entries: Vec<_> = guard.entries().cloned().collect();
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
