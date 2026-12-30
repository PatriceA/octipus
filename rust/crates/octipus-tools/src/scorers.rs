//! The tool side of the swarm scorer gate (src/core/swarm/scorers.ts):
//! `parseScorers` and `commandScorerShapeError` for the `spawn_child`
//! arguments, and [`ToolScorerHost`], the [`ScorerHost`] that runs
//! `file_exists` and `command_exit_zero` with the child's workspace,
//! permission, flow label and shell policy, and measures the child's tree for
//! `files_touched` against a baseline taken once per child.
//!
//! A command runs in the child's execution environment like its shell
//! tool's (`shellOperationsFor`, with the environment's vault bindings and
//! tool home); in an SSH environment `file_exists` and the measured tree
//! are the remote account's ([`crate::remote_fs`]). A shared-space child
//! is decided by `routeApprovalFor`'s space branch ([`crate::space_route`])
//! when its caller carries the space scope, and refused non-retryably when
//! it does not. Not applied: the approved CLI kubeconfig. The flow guard is [`crate::flow_guard`]'s: the session's
//! live label, its group-channel audience and e-mail runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    MAX_REGEX_PATTERN_LEN, NotEvaluated, Scorer, ScorerFailure, ScorerHost, ScorerTarget,
    format_command_output, looks_catastrophic, truncate,
};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::OnceCell;

use crate::environment::Backend;
use crate::middleware::{Caller, Route, route_approval};
use crate::paths::{relative, resolve};
use crate::permissions::{self, Level, Rules, Scope};
use crate::shell::exec::{self, ExecOptions, ShellExecResult};
use crate::shell::policy::basename as program_name;
use crate::shell::sandbox::{SandboxMode, runner_for};
use crate::shell::{
    SandboxOptions, ShellConfig, command_policy_violation, match_elevated_command,
    permission_action, tokenize_safe, with_host_services,
};
use crate::workspace_fs::WorkspaceFs;
use crate::workspace_snapshot::{
    SNAPSHOT_MAX_FILES, WorkspaceSnapshot, count_changed_files, snapshot_workspace,
};
use crate::{ToolContext, ToolError};

/// `DEFAULT_COMMAND_SCORER_TIMEOUT_MS`.
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 120_000;
/// `MAX_COMMAND_SCORER_TIMEOUT_MS`: a gate is a check, not the run.
pub const MAX_COMMAND_TIMEOUT_MS: u64 = 600_000;
/// `MIN_COMMAND_SCORER_TIMEOUT_MS`: below it nothing can pass.
pub const MIN_COMMAND_TIMEOUT_MS: u64 = 1_000;
/// `MAX_COMMAND_SCORER_LEN`.
pub const MAX_COMMAND_LEN: usize = 500;
/// Most scorers one `spawn_child` call may attach.
const MAX_SCORERS: usize = 20;

/// Shells, which take a command string safe mode cannot see into.
const SHELL_INTERPRETERS: [&str; 9] = [
    "sh", "bash", "zsh", "ksh", "dash", "ash", "fish", "csh", "tcsh",
];
/// Flags that hand a shell a command string (`-s` deliberately absent).
const SHELL_STRING_FLAGS: [&str; 2] = ["-c", "--command"];
/// Flags whose value is executed as a command line: `env -S "sh -c id"`.
const RUNS_A_COMMAND_STRING: [&str; 4] = ["-S", "--split-string", "-c", "--command"];
/// Shell builtins: no binary to spawn.
const SHELL_BUILTINS: [&str; 17] = [
    "cd", "export", "source", ".", "eval", "exec", "alias", "unset", "set", "shift", "trap",
    "ulimit", "umask", "wait", "jobs", "fg", "bg",
];

// ── parseScorers ─────────────────────────────────────────────────────────

/// JavaScript's `String(v)` for the `got "…"` of an unknown kind.
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(Some(x))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(other) => js::stringify(other),
    }
}

/// A non-empty JavaScript string.
fn non_empty(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `Number.isInteger(v)` for a JSON number, as the integer.
fn js_integer(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite() && n.fract() == 0.0)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a non-negative integral double; a value past u64 saturates"
)]
const fn to_u64(n: f64) -> u64 {
    n as u64
}

/// `parseTarget`: anything but `output`/`notes` is ignored.
fn parse_target(on: Option<&Value>) -> Option<ScorerTarget> {
    match on.and_then(Value::as_str) {
        Some("output") => Some(ScorerTarget::Output),
        Some("notes") => Some(ScorerTarget::Notes),
        _ => None,
    }
}

/// `parseScorers(raw)`: the validated scorers of a `spawn_child` call, or
/// the first invalid entry's error (fail loud, never dropped). Absent or
/// `null` is no scorers.
///
/// # Errors
/// Node's message for the first invalid entry.
pub fn parse_scorers(raw: Option<&Value>) -> Result<Vec<Scorer>, String> {
    parse_at(raw, 0)
}

#[allow(clippy::too_many_lines)] // Node's switch, one arm per kind
fn parse_at(raw: Option<&Value>, depth: u8) -> Result<Vec<Scorer>, String> {
    let entries = match raw {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("scorers must be an array".into()),
    };
    if entries.len() > MAX_SCORERS {
        return Err(format!("too many scorers (max {MAX_SCORERS})"));
    }
    let empty = Map::new();
    let mut scorers = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        // An array is an object to JavaScript, with none of these keys.
        let e = match entry {
            Value::Object(o) => o,
            Value::Array(_) => &empty,
            _ => return Err(format!("scorers[{i}] must be an object")),
        };
        let kind = e.get("kind");
        scorers.push(match kind.and_then(Value::as_str) {
            Some("any_of") => {
                if depth > 0 {
                    return Err(format!(
                        "scorers[{i}] (any_of) cannot be nested inside another any_of"
                    ));
                }
                match e.get("scorers") {
                    Some(Value::Array(a)) if a.len() >= 2 => {}
                    _ => {
                        return Err(format!(
                            "scorers[{i}].scorers (any_of) must be an array of at least 2 scorers"
                        ));
                    }
                }
                Scorer::AnyOf {
                    scorers: parse_at(e.get("scorers"), depth + 1)
                        .map_err(|inner| format!("scorers[{i}].{inner}"))?,
                }
            }
            Some("non_empty") => Scorer::NonEmpty,
            Some("contains") => {
                let Some(value) = non_empty(e.get("value")) else {
                    return Err(format!(
                        "scorers[{i}].value (contains) must be a non-empty string"
                    ));
                };
                Scorer::Contains {
                    value: value.to_owned(),
                    on: parse_target(e.get("on")),
                }
            }
            Some("regex") => {
                let Some(pattern) = non_empty(e.get("pattern")) else {
                    return Err(format!(
                        "scorers[{i}].pattern (regex) must be a non-empty string"
                    ));
                };
                if js::utf16_len(pattern) > MAX_REGEX_PATTERN_LEN {
                    return Err(format!(
                        "scorers[{i}].pattern (regex) exceeds {MAX_REGEX_PATTERN_LEN} chars"
                    ));
                }
                if looks_catastrophic(pattern) {
                    return Err(format!(
                        "scorers[{i}].pattern (regex) has nested quantifiers prone to catastrophic backtracking — simplify it"
                    ));
                }
                let flags = match e.get("flags") {
                    None => None,
                    Some(Value::String(f)) => Some(f.clone()),
                    Some(_) => {
                        return Err(format!("scorers[{i}].flags (regex) must be a string"));
                    }
                };
                Scorer::Regex {
                    pattern: pattern.to_owned(),
                    flags,
                    on: parse_target(e.get("on")),
                }
            }
            Some("json") => {
                let required_keys = match e.get("requiredKeys") {
                    None => None,
                    Some(Value::Array(a)) if a.iter().all(Value::is_string) => Some(
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect(),
                    ),
                    Some(_) => {
                        return Err(format!(
                            "scorers[{i}].requiredKeys (json) must be an array of strings"
                        ));
                    }
                };
                let object = match e.get("object") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => {
                        return Err(format!("scorers[{i}].object (json) must be a boolean"));
                    }
                };
                Scorer::Json {
                    required_keys,
                    object,
                }
            }
            Some("file_exists") => {
                let Some(path) = non_empty(e.get("path")) else {
                    return Err(format!(
                        "scorers[{i}].path (file_exists) must be a non-empty string"
                    ));
                };
                Scorer::FileExists {
                    path: path.to_owned(),
                }
            }
            Some("side_effect") => {
                let mut bounds = [None; 3];
                for (slot, key) in bounds
                    .iter_mut()
                    .zip(["minFilesChanged", "minCommandsRun", "maxToolErrors"])
                {
                    let Some(v) = e.get(key) else { continue };
                    match js_integer(v).filter(|n| *n >= 0.0) {
                        Some(n) => *slot = Some(to_u64(n)),
                        None => {
                            return Err(format!(
                                "scorers[{i}].{key} (side_effect) must be a non-negative integer"
                            ));
                        }
                    }
                }
                let require_working_tools = match e.get("requireWorkingTools") {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(_) => {
                        return Err(format!(
                            "scorers[{i}].requireWorkingTools (side_effect) must be a boolean"
                        ));
                    }
                };
                if bounds.iter().all(Option::is_none) && !require_working_tools {
                    return Err(format!(
                        "scorers[{i}] (side_effect) needs at least one of minFilesChanged, minCommandsRun, maxToolErrors, requireWorkingTools"
                    ));
                }
                let [min_files_changed, min_commands_run, max_tool_errors] = bounds;
                Scorer::SideEffect {
                    min_files_changed,
                    min_commands_run,
                    max_tool_errors,
                    require_working_tools,
                }
            }
            Some("command_exit_zero") => parse_command(i, e)?,
            _ => {
                return Err(format!(
                    "scorers[{i}].kind must be one of non_empty|contains|regex|json|file_exists|side_effect|command_exit_zero (got \"{}\")",
                    js_string(kind)
                ));
            }
        });
    }
    Ok(scorers)
}

fn parse_command(i: usize, e: &Map<String, Value>) -> Result<Scorer, String> {
    let Some(raw) = e
        .get("command")
        .and_then(Value::as_str)
        .filter(|c| !js::trim(c).is_empty())
    else {
        return Err(format!(
            "scorers[{i}].command (command_exit_zero) must be a non-empty string"
        ));
    };
    if js::utf16_len(raw) > MAX_COMMAND_LEN {
        return Err(format!(
            "scorers[{i}].command (command_exit_zero) must be at most {MAX_COMMAND_LEN} characters"
        ));
    }
    let timeout_ms = match e.get("timeoutMs") {
        None => None,
        Some(v) => {
            let Some(n) = js_integer(v).filter(|n| *n > 0.0) else {
                return Err(format!(
                    "scorers[{i}].timeoutMs (command_exit_zero) must be a positive integer"
                ));
            };
            let n = to_u64(n);
            // Rejected, not clamped: a deadline nothing can meet is a
            // guaranteed failure blamed on the child.
            if n < MIN_COMMAND_TIMEOUT_MS {
                return Err(format!(
                    "scorers[{i}].timeoutMs (command_exit_zero) must be at least {MIN_COMMAND_TIMEOUT_MS}ms — anything shorter cannot complete"
                ));
            }
            if n > MAX_COMMAND_TIMEOUT_MS {
                return Err(format!(
                    "scorers[{i}].timeoutMs (command_exit_zero) must be at most {MAX_COMMAND_TIMEOUT_MS}"
                ));
            }
            Some(n)
        }
    };
    let command = js::trim(raw);
    // A command that cannot spawn as argv is a guaranteed gate failure,
    // found only after a whole child run: refuse it here instead.
    if let Some(error) = command_scorer_shape_error(command) {
        return Err(format!("scorers[{i}].command (command_exit_zero) {error}"));
    }
    Ok(Scorer::CommandExitZero {
        command: command.to_owned(),
        timeout_ms,
    })
}

// ── command shape ────────────────────────────────────────────────────────

/// `commandScorerShapeError`: why this command can never pass the gate,
/// phrased for the model that wrote it.
#[must_use]
pub fn command_scorer_shape_error(command: &str) -> Option<String> {
    if let Some(shell) = names_shell_with_command_string(command) {
        return Some(format!(
            "runs a shell with a command string ({shell}), which defeats the argv-only guarantee. Give the command directly, e.g. \"npm test\" or \"python3 -m unittest discover\"."
        ));
    }
    let Some(argv) = tokenize_safe(command) else {
        return Some(
            "contains shell syntax (&&, ||, |, ;, <, >, $(), backticks, braces or a newline) and is run as argv with no shell, so it cannot be parsed. Give ONE command — \"npm test\", \"python3 -m unittest discover\" — and let the child's own working directory apply instead of prefixing a `cd`."
                .into(),
        );
    };
    let head = program_name(argv.first().map_or("", String::as_str));
    SHELL_BUILTINS.contains(&head.as_str()).then(|| {
        format!(
            "starts with the shell builtin \"{head}\", which is not an executable and cannot be spawned. Drop it and give the command itself — the child already runs in its own workspace."
        )
    })
}

/// `text.trim().split(/\s+/)`.
fn js_words(text: &str) -> Vec<&str> {
    js::trim(text)
        .split(js::js_space)
        .filter(|w| !w.is_empty())
        .collect()
}

/// `/^-[a-z]*c[a-z]*$/`: a short-flag cluster carrying `c`.
fn short_cluster_with_c(t: &str) -> bool {
    t.strip_prefix('-')
        .is_some_and(|r| r.contains('c') && r.bytes().all(|b| b.is_ascii_lowercase()))
}

/// `/^-{1,2}[a-z][a-z0-9-]*$/i`: a flag whose value may follow.
fn is_flag(t: &str) -> bool {
    let name = |r: Option<&str>| {
        r.is_some_and(|r| {
            r.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    };
    name(t.strip_prefix("--")) || name(t.strip_prefix('-'))
}

/// `namesShellWithCommandString`: the shell a command hands a command string
/// to, read from the argv it tokenizes to so a wrapper or quote cannot hide
/// it.
fn names_shell_with_command_string(command: &str) -> Option<String> {
    let argv: Vec<String> = tokenize_safe(command)
        .unwrap_or_else(|| js_words(command).into_iter().map(str::to_owned).collect());
    for (i, token) in argv.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| argv[p].as_str());
        // A command LINE only as the value of a flag that runs one.
        if prev.is_some_and(|p| RUNS_A_COMMAND_STRING.contains(&p)) {
            let inner = js_words(token);
            if inner.len() > 1 {
                let name = program_name(inner[0]);
                if SHELL_INTERPRETERS.contains(&name.as_str()) {
                    return Some(name);
                }
            }
        }
        let name = program_name(token);
        if !SHELL_INTERPRETERS.contains(&name.as_str()) {
            continue;
        }
        if i == 0
            || argv[i + 1..]
                .iter()
                .any(|a| SHELL_STRING_FLAGS.contains(&a.as_str()) || short_cluster_with_c(a))
        {
            return Some(name);
        }
        // A bare shell name that is no path and no flag's value is invoked.
        if !token.contains(['\\', '/']) && !prev.is_some_and(is_flag) {
            return Some(name);
        }
    }
    None
}

// ── split paths and directory switches ───────────────────────────────────

/// `requoteSplitPath`: rejoin an unquoted path that a space split into
/// several argv tokens, when the joined run names something that exists and
/// its first token alone does not. Quoted commands are left as written.
#[must_use]
pub fn requote_split_path(command: &str, cwd: &str) -> String {
    if command.contains(['\'', '"']) {
        return command.to_owned();
    }
    let Some(argv) = tokenize_safe(command).filter(|a| a.len() >= 3) else {
        return command.to_owned();
    };
    let real = |p: &str| std::path::Path::new(&resolve(&[cwd, p])).exists();
    for start in 1..argv.len() - 1 {
        if !argv[start].contains('/') || real(&argv[start]) {
            continue;
        }
        for end in (start + 2..=argv.len()).rev() {
            let joined = argv[start..end].join(" ");
            if joined.contains('\'') || !real(&joined) {
                continue;
            }
            let mut out: Vec<String> = argv[..start].to_vec();
            out.push(format!("'{joined}'"));
            out.extend(argv[end..].iter().cloned());
            return out.join(" ");
        }
    }
    command.to_owned()
}

/// `commandDirectories`: explicit working-directory switches.
fn command_directories(command: &str, cwd: &str) -> Vec<String> {
    let Some(argv) = tokenize_safe(&requote_split_path(command, cwd)) else {
        return Vec::new();
    };
    let head = program_name(&argv[0]);
    let flags: &[&str] = match head.as_str() {
        "pnpm" => &["-C", "--dir"],
        "npm" => &["--prefix"],
        "yarn" => &["--cwd"],
        "git" => &["-C"],
        "make" => &["-C", "--directory"],
        _ => &[],
    };
    let mut paths = Vec::new();
    let mut base = cwd.to_owned();
    let mut i = 1;
    while i < argv.len() && argv[i] != "--" {
        let a = &argv[i];
        let Some(flag) = flags.iter().find(|f| {
            a == *f || a.starts_with(&format!("{f}=")) || (**f == "-C" && a.starts_with(*f))
        }) else {
            i += 1;
            continue;
        };
        let value = if a == flag {
            i += 1;
            argv.get(i).cloned()
        } else if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
            Some(v.to_owned())
        } else {
            Some(a[flag.len()..].to_owned())
        };
        i += 1;
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            continue;
        };
        let directory = resolve(&[&base, &value]);
        paths.push(directory.clone());
        // git and make apply successive -C relative to the previous one.
        if head == "git" || head == "make" {
            base = directory;
        }
    }
    paths
}

/// Run a command off the async runtime.
async fn exec_blocking(
    command: String,
    cwd: String,
    options: ExecOptions,
) -> Result<ShellExecResult, ToolError> {
    tokio::task::spawn_blocking(move || exec::exec(&command, &cwd, &options))
        .await
        .unwrap_or_else(|e| Err(ToolError::Failed(e.to_string())))
}

/// Before the spawn, or under the check: how a scorer environment check runs.
#[derive(Clone)]
pub struct EnvironmentCheck {
    /// Paths inside the child's tree may still be created by the work.
    pub before_spawn: bool,
    pub sandbox_mode: SandboxMode,
    pub deadline: Instant,
    pub abort: Option<Arc<AtomicBool>>,
}

/// `scorerEnvironmentError`: a directory a command switches to that the
/// command's own sandbox cannot see, probed with the same sandbox and never
/// mounted for it. Before the spawn, paths inside `cwd` are skipped.
pub fn scorer_environment_error<'a>(
    scorers: &'a [Scorer],
    cwd: &'a str,
    check: &'a EnvironmentCheck,
) -> BoxFuture<'a, Option<String>> {
    async move {
        for scorer in scorers {
            match scorer {
                Scorer::AnyOf { scorers: members } => {
                    let mut errors = Vec::new();
                    for member in members {
                        match scorer_environment_error(std::slice::from_ref(member), cwd, check)
                            .await
                        {
                            None => break,
                            Some(e) => errors.push(e),
                        }
                    }
                    if errors.len() == members.len() {
                        return Some(errors.join("; "));
                    }
                }
                Scorer::CommandExitZero { command, .. } => {
                    for directory in command_directories(command, cwd) {
                        if let Some(e) = directory_error(&directory, cwd, check).await {
                            return Some(e);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }
    .boxed()
}

async fn directory_error(directory: &str, cwd: &str, check: &EnvironmentCheck) -> Option<String> {
    let rel = relative(cwd, directory);
    if check.before_spawn && rel != ".." && !rel.starts_with("../") && !rel.starts_with('/') {
        return None;
    }
    let remaining = check.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Some(
            "Scorer environment: directory visibility checks exceeded their deadline".into(),
        );
    }
    let unwrapped = match check.sandbox_mode {
        SandboxMode::Off => true,
        SandboxMode::Auto => runner_for(SandboxMode::Auto).is_none(),
        SandboxMode::Required => false,
    };
    let result = if unwrapped {
        // Without a process sandbox the host filesystem is the command's view.
        std::fs::metadata(directory)
            .map(|m| ShellExecResult {
                exit_code: Some(i32::from(!m.is_dir())),
                ..ShellExecResult::default()
            })
            .map_err(|e| exec::node_fs_error(&e, "stat", directory))
    } else {
        let quoted = format!("'{}'", directory.replace('\'', "'\"'\"'"));
        let options = ExecOptions {
            timeout: Some(remaining.min(Duration::from_secs(5))),
            abort: check.abort.clone(),
            sandbox_mode: check.sandbox_mode,
            ..ExecOptions::default()
        };
        exec_blocking(format!("test -d {quoted}"), cwd.to_owned(), options)
            .await
            .map_err(|e| e.message().to_owned())
    };
    match result {
        Ok(r) if r.exit_code == Some(0) => None,
        Ok(r) => Some(format!(
            "Scorer environment: directory \"{directory}\" is unavailable from the child's execution directory \"{cwd}\" (sandbox visibility check failed{}). Select the repository as the session project and use a command relative to it; the child was not asked to repair this environment.",
            format_command_output(&r.stdout, &r.stderr)
        )),
        Err(message) => Some(format!(
            "Scorer environment: could not check directory \"{directory}\" from \"{cwd}\": {message}"
        )),
    }
}

const fn level_name(level: Level) -> &'static str {
    match level {
        Level::Allow => "ALLOW",
        Level::Ask => "ASK",
        Level::Deny => "DENY",
    }
}

// ── the host ─────────────────────────────────────────────────────────────

/// Who the gate checks for, and where (`ScorerContext`).
#[derive(Debug, Clone, Default)]
pub struct ScorerScope {
    /// The permission caller: the child's user, session, workspace and
    /// role; a scorer runs after the child finished, so `attended: false`.
    pub caller: Caller,
    /// The child's context: project, space and execution environment.
    pub ctx: ToolContext,
    /// `workspaceRoot`: the child's workspace (`None`: no workspace).
    pub workspace_root: Option<String>,
    /// `canRunCommands`: the child holds the shell tool.
    pub can_run_commands: bool,
    /// `hostServices`: a pipeline stage's host network + Docker socket.
    pub host_services: bool,
    /// `cwd`: a folder the caller already checked lies inside the context's.
    pub cwd: Option<String>,
    /// The tree `files_touched` measures (`scorerWorkspaceRoot`).
    pub tree_root: Option<String>,
    /// The run came in by e-mail (`isEmailRun`).
    pub email: bool,
}

/// The install settings the gate reads.
#[derive(Debug, Clone)]
pub struct ScorerSettings {
    pub shell: ShellConfig,
    /// `agent.flowGuard` is not `off`.
    pub flow_guard: bool,
}

/// [`ScorerHost`] for one spawned child, shared by all its attempts.
pub struct ToolScorerHost {
    db: PgPool,
    rules: Rules,
    settings: ScorerSettings,
    scope: ScorerScope,
    /// The run's cancellation.
    abort: Arc<AtomicBool>,
    /// The tree before the first attempt (`fsBaselines`).
    // ponytail: one tree per child; Node keys baselines by root because a CLI
    // attempt may work in its own worktree — key by root when worktrees land.
    baseline: OnceCell<Option<WorkspaceSnapshot>>,
}

impl ToolScorerHost {
    #[must_use]
    pub fn new(
        db: PgPool,
        rules: Rules,
        settings: ScorerSettings,
        scope: ScorerScope,
        abort: Arc<AtomicBool>,
    ) -> Self {
        Self {
            db,
            rules,
            settings,
            scope,
            abort,
            baseline: OnceCell::new(),
        }
    }

    fn cancelled(&self) -> bool {
        self.abort.load(Ordering::SeqCst)
    }

    /// An SSH environment: its files are remote (not read by this server).
    fn remote(&self) -> bool {
        self.scope
            .ctx
            .environment
            .as_ref()
            .is_some_and(|e| e.backend == Backend::Ssh)
    }

    /// A space child whose permission caller lost its space scope: refused,
    /// never run as a personal call (Node passes `context.space` to
    /// `routeApprovalFor`, which then applies the space branch).
    fn unported(&self) -> Option<&'static str> {
        let ctx = &self.scope.ctx;
        ((ctx.in_space || ctx.space.is_some()) && self.scope.caller.space.is_none())
            .then_some("Scorer checks in a shared space are not supported by this server yet")
    }

    /// `authorizeScorerCommand`: the shell permission, the flow guard and
    /// the approval route, as for the child's own shell call.
    async fn authorize(&self, command: &str) -> Result<crate::middleware::Routed, String> {
        let action = permission_action(command);
        let caller = &self.scope.caller;
        let scope = Scope {
            user_id: caller.user_id.clone(),
            session_id: caller.session_id.clone(),
            workspace_id: caller.workspace_id.clone(),
            email: self.scope.email,
            account_authority: caller.trigger != "remote"
                && caller.environment.as_ref().is_some_and(|e| e.account),
        };
        let mut args = Map::new();
        args.insert("command".into(), json!(command));
        let manifest = crate::shell::tool::PERMISSIONS
            .iter()
            .find(|p| p.action == action);
        let mut check = permissions::check(
            &self.db,
            &self.rules,
            &scope,
            "shell",
            action,
            &args,
            manifest,
            true,
        )
        .await?;
        // `applyFlowGuard` over the session's live label, its group-channel
        // audience and the run's channel, with this command's own taint.
        let mode = crate::flow_guard::Mode {
            off: !self.settings.flow_guard,
            email: self.scope.email,
        };
        if check.level != Level::Deny {
            let session = crate::flow_guard::session(&self.db, &caller.session_id).await;
            if let Some(reason) =
                crate::flow_guard::decide(mode, &session, "shell", action, Some(&args), false)
            {
                check = permissions::Check {
                    level: Level::Ask,
                    source: Some("flow-guard".into()),
                    reason: Some(reason),
                };
            }
        }
        // `effectiveProfileCall`: the scorer runs in the workspace root.
        let mut scoped_args = args.clone();
        if let Some(root) = &self.scope.workspace_root {
            scoped_args.insert("cwd".into(), json!(root));
        }
        let call = crate::middleware::ApprovalCall {
            tool_id: "shell".into(),
            action: action.into(),
            tool_name: Some("run".into()),
            args: Some(args),
            scoped_args,
            ..crate::middleware::ApprovalCall::default()
        };
        route_approval(
            &self.db,
            caller,
            &call,
            check.level,
            check.reason,
            check.source,
        )
        .await
        .map_err(|e| e.message().to_owned())
    }

    /// `WorkspaceFS.forAgent({ system: true, root })`.
    fn workspace(&self) -> Option<WorkspaceFs> {
        let root = self.scope.workspace_root.as_deref()?;
        let mut extra: Vec<String> = self
            .settings
            .shell
            .workspace
            .additional_paths
            .iter()
            .map(|p| resolve(&[p]))
            .collect();
        extra.push("/tmp/assistant-".into());
        extra.push(resolve(&[
            &std::env::temp_dir().to_string_lossy(),
            "assistant-",
        ]));
        Some(WorkspaceFs::with_root(root, &extra))
    }

    async fn file_exists_failure(&self, path: &str) -> Option<ScorerFailure> {
        let fail = |reason: String, retryable| {
            Some(ScorerFailure {
                scorer: "file_exists".into(),
                reason,
                retryable,
            })
        };
        if self.remote() {
            let mut args = Map::new();
            args.insert("path".into(), json!(path));
            // The SSH round trip blocks: keep it off the async workers.
            let ctx = self.scope.ctx.clone();
            let answer = tokio::task::spawn_blocking(move || {
                crate::remote_fs::remote_filesystem_operation("file_info", &args, &ctx)
                    .map_err(|e| e.message().to_owned())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            return answer.err().and_then(|e| {
                fail(
                    format!("Remote file could not be verified: {e}"),
                    Some(false),
                )
            });
        }
        // A dev-mode child works in its project, so a relative path is its;
        // files the app kept for it are in its workspace, by absolute path.
        let project = self
            .scope
            .ctx
            .project_path
            .as_deref()
            .filter(|p| !p.is_empty() && std::path::Path::new(p).exists());
        let fs = match project {
            Some(p) => {
                let ctx = &self.scope.ctx;
                let personal = ctx.environment.is_none() && !ctx.in_space && ctx.space.is_none();
                // Refused only without a real user, who has no workspace.
                personal
                    .then(|| WorkspaceFs::for_agent(&self.settings.shell.workspace, ctx).ok())
                    .flatten()
                    .unwrap_or_else(|| WorkspaceFs::with_root(p, &[]))
            }
            None => match self.workspace() {
                Some(fs) => fs,
                None => {
                    return fail("the child has no workspace to look in".into(), Some(false));
                }
            },
        };
        let Ok(resolved) = fs.resolve(path) else {
            return fail(
                format!("path \"{}\" is outside the workspace", truncate(path, 60)),
                None,
            );
        };
        if std::path::Path::new(&resolved).exists() {
            None
        } else {
            fail(
                format!("file \"{}\" does not exist", truncate(path, 60)),
                None,
            )
        }
    }

    #[allow(clippy::too_many_lines)] // Node's checks, in Node's order
    async fn command_failure(
        &self,
        command: &str,
        timeout_ms: Option<u64>,
        deadline: Instant,
    ) -> Result<Option<ScorerFailure>, NotEvaluated> {
        let label = format!("command_exit_zero({})", truncate(command, 40));
        let refuse = |reason: String| {
            Ok(Some(ScorerFailure {
                scorer: label.clone(),
                reason,
                retryable: Some(false),
            }))
        };
        // Capability first: a gate must not give a role without the shell
        // tool a way to run commands.
        if !self.scope.can_run_commands {
            return refuse(
                "this child does not hold the shell tool, so the command was not run — attach this scorer only to a role that runs commands".into(),
            );
        }
        if let Some(what) = self.unported() {
            return refuse(format!("{what}. No command was executed."));
        }
        // Account authority (the owner's consent to unsandboxed commands)
        // lifts the content checks, not the permission decision.
        let account = self.scope.ctx.account_authority;
        if let Some(shell) = names_shell_with_command_string(command).filter(|_| !account) {
            return refuse(format!(
                "refused: \"{shell}\" runs a command string, which defeats the no-shell-features guarantee this check relies on — give the command itself instead"
            ));
        }
        if let Some(violation) = command_policy_violation(command).filter(|_| !account) {
            return refuse(format!("refused: {violation}"));
        }
        if let Some(elevated) = match_elevated_command(command).filter(|_| !account) {
            return refuse(format!(
                "refused: \"{elevated}\" needs elevated permission, which a verification gate never does"
            ));
        }
        if self.scope.caller.user_id.is_empty() {
            return refuse(
                "refused: no user scope, so the shell permission could not be checked".into(),
            );
        }
        match self.authorize(command).await {
            Ok(d) if d.route == Route::Execute => {}
            Ok(d) => {
                return refuse(format!(
                    "refused: shell.execute is {} for this user{}",
                    level_name(d.level),
                    d.reason.map(|r| format!(" ({r})")).unwrap_or_default()
                ));
            }
            Err(e) => {
                return refuse(format!("refused: could not check shell permission ({e})"));
            }
        }
        // Where the child's own tools ran: its project in dev mode, else
        // the workspace root.
        let fs = self.workspace();
        let environment = self.scope.ctx.environment.as_ref();
        let cwd = match (&self.scope.cwd, environment) {
            (Some(cwd), _) => Some(cwd.clone()),
            // `resolveEnvironmentCwd(undefined, context)`: a throw is a
            // scorer error (`runScorers`' catch).
            (None, Some(_)) => {
                match crate::environment::resolve_environment_cwd(None, &self.scope.ctx) {
                    Ok(cwd) => cwd,
                    Err(e) => {
                        return Ok(Some(ScorerFailure {
                            scorer: "command_exit_zero".into(),
                            reason: format!("scorer error: {}", e.message()),
                            retryable: None,
                        }));
                    }
                }
            }
            (None, None) => self
                .scope
                .ctx
                .project_path
                .clone()
                .or_else(|| fs.as_ref().and_then(|f| f.resolve(".").ok())),
        };
        let Some(cwd) = cwd else {
            return refuse(
                "the workspace could not be resolved, so the command was not run".into(),
            );
        };
        if !self.remote() && !std::path::Path::new(&cwd).exists() {
            return refuse(format!(
                "the workspace directory does not exist ({cwd}), so the command was not run"
            ));
        }
        // A sliver of the gate budget is a guaranteed timeout, not a check.
        let gate_left = deadline.saturating_duration_since(Instant::now());
        if gate_left < Duration::from_millis(MIN_COMMAND_TIMEOUT_MS) {
            return Ok(Some(ScorerFailure {
                scorer: label,
                reason: format!(
                    "the verification gate had {}ms of its budget left, too little to run this check",
                    gate_left.as_millis()
                ),
                retryable: None,
            }));
        }
        let timeout = Duration::from_millis(
            timeout_ms
                .unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS)
                .min(MAX_COMMAND_TIMEOUT_MS),
        )
        .min(gate_left);
        if self.cancelled() {
            return Err(NotEvaluated(
                "the run was cancelled before the check started".into(),
            ));
        }
        let ran = self
            .run_command(command, &cwd, fs.as_ref(), timeout, deadline)
            .await;
        let did_not_run = |message: String| {
            // A missing script or binary is often what the child failed to
            // produce, so it stays retryable; anything else is the parent's.
            let lower = message.to_lowercase();
            let missing = ["enoent", "not found", "no such file"]
                .iter()
                .any(|m| lower.contains(m));
            Ok(Some(ScorerFailure {
                scorer: label.clone(),
                reason: format!("did not run: {message}"),
                retryable: (!missing).then_some(false),
            }))
        };
        let res = match ran {
            Ran::Done(res) => res,
            Ran::Refused(reason) => return refuse(reason),
            Ran::Budget => {
                return Ok(Some(ScorerFailure {
                    scorer: label,
                    reason: "the verification gate has too little budget left after checking its environment".into(),
                    retryable: None,
                }));
            }
            Ran::Cancelled(when) => return Err(NotEvaluated(when.into())),
            Ran::Error(message) => {
                if self.cancelled() {
                    return Err(NotEvaluated(
                        "the run was cancelled while the check was running".into(),
                    ));
                }
                return did_not_run(message);
            }
        };
        if res.exit_code == Some(0) {
            return Ok(None);
        }
        if res.aborted || self.cancelled() {
            return Err(NotEvaluated(
                "the run was cancelled before the check finished".into(),
            ));
        }
        let how = if res.timed_out {
            format!("timed out after {}ms", timeout.as_millis())
        } else if let Some(code) = res.exit_code {
            format!("exited {code}")
        } else {
            format!(
                "was killed{}",
                res.signal.map(|s| format!(" by {s}")).unwrap_or_default()
            )
        };
        Ok(Some(ScorerFailure {
            scorer: label,
            reason: format!("{how}{}", format_command_output(&res.stdout, &res.stderr)),
            retryable: None,
        }))
    }

    /// The run itself: build caches, the re-quoted argv, the environment
    /// check, then the safe-mode spawn with the gate's deadline.
    async fn run_command(
        &self,
        command: &str,
        cwd: &str,
        fs: Option<&WorkspaceFs>,
        timeout: Duration,
        deadline: Instant,
    ) -> Ran {
        let (cache_paths, cache_env) = if fs.is_some_and(|f| !f.is_space) {
            match crate::shell::tool::personal_build_caches() {
                Ok(c) => c,
                Err(e) => return Ran::Error(e),
            }
        } else {
            (Vec::new(), Vec::new())
        };
        let repaired = requote_split_path(command, cwd);
        if repaired != command {
            tracing::info!(original = %truncate(command, 80), repaired = %truncate(&repaired, 80), "Scorer command had a path split by a space — re-quoted before running");
        }
        // An execution environment's directories are its own: no probe.
        let environment_error = if self.scope.ctx.environment.is_some() {
            None
        } else {
            let check = EnvironmentCheck {
                before_spawn: false,
                sandbox_mode: self.settings.shell.sandbox_mode,
                deadline: deadline.min(Instant::now() + Duration::from_secs(10)),
                abort: Some(Arc::clone(&self.abort)),
            };
            let scorer = Scorer::CommandExitZero {
                command: command.to_owned(),
                timeout_ms: None,
            };
            scorer_environment_error(std::slice::from_ref(&scorer), cwd, &check).await
        };
        if self.cancelled() {
            return Ran::Cancelled("the run was cancelled before the check started");
        }
        if let Some(e) = environment_error {
            return Ran::Refused(e);
        }
        let slot = {
            let (shell, ctx) = (self.settings.shell.clone(), self.scope.ctx.clone());
            let (command, cwd) = (repaired.clone(), cwd.to_owned());
            let abort = Arc::clone(&self.abort);
            tokio::task::spawn_blocking(move || {
                shell.heavy_slot(&command, &cwd, ctx.environment.as_ref(), &|| {
                    abort.load(Ordering::SeqCst) || Instant::now() >= deadline
                })
            })
            .await
        };
        let _slot = match slot {
            Ok(Ok(slot)) => slot,
            _ if self.cancelled() => {
                return Ran::Cancelled("the run was cancelled before the check started");
            }
            _ if Instant::now() >= deadline => return Ran::Budget,
            Ok(Err(e)) => return Ran::Refused(e.message().to_owned()),
            Err(e) => return Ran::Error(e.to_string()),
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(MIN_COMMAND_TIMEOUT_MS) {
            return Ran::Budget;
        }
        if let Some(environment) = self.scope.ctx.environment.clone() {
            return self
                .run_in_environment(environment, repaired, cwd, timeout.min(left))
                .await;
        }
        let mut metadata = Map::new();
        metadata.insert("hostServices".into(), json!(self.scope.host_services));
        let mut read_write = cache_paths;
        if self.scope.host_services {
            read_write.push("/var/run/docker.sock".into());
        }
        let shaped = match with_host_services(
            Some(&metadata),
            SandboxOptions {
                env: Some(cache_env.into_iter().collect()),
                extra_read_write: Some(read_write),
                ..SandboxOptions::default()
            },
        ) {
            Ok(s) => s,
            Err(e) => return Ran::Error(e.to_string()),
        };
        let options = ExecOptions {
            timeout: Some(timeout.min(left)),
            env: shaped.env.unwrap_or_default().into_iter().collect(),
            abort: Some(Arc::clone(&self.abort)),
            allow_network: shaped.allow_network == Some(true),
            allow_host_usb: shaped.allow_host_usb == Some(true),
            sandbox_mode: self.settings.shell.sandbox_mode,
            ssh_agent_enabled: self.settings.shell.ssh_agent,
            extra_read_write: shaped.extra_read_write.unwrap_or_default(),
            extra_read_only: shaped.extra_read_only.unwrap_or_default(),
            cli_runtimes: crate::shell::sandbox::approved_cli_runtimes(
                &self.settings.shell.cli_runtimes,
            ),
            ..ExecOptions::default()
        };
        match exec_blocking(repaired, cwd.to_owned(), options).await {
            Ok(r) => Ran::Done(r),
            Err(e) => Ran::Error(e.message().to_owned()),
        }
    }
}

impl ToolScorerHost {
    /// The command in the child's execution environment: the shell tool's
    /// run options there (tool home, roots, sandbox, network), its vault
    /// bindings masked out of the answer, re-authorized just before the
    /// spawn (consent may have changed while the environment was resolved).
    async fn run_in_environment(
        &self,
        environment: crate::environment::ExecutionEnvironment,
        command: String,
        cwd: &str,
        timeout: Duration,
    ) -> Ran {
        let ctx = &self.scope.ctx;
        let home = match crate::shell::tool::tool_home(ctx) {
            Ok(h) => h,
            Err(e) => return Ran::Error(e.message().to_owned()),
        };
        let mut options = match crate::shell::tool::shell_run_options(
            &self.settings.shell,
            ctx,
            None,
            home.as_ref(),
            Some(cwd),
        ) {
            Ok(o) => o,
            Err(e) => return Ran::Error(e.message().to_owned()),
        };
        options.timeout = Some(timeout);
        options.abort = Some(Arc::clone(&self.abort));
        // Only explicit account authority runs shell expressions in a gate.
        options.unsafe_shell = ctx.account_authority;
        match self.authorize(&command).await {
            Ok(d) if d.route == Route::Execute => {}
            _ => {
                return Ran::Refused(
                    "Permission or data-transfer consent changed before verification; command not run".into(),
                );
            }
        }
        let (cwd, account) = (cwd.to_owned(), ctx.account_authority);
        let ran = tokio::task::spawn_blocking(move || {
            crate::environment::exec_in_environment(
                &environment,
                "shell",
                &command,
                &cwd,
                options,
                account,
            )
        })
        .await
        .unwrap_or_else(|e| Err(ToolError::Failed(e.to_string())));
        match ran {
            Ok(r) => Ran::Done(r),
            Err(e) => Ran::Error(e.message().to_owned()),
        }
    }
}

/// How [`ToolScorerHost::run_command`] ended.
enum Ran {
    Done(ShellExecResult),
    Refused(String),
    Budget,
    Cancelled(&'static str),
    Error(String),
}

impl ScorerHost for ToolScorerHost {
    fn file_exists<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<ScorerFailure>> {
        self.file_exists_failure(path).boxed()
    }

    fn command<'a>(
        &'a self,
        command: &'a str,
        timeout_ms: Option<u64>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Option<ScorerFailure>, NotEvaluated>> {
        self.command_failure(command, timeout_ms, deadline).boxed()
    }

    fn baseline(&self) -> BoxFuture<'_, ()> {
        async move {
            if let Some(root) = self.tree_root() {
                self.baseline.get_or_init(|| self.snapshot(root)).await;
            }
        }
        .boxed()
    }

    fn files_touched(&self) -> BoxFuture<'_, Option<u64>> {
        async move {
            let root = self.tree_root()?;
            let before = self.baseline.get()?.as_ref();
            let after = self.snapshot(root).await;
            // `countPackages`: a built package may be the deliverable.
            count_changed_files(before, after.as_ref(), true)
        }
        .boxed()
    }
}

impl ToolScorerHost {
    /// The measured tree.
    fn tree_root(&self) -> Option<&str> {
        self.scope.tree_root.as_deref()
    }

    /// `snapshotWorkspace(root, { context })`: over SSH the walk
    /// on that host (same pruning, suffixes and cap). A remote failure
    /// is no snapshot, so nothing is diffed.
    // ponytail: Node lets a remote failure throw out of the gate; here it
    // only withholds the files-touched evidence (the counters still apply).
    async fn snapshot(&self, root: &str) -> Option<WorkspaceSnapshot> {
        if !self.remote() {
            return snapshot(root.to_owned()).await;
        }
        let (root, ctx) = (root.to_owned(), self.scope.ctx.clone());
        tokio::task::spawn_blocking(move || {
            crate::remote_fs::remote_snapshot(&root, SNAPSHOT_MAX_FILES, &ctx)
        })
        .await
        .ok()?
        .map_err(|e| tracing::warn!(error = e.message(), "Remote workspace snapshot failed"))
        .ok()
    }
}

async fn snapshot(root: String) -> Option<WorkspaceSnapshot> {
    tokio::task::spawn_blocking(move || snapshot_workspace(&root, SNAPSHOT_MAX_FILES))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_shapes_follow_node_regexes() {
        assert!(short_cluster_with_c("-c"));
        assert!(short_cluster_with_c("-xc"));
        assert!(!short_cluster_with_c("-X"));
        assert!(!short_cluster_with_c("--c"));
        assert!(is_flag("-k"));
        assert!(is_flag("--filter-x"));
        assert!(!is_flag("---a"));
        assert!(!is_flag("-1"));
        assert_eq!(js_string(Some(&json!([1, null, "a"]))), "1,,a");
        assert_eq!(js_string(Some(&json!(2.5))), "2.5");
    }
}
