//! CLI-backed model rows (`provider = 'cli'`) behind [`crate::agent_host::KeyedProvider`]:
//! Node's `agentManager.spawn` picked `CLIAgentWorker` for them
//! (agent-manager.ts:382). Every model call site routes through
//! `KeyedProvider`, so a CLI row runs here instead of failing in
//! `provider_for`.
//!
//! - A call with tools (or a turn executor) runs [`CliAgentRun`]: the vendor
//!   CLI does its own loop, reaching the turn's Octipus tools through the
//!   run-scoped MCP bridge, and the agent loop gets back one final answer.
//! - A tool-less call is a one-shot completion
//!   ([`octipus_tools::cli_agent::complete`]); vendors with no tool-less mode
//!   refuse it, as in Node.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_agent::ToolExecutor;
use octipus_agent::agent_manager::{
    AgentContext, AgentEvent, AgentEventKind, AgentHandle, AgentStatus,
};
use octipus_agent::permissions::{PermissionManager, WaitWatch};
use octipus_agent::root_turn::agent_event_to_gateway;
use octipus_agent::swarm::{ChildResult, DetachedChildren, PgSwarmStore, SwarmStore as _};
use octipus_models::content::Content;
use octipus_models::registry::{KeyVault, ModelConfigRow, resolve_model_key};
use octipus_models::{
    ClassifiedError, Completion, FailoverReason, RecoveryAction, Request, Role, Usage,
};
use octipus_tools::cli_agent::agent_run::{
    HistoryLoad, PendingDetached, PermissionRun, RunEnvironment, ToolFault, ToolOutcome,
};
use octipus_tools::cli_agent::args::{CliSettings, McpLaunch};
use octipus_tools::cli_agent::session_store::session_generation;
use octipus_tools::cli_agent::worker::{
    ContextRow, CredentialOwner, Cursor, INTERRUPT_ACK, Message as CliMessage, QuotaStatus,
    ResolvedSettings, ToolDef, WorkerHost, WorkerSetup, cli_tool_for,
};
use octipus_tools::cli_agent::{CliAgentRun, CliErrorKind, PermissionFn, RunHost, RunSetup};
use octipus_tools::middleware::{ApprovalCall, Caller, Route, route_approval};
use octipus_tools::permissions::{self, Rules, Scope};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::AppState;

/// A configured wrapper may leave subprocesses behind. The guard also
/// covers a probe cancelled by its caller before the explicit reap.
struct VersionProbeGroup(Option<rustix::process::Pid>);

impl Drop for VersionProbeGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

async fn antigravity_version_probe(binary: &Path, deadline: Duration) -> Option<String> {
    const OUTPUT_LIMIT: usize = 256;
    let mut probe = tokio::process::Command::new(binary);
    probe
        .arg("--version")
        .env_clear()
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(path) = std::env::var_os("PATH") {
        probe.env("PATH", path);
    }
    let mut child = probe.spawn().ok()?;
    let group = VersionProbeGroup(
        child
            .id()
            .and_then(|id| rustix::process::Pid::from_raw(id.cast_signed())),
    );
    let version = tokio::time::timeout(deadline, async {
        let mut output = Vec::with_capacity(OUTPUT_LIMIT + 1);
        child
            .stdout
            .take()?
            .take((OUTPUT_LIMIT + 1) as u64)
            .read_to_end(&mut output)
            .await
            .ok()?;
        if output.len() > OUTPUT_LIMIT || !child.wait().await.ok()?.success() {
            return None;
        }
        String::from_utf8(output).ok()
    })
    .await
    .ok()
    .flatten();
    drop(group);
    let _ = child.wait().await;
    version
}

/// The permission tool id of a tool of the CLI itself (`cli-native:Bash`).
const NATIVE: &str = "cli-native:";

type Env = Vec<(String, String)>;

/// The turn a CLI row serves: its executor, and whether it is the session's
/// root (resumes the session's vendor conversation and stores its record).
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)] // independent facts of the turn
pub(crate) struct CliTurn {
    pub(crate) executor: Option<ToolExecutor>,
    pub(crate) root: bool,
    /// A swarm child's `metadata.resumeKey`: its vendor session continues.
    pub(crate) resume_key: Option<String>,
    /// A swarm child's worktree (`metadata.worktreePath`): the CLI's cwd. A
    /// pipeline lane's is in its stage scope ([`crate::turn_tools::stage_metadata`]).
    pub(crate) worktree: Option<PathBuf>,
    /// The agent the turn runs as, when it has a row (a worker's id keys its
    /// pipeline scope); a root run finds its own.
    pub(crate) agent_id: Option<String>,
    pub(crate) topic: String,
    pub(crate) role: String,
    /// `Caller::attended`: `Some(false)` for an unattended turn (e-mail,
    /// monitor, hook, one-shot call);
    /// `None` is Node's fallback (only the root can be asked).
    pub(crate) attended: Option<bool>,
    /// The turn came in by e-mail (flow guard's `isEmailRun`: the channel, not
    /// unattendedness; a monitor wake is unattended but not e-mail).
    pub(crate) email: bool,
    /// A monitor's turn: never asks, whatever its environment allows.
    pub(crate) monitor: bool,
    /// The conversation waits for a usage limit to reset (`limit_wait`).
    pub(crate) waits_for_reset: bool,
}

impl CliTurn {
    /// The worktree the run works in: a swarm child's, else its lane's.
    fn tree(&self) -> Option<PathBuf> {
        self.worktree.clone().or_else(|| {
            crate::turn_tools::stage_metadata(self.agent_id.as_deref()?)
                .get("worktreePath")
                .and_then(Value::as_str)
                .map(PathBuf::from)
        })
    }
}

/// The install's vault, as [`resolve_model_key`] reads a personal row's token.
struct Vault<'a>(&'a AppState);

impl KeyVault for Vault<'_> {
    async fn get_by_name(&self, owner: &str, name: &str) -> Result<Option<String>, String> {
        let native = self.0.native.as_ref().ok_or("vault unavailable")?;
        let keys = native.vault_keys().await.map_err(|e| e.to_string())?;
        crate::routes::vault::get_by_name(&native.db, &keys, owner, name)
            .await
            .map_err(|e| format!("{e:?}"))
    }
}

/// A host variable shorter than this is no credential worth masking
/// (`MIN_INHERITED_SECRET_LENGTH`); a vault binding is masked whatever its length.
const MIN_INHERITED_SECRET_LENGTH: usize = 8;

/// `nativeCliEnvironment` for a host-identity environment: the owner's own
/// home, configuration and SSH agent under the vendor's login variables.
fn native_cli_environment(path_dirs: &[String], host: &Env, vendor: Env) -> Env {
    use octipus_tools::environment::runtime_path;
    let host_get = |k: &str| host.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let home = std::env::home_dir().unwrap_or_default();
    let home_s = home.to_string_lossy().into_owned();
    let vendor_path = vendor
        .iter()
        .find(|(n, _)| n == "PATH")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let mut env: Env = host.clone();
    let mut put = |k: &str, v: String| {
        env.retain(|(n, _)| n != k);
        env.push((k.to_owned(), v));
    };
    for (k, v) in vendor {
        put(&k, v);
    }
    put("HOME", home_s.clone());
    put("USERPROFILE", home_s.clone());
    put(
        "XDG_CONFIG_HOME",
        host_get("XDG_CONFIG_HOME").unwrap_or_else(|| format!("{home_s}/.config")),
    );
    put(
        "GH_CONFIG_DIR",
        host_get("GH_CONFIG_DIR").unwrap_or_else(|| format!("{home_s}/.config/gh")),
    );
    put(
        "GIT_CONFIG_GLOBAL",
        host_get("GIT_CONFIG_GLOBAL").unwrap_or_else(|| format!("{home_s}/.gitconfig")),
    );
    let path = path_dirs
        .iter()
        .cloned()
        .chain([vendor_path, host_get("PATH").unwrap_or_default()])
        .collect::<Vec<_>>()
        .join(":");
    put("PATH", runtime_path(&path));
    // `shellSshAgent(false)`: the forwarded agent, else the host's own socket.
    if let Some(sock) = host_get("SSH_AUTH_SOCK") {
        put("SSH_AUTH_SOCK", sock);
    }
    env
}

/// `cliCredentialOwnerFor`: `None` for an install row; a personal row's owner
/// and their stored token or managed Codex login. A personal row runs only
/// for its owner, using that owner's isolated CLI home.
///
/// # Errors
/// Another user’s row, or a key-based personal row with no token.
pub(crate) async fn credential_owner(
    state: &AppState,
    row: &ModelConfigRow,
    requester: Option<&str>,
) -> Result<Option<CredentialOwner>, String> {
    let Some(owner) = row.owner_user_id.clone() else {
        return Ok(None);
    };
    if row.provider == "cli"
        && row.api_key_ref.is_none()
        && row.metadata.get("codexChatGpt").and_then(Value::as_bool) == Some(true)
        && cli_tool_for(&row.model_id).is_some_and(|tool| tool.adapter == "Codex CLI")
    {
        if requester != Some(owner.as_str()) {
            return Err("The personal Codex account belongs to another user".into());
        }
        return Ok(Some(CredentialOwner {
            user_id: owner,
            token: None,
        }));
    }
    let token = resolve_model_key(&Vault(state), row, requester, None)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            octipus_models::registry::ModelKeyError::Missing(row.name.clone()).to_string()
        })?;
    Ok(Some(CredentialOwner {
        user_id: owner,
        token: Some(token),
    }))
}

/// The row's `cliAgent` settings.
fn row_settings(row: &ModelConfigRow) -> CliSettings {
    row.metadata
        .get("cliAgent")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// `applySessionCliSettings`: the session's override for this row, topic and
/// role laid over the row's settings. Never touches permissions or credentials.
fn apply_session_cli_settings(
    mut base: CliSettings,
    entries: &Value,
    scope: (&str, &str, &str, &str),
) -> Result<CliSettings, String> {
    let (model_name, topic, role, adapter) = scope;
    let find = |r: Option<&str>| {
        entries.as_array().into_iter().flatten().find(|e| {
            e["modelName"] == model_name
                && e["topic"] == topic
                && e.get("role")
                    .and_then(Value::as_str)
                    .filter(|r| !r.is_empty())
                    == r
        })
    };
    let (default, agent) = (find(None), find(Some(role)));
    let field = |k: &str| {
        agent
            .and_then(|e| e.get(k))
            .or_else(|| default.and_then(|e| e.get(k)))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    if default.is_none() && agent.is_none() {
        return Ok(base);
    }
    if let Some(m) = field("model") {
        if !crate::routes::sessions::valid_cli_model(&m) {
            return Err("Invalid session CLI model identifier".into());
        }
        base.model = Some(m);
        base.session_model_override = true;
    }
    if let Some(e) = field("effort") {
        if !crate::routes::sessions::cli_efforts(adapter).contains(&e.as_str()) {
            return Err(format!("Reasoning effort is not supported by {adapter}"));
        }
        // Replace an old typed effort flag rather than send conflicting controls.
        let flag = if adapter == "Muse Code" {
            "--reasoning-effort"
        } else {
            "--effort"
        };
        let mut kept = Vec::new();
        let mut args = base.extra_args.take().unwrap_or_default().into_iter();
        while let Some(a) = args.next() {
            if a == flag {
                args.next();
            } else if !a.starts_with(&format!("{flag}=")) {
                kept.push(a);
            }
        }
        base.extra_args = Some(kept);
        base.effort = Some(e);
    }
    Ok(base)
}

fn fatal(m: impl Into<String>) -> ClassifiedError {
    ClassifiedError::new(FailoverReason::AbortFatal, RecoveryAction::Abort, m.into())
}

/// `cliQuestionsSchema`: at least one question, each with text.
fn questions_ok(input: &Value) -> bool {
    input["questions"].as_array().is_some_and(|q| {
        !q.is_empty()
            && q.iter()
                .all(|q| q["question"].as_str().is_some_and(|t| !t.is_empty()))
    })
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// The session a call belongs to: owner, workspace and context.
#[derive(Default, Clone)]
struct SessionRow {
    user_id: Option<String>,
    workspace_id: Option<String>,
    context: Value,
}

async fn session_row(db: &PgPool, id: &str) -> Result<Option<SessionRow>, String> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, context::text FROM sessions WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    Ok(row.map(|(user_id, workspace_id, context)| SessionRow {
        user_id,
        workspace_id,
        context: context
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_else(|| json!({})),
    }))
}

/// `[role] content` lines of the non-system messages, and the system text.
fn split(req: &Request) -> (String, Vec<CliMessage>) {
    let mut system = Vec::new();
    let mut rest = Vec::new();
    for m in &req.messages {
        match m.role {
            Role::System => system.push(m.content.clone()),
            Role::Tool => rest.push(CliMessage {
                id: None,
                role: "user".into(),
                content: format!("[tool result] {}", m.content),
                images: Vec::new(),
            }),
            ref r => rest.push(CliMessage {
                id: None,
                role: r.as_str().into(),
                content: m.content.clone(),
                images: Vec::new(),
            }),
        }
    }
    (system.join("\n\n"), rest)
}

fn answer(content: String, usage: Usage, model: &str, started: Instant) -> Completion {
    Completion {
        content,
        tool_calls: vec![],
        finish_reason: "stop".into(),
        usage,
        model: model.into(),
        request_id: None,
        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        reasoning_content: None,
        provider_raw: None,
    }
}

fn accumulate_cli_usage(total: &mut Usage, usage: &Value) {
    let tokens = |camel: &str, snake: &str| {
        usage
            .get(camel)
            .or_else(|| usage.get(snake))
            .and_then(Value::as_u64)
    };
    total.input_tokens += tokens("inputTokens", "input_tokens").unwrap_or(0);
    total.output_tokens += tokens("outputTokens", "output_tokens").unwrap_or(0);
    total.total_tokens = total.input_tokens + total.output_tokens;
    if let Some(read) = tokens("cacheReadTokens", "cache_read_tokens") {
        *total.cache_read_tokens.get_or_insert(0) += read;
    }
    total.cache_creation_tokens +=
        tokens("cacheCreationTokens", "cache_creation_tokens").unwrap_or(0);
    total.available |= usage
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
}

/// One completion of a CLI row.
///
/// # Errors
/// The CLI is missing or failed, or the row cannot serve this call.
pub(crate) async fn complete(
    state: &Arc<AppState>,
    row: &ModelConfigRow,
    session: Option<&str>,
    turn: Option<&CliTurn>,
    media: Option<&crate::chat_media::Scope>,
    req: &Request,
) -> Result<Completion, ClassifiedError> {
    let tool = cli_tool_for(&row.model_id)
        .ok_or_else(|| fatal(format!("No CLI tool found for model \"{}\"", row.model_id)))?;
    let requester = match session {
        Some(id) => session_row(state.db().map_err(|e| fatal(e.to_string()))?, id)
            .await
            .map_err(fatal)?
            .and_then(|s| s.user_id),
        None => None,
    };
    let owner = credential_owner(state, row, requester.as_deref())
        .await
        .map_err(fatal)?;
    let ctx = crate::routes::settings::ctx(state)
        .await
        .map_err(|e| fatal(e.to_string()))?;
    let binary = crate::routes::onboarding::summary::cli_binary(&ctx, tool.name)
        .await
        .ok_or_else(|| {
            fatal(format!(
                "CLI tool \"{}\" is not installed on this system",
                tool.name
            ))
        })?;
    let started = Instant::now();
    let tool_less = req.tools.is_empty() && turn.is_none_or(|t| t.executor.is_none());
    // A tool-less call never becomes an agent run: a vendor with no tool-less
    // mode errors like Node (`no mode without its own tools`).
    if tool_less {
        use octipus_tools::cli_agent::complete as one_shot;
        let (system, rest) = split(req);
        let prompt = rest
            .iter()
            .map(|m| format!("[{}] {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n\n");
        let process: Env = std::env::vars().collect();
        let tmp = std::env::temp_dir();
        let root = crate::agent_host::install_root(
            &crate::agent_host::AgentSettings::read(state).await.root,
        );
        let provider_env = provider_env(state, tool, &row_settings(row))
            .await
            .map_err(fatal)?;
        let a = one_shot::complete(one_shot::OneShot {
            tool,
            binary: &binary,
            prompt: one_shot::build_prompt(
                Some(&system).filter(|s| !s.is_empty()).map(String::as_str),
                &prompt,
            ),
            allow_cli_tools: false,
            inherit_api_keys: row.metadata.pointer("/cliAgent/inheritApiKeys")
                == Some(&Value::Bool(true)),
            owner: owner.as_ref(),
            provider_env,
            process_env: &process,
            tmp_dir: &tmp,
            workspace_root: &root,
            timeout: one_shot::COMPLETION_TIMEOUT,
        })
        .await
        .map_err(fatal)?;
        let usage = Usage {
            input_tokens: a.input_tokens,
            output_tokens: a.output_tokens,
            total_tokens: a.input_tokens + a.output_tokens,
            available: a.usage_available,
            ..Usage::default()
        };
        return Ok(answer(a.content, usage, a.model, started));
    }
    agent_run(
        state, row, session, turn, media, req, binary, started, owner,
    )
    .await
}

/// `toolConfig.buildEnv(settings)` for the z.ai GLM / Kimi variants; empty
/// for every other CLI.
///
/// # Errors
/// No key or no account model for the variant.
pub(crate) async fn provider_env(
    state: &AppState,
    tool: &octipus_tools::cli_agent::worker::CliTool,
    settings: &CliSettings,
) -> Result<Env, String> {
    if tool.adapter == "Claude Code" && tool.name != "Claude Code" {
        return crate::routes::models::cli::provider_env(state, tool, settings).await;
    }
    if tool.adapter == "Antigravity" && settings.gemini_api_key() {
        return crate::routes::models::cli::gemini_env(state).await;
    }
    Ok(Vec::new())
}

/// Steers a CLI watcher took and has not handed on: back to the queue,
/// under their tickets, when it is dropped.
struct Unsent<'a> {
    queue: &'a octipus_agent::Steering,
    left: std::collections::VecDeque<(u64, octipus_models::Message)>,
}

impl Drop for Unsent<'_> {
    fn drop(&mut self) {
        for (ticket, m) in self.left.drain(..) {
            self.queue.steer_again(ticket, m);
        }
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)] // the run's setup, in Node's order
async fn agent_run(
    state: &Arc<AppState>,
    row: &ModelConfigRow,
    session: Option<&str>,
    turn: Option<&CliTurn>,
    media: Option<&crate::chat_media::Scope>,
    req: &Request,
    binary: PathBuf,
    started: Instant,
    owner: Option<CredentialOwner>,
) -> Result<Completion, ClassifiedError> {
    let db = state.db().map_err(|e| fatal(e.to_string()))?.clone();
    let session_id = session.unwrap_or_default().to_owned();
    let sess = session_row(&db, &session_id).await.map_err(fatal)?;
    let user = sess
        .as_ref()
        .and_then(|s| s.user_id.clone())
        .unwrap_or_else(|| "system".into());
    let workspace = sess.as_ref().and_then(|s| s.workspace_id.clone());
    let s = crate::agent_host::AgentSettings::read(state).await;
    let snap = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    };
    let service = snap.as_ref().map(|s| s.service.clone()).unwrap_or_default();
    let rules = Rules::from_setting(snap.as_ref().map(|s| &s.permission_rules));
    let flag = |k: &str| service.get(k).and_then(Value::as_bool);
    // The agent's own worktree wins, so its project need not be there.
    let worktree = turn.and_then(CliTurn::tree);
    let project = match &worktree {
        Some(_) => None,
        None => crate::project_folder::of_session(state, &user, workspace.as_deref(), &session_id)
            .await
            .map_err(fatal)?,
    };
    let borrowed_project = project.is_some();
    let cwd = if let Some(folder) = project {
        PathBuf::from(folder)
    } else {
        let files =
            crate::agent_host::workspace_root(&db, &s.root, &user, workspace.as_deref()).await;
        std::fs::create_dir_all(&files)
            .map_err(|e| fatal(format!("Cannot create the CLI workspace: {e}")))?;
        files
    };
    let exe = std::env::current_exe().ok();
    let mcp = exe
        .as_ref()
        .map(|e| e.with_file_name("octipus-mcp"))
        .filter(|p| p.is_file())
        .map_or_else(
            || "octipus-mcp".to_owned(),
            |p| p.to_string_lossy().into_owned(),
        );
    let root = turn.is_some_and(|t| t.root) && !session_id.is_empty();
    let topic = turn.map_or("general", |t| t.topic.as_str()).to_owned();
    let role = turn.map_or("general", |t| t.role.as_str()).to_owned();
    // `executionEnvironmentFor(context)`: a removed or disabled one refuses the run.
    let profile =
        crate::routes::sessions::turn_environment(state, &user, workspace.as_deref(), &session_id)
            .await
            .map_err(fatal)?
            .map(|(profile, _)| profile);
    let agent_id = turn
        .and_then(|t| t.agent_id.clone())
        .or_else(|| {
            root_agent(state, &session_id, &user)
                .filter(|_| root)
                .map(|a| a.id())
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    refuse_cli_spawn(
        state,
        row,
        &session_id,
        &agent_id,
        profile.as_ref(),
        sess.as_ref(),
    )?;
    let (images, unsupplied) = crate::chat_media::cli_images(state, media, req)
        .await
        .map_err(fatal)?;
    let home = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
    let worker_setup = WorkerSetup {
        agent_id: agent_id.clone(),
        session_id: session_id.clone(),
        model: row.model_id.clone(),
        role: role.clone(),
        root,
        resume_key: turn.and_then(|t| t.resume_key.clone()),
        room: false,
        space: None,
        interrupt_ack: INTERRUPT_ACK,
        max_iterations: u32::try_from(s.max_iterations).unwrap_or(u32::MAX),
        max_token_budget: s.token_budget,
        timeout_ms: service
            .get("agent.defaultTimeout")
            .and_then(Value::as_u64)
            .unwrap_or(3_600_000),
        context_window_size: u64::try_from(row.context_window.max(0)).unwrap_or(0),
        workspace_cwd: cwd.clone(),
        borrowed_project,
        worktree_cwd: worktree,
        images,
        connection: None,
        prompt_dumps: false,
        shell_guard: flag("agent.cliShellGuard") != Some(false) && exe.is_some(),
        mcp: McpLaunch {
            command: mcp.clone(),
            args: Vec::new(),
        },
        shell_guard_hook: exe
            .as_deref()
            .map(octipus_tools::cli_agent::shell_guard::hook_command),
        bridge_tool_names: Vec::new(),
        tmp_dir: std::env::temp_dir(),
        home,
        workspace_root: crate::agent_host::install_root(&s.root),
        process_env: std::env::vars()
            .filter(|(k, _)| k != octipus_tools::heavy::HEAVY_ENV)
            .chain([(
                octipus_tools::heavy::HEAVY_ENV.to_owned(),
                crate::routes::tools::heavy_limits(&service).to_env(),
            )])
            .collect(),
    };
    let run_setup = RunSetup {
        user_id: user.clone(),
        workspace_id: workspace.clone(),
        topic: topic.clone(),
        attended: turn.and_then(|t| t.attended).unwrap_or(root),
        host_services: false,
        inline_ui_offered: false,
        pipeline: false,
        bridge_helper: vec![mcp, "agent-bridge-client".into()],
        approval_timeout: Duration::from_mins(5),
        created_at: Instant::now(),
    };
    let (system, history) = split(req);
    let permissions = state
        .permission_manager()
        .unwrap_or_else(|| PermissionManager::new(db.clone()));
    let host = Arc::new_cyclic(|me| Host {
        me: me.clone(),
        state: Arc::downgrade(state),
        db,
        rules,
        row: row.clone(),
        owner,
        binary,
        session_id,
        user,
        workspace,
        agent_id: agent_id.clone(),
        topic,
        role,
        profile,
        root,
        attended: turn.and_then(|t| t.attended),
        email: turn.is_some_and(|t| t.email),
        monitor: turn.is_some_and(|t| t.monitor),
        history: Mutex::new(history),
        executor: turn.and_then(|t| t.executor.clone()),
        run: OnceLock::new(),
        permissions: permissions.clone(),
        waits: OnceLock::new(),
        usage: Mutex::new(Usage::default()),
    });
    let tools = req
        .tools
        .iter()
        .map(|t| ToolDef {
            name: t.name.clone(),
            description: t.description.clone(),
            parameters: t.parameters.clone(),
            tool_id: None,
        })
        .collect();
    let run = CliAgentRun::new(worker_setup, run_setup, host.clone(), tools);
    let _ = host.run.set(Arc::downgrade(&run));
    let waiting = Arc::downgrade(&run);
    let _ = host
        .waits
        .set(permissions.watch_waits(&agent_id, move |wait| {
            if let Some(run) = waiting.upgrade() {
                let bridged = !wait.tool_id.starts_with(NATIVE);
                run.approval_wait_changed(wait.waiting, &wait.request_id, bridged);
            }
        }));
    if !system.is_empty() {
        run.worker().update_turn(|t| {
            t.system_messages.push(system.clone());
            t.messages.push(CliMessage {
                id: None,
                role: "system".into(),
                content: system,
                images: Vec::new(),
            });
        });
    }
    // The last user message is this call's input; the rest is history.
    let last = host
        .history
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .pop_if(|m| m.role == "user")
        .map(|m| {
            std::iter::once(m.content)
                .chain(unsupplied)
                .collect::<Vec<_>>()
                .join("\n")
        });
    // Guidance sent while the vendor CLI runs reaches it as live input
    // (`CliAgentRun.steer`): the agent's loop, a root's or a child's, only
    // drains its queue between calls.
    if let Some(h) = state.agents.get() {
        h.swarm.cli_started(&agent_id, &run);
    }
    let mut live = LiveRun {
        state,
        agent_id: &agent_id,
        watcher: None,
    };
    let scope = media.cloned();
    let files_state = Arc::downgrade(state);
    live.watcher = crate::swarm_host::steering_of(state, &agent_id).map(|queue| {
        let run = Arc::downgrade(&run);
        let host = Arc::downgrade(&host);
        tokio::spawn(async move {
            loop {
                queue.arrived().await;
                let (Some(run), Some(host)) = (run.upgrade(), host.upgrade()) else {
                    break;
                };
                // A buffered CLI (or a finished run) reads guidance later: leave
                // it queued for the loop between calls. So is what this CLI may
                // not see since the conversation's level rose: the loop's
                // next call says why.
                if !run.accepts_mid_turn_steering() || host.withheld().await.is_some() {
                    drop((run, host));
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
                // Each under its ticket: a steer the CLI is never shown can
                // be given back at the end (`give_back_steer`, S8). What is
                // not handed on goes back to the queue, also when the run
                // ends while a steer's images are read (the task is aborted).
                let mut unsent = Unsent {
                    queue: &queue,
                    left: queue.drain_tickets().into(),
                };
                while let Some((ticket, m)) = unsent.left.front().cloned() {
                    // A steer's images (S4 step 5), read as it goes in.
                    let (images, unsupplied) = match (&scope, files_state.upgrade()) {
                        (Some(scope), Some(state)) if !m.media.is_empty() => {
                            crate::chat_media::cli_steer_images(&state, scope, &m.media)
                                .await
                                .unwrap_or_else(|err| {
                                    (
                                        Vec::new(),
                                        vec![format!(
                                            "[The attached images could not be supplied: {err}]"
                                        )],
                                    )
                                })
                        }
                        _ => (Vec::new(), Vec::new()),
                    };
                    let content = std::iter::once(m.content.clone())
                        .chain(unsupplied)
                        .collect::<Vec<_>>()
                        .join("\n");
                    // Its files can have raised the level.
                    if !m.media.is_empty() && host.withheld().await.is_some() {
                        break;
                    }
                    let sent = run.steer(CliMessage {
                        role: "user".into(),
                        content,
                        id: Some(ticket.to_string()),
                        images,
                    });
                    if !sent {
                        break;
                    }
                    unsent.left.pop_front();
                }
                drop(unsent);
            }
        })
    });
    let handle = state
        .agents
        .get()
        .and_then(|a| a.service.runner.manager.get(&agent_id));
    let busy = handle.as_ref().map(AgentHandle::cli_run);
    let text = run.run(last).await;
    drop(busy);
    if let (Some(handle), Some(effects)) = (&handle, run.side_effect_counters()) {
        match serde_json::from_value(effects) {
            Ok(effects) => handle.add_effects(&effects),
            Err(err) => tracing::warn!(%err, agent_id, "CLI side-effect counters not read"),
        }
    }
    if let Some(w) = live.watcher.take() {
        w.abort();
        // Guidance in its hands is back in the queue before the loop looks.
        let _ = w.await;
    }
    drop(live);
    let text = match text {
        Ok(text) => text,
        Err(e) => {
            let waits = turn.is_some_and(|t| t.waits_for_reset) && root;
            let wait = match &e.kind {
                CliErrorKind::Quota { resets_at, .. } if waits => Box::pin(crate::limit_wait::arm(
                    &host.db,
                    &host.session_id,
                    &host.user,
                    &row.name,
                    resets_at.as_deref(),
                ))
                .await
                .unwrap_or_else(|err| {
                    tracing::error!(%err, session_id = %host.session_id, "Could not wait for the usage limit reset");
                    None
                }),
                _ => None,
            };
            return Err(fatal(match wait {
                Some(wait) => format!("{}\n\n{wait}", e.message.trim_end()),
                None => e.message,
            }));
        }
    };
    let usage = host
        .usage
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(answer(text, usage, &row.model_id, started))
}

/// `agentManager.spawn`'s refusals of a CLI model: a vendor CLI brings its
/// own host tools, so it runs only in a host-identity environment, never in a
/// remote room, a read-only hook turn or a companion briefing.
fn refuse_cli_spawn(
    state: &AppState,
    row: &ModelConfigRow,
    session_id: &str,
    agent_id: &str,
    profile: Option<&Value>,
    session: Option<&SessionRow>,
) -> Result<(), ClassifiedError> {
    let companion = state.agents.get().is_some_and(|a| {
        a.service
            .runner
            .manager
            .get_by_session(session_id)
            .iter()
            .any(|h| h.id() == agent_id && h.context().companion_briefing)
    });
    let remote = session.is_some_and(|s| s.context.get("remoteRoom").is_some_and(|r| !r.is_null()));
    cli_refusal(
        row,
        profile,
        remote,
        companion || octipus_tools::read_only_turn::is_read_only(session_id),
    )
    .map_or(Ok(()), |m| Err(fatal(m)))
}

fn cli_refusal(
    row: &ModelConfigRow,
    profile: Option<&Value>,
    remote_room: bool,
    read_only: bool,
) -> Option<String> {
    let model = &row.model_id;
    if let Some(p) = profile
        && (matches!(p["backend"].as_str(), Some("sandbox" | "ssh")) || p["hostIdentity"] != true)
    {
        return Some("This environment requires an API or local model. CLI-backed models include native host tools and are supported only in a trusted This computer environment with host account access. Choose a compatible model or environment in Settings.".into());
    }
    if remote_room {
        return Some(format!(
            "{model} is a CLI agent, which brings its own tools: your agent in a space on another install runs on API models only"
        ));
    }
    read_only.then(|| format!("{model} is a CLI agent, which can run its own tools without asking: a read-only hook turn runs on API models only. Bind this hook's topic to an API model."))
}

/// The session's running root agent of `user`: the run is its vendor
/// conversation's owner (`ownerAgentId`) and takes its steering.
fn root_agent(
    state: &AppState,
    session: &str,
    user: &str,
) -> Option<Arc<octipus_agent::agent_manager::AgentHandle>> {
    state
        .agents
        .get()?
        .service
        .runner
        .manager
        .get_by_session(session)
        .into_iter()
        .find(|a| {
            let c = a.context();
            c.root
                && c.user_id == user
                && !c.companion_briefing
                && a.status() == AgentStatus::Running
        })
}

/// A vendor CLI run that takes its agent's guidance, until it is dropped (its
/// end, or a turn that was cancelled).
struct LiveRun<'a> {
    state: &'a AppState,
    agent_id: &'a str,
    watcher: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for LiveRun<'_> {
    fn drop(&mut self) {
        if let Some(w) = &self.watcher {
            w.abort();
        }
        if let Some(h) = self.state.agents.get() {
            h.swarm.cli_ended(self.agent_id);
        }
    }
}

/// The services one CLI run reaches.
struct Host {
    me: Weak<Host>,
    state: Weak<AppState>,
    db: PgPool,
    rules: Rules,
    row: ModelConfigRow,
    owner: Option<CredentialOwner>,
    binary: PathBuf,
    session_id: String,
    user: String,
    workspace: Option<String>,
    agent_id: String,
    topic: String,
    role: String,
    /// The session's execution environment profile, if one is selected.
    profile: Option<Value>,
    root: bool,
    attended: Option<bool>,
    email: bool,
    monitor: bool,
    history: Mutex<Vec<CliMessage>>,
    executor: Option<ToolExecutor>,
    run: OnceLock<Weak<CliAgentRun>>,
    /// Where this run's questions go ([`AppState::permission_manager`]).
    permissions: Arc<PermissionManager>,
    /// Pauses the run's clock while one of them waits, also one a bridged
    /// Octipus tool asked.
    waits: OnceLock<WaitWatch>,
    usage: Mutex<Usage>,
}

fn ok<T: Send + 'static>(v: T) -> BoxFuture<'static, T> {
    Box::pin(async move { v })
}

impl Host {
    /// The children that this agent's `spawn_child` calls started.
    fn children(&self) -> Option<Arc<DetachedChildren>> {
        self.state
            .upgrade()?
            .agents
            .get()?
            .swarm
            .children_of(&self.agent_id)
    }

    /// `agent.flowGuard`, read live, and whether the run came in by e-mail.
    async fn flow_mode(&self) -> octipus_tools::flow_guard::Mode {
        let state = self.state.upgrade();
        let off = match state.as_ref().and_then(|s| s.native.as_ref()) {
            Some(native) => native.settings().current().await.is_some_and(|s| {
                s.service.get("agent.flowGuard").and_then(Value::as_str) == Some("off")
            }),
            None => false,
        };
        octipus_tools::flow_guard::Mode {
            off,
            email: self.email,
        }
    }

    /// Is the number of builds at once limited (`agent.heavyCommandLimit`)?
    async fn heavy_limited(&self) -> bool {
        let state = self.state.upgrade();
        match state.as_ref().and_then(|s| s.native.as_ref()) {
            Some(native) => native
                .settings()
                .current()
                .await
                .is_some_and(|s| crate::routes::tools::heavy_limits(&s.service).max > 0),
            None => false,
        }
    }

    async fn caller(&self) -> Caller {
        Caller {
            agent_id: self.agent_id.clone(),
            user_id: self.user.clone(),
            session_id: self.session_id.clone(),
            workspace_id: self.workspace.clone(),
            role: self.role.clone(),
            root: self.root,
            attended: self.attended,
            trigger: if self.monitor { "monitor" } else { "user" }.into(),
            flow: Some(self.flow_mode().await),
            permissions: Some(Arc::clone(&self.permissions)),
            ..Caller::default()
        }
    }

    /// The run is going and not aborted (`context.status === 'running'`, no abort signal).
    fn run_live(&self) -> bool {
        self.run
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|r| r.status() == "running" && !r.worker().snapshot().aborted)
    }

    /// `answerCliPermissionRequest`: Claude's stdio permission tool. Bridged
    /// Octipus tools pass (the executor checks them); a native vendor tool
    /// goes through the `cli-native:<tool>` permission and approval route.
    #[allow(clippy::too_many_lines)] // Node's answerCliPermissionRequest, in order
    async fn permit(self: Arc<Self>, raw: Value) -> Result<Value, String> {
        let request_id = raw["request_id"].clone();
        let name = raw["request"]["tool_name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let input = raw["request"]["input"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let reply = |allow: bool, message: &str, input: &Map<String, Value>| {
            let response = if allow {
                json!({ "behavior": "allow", "updatedInput": input, "toolUseID": raw["request"]["tool_use_id"] })
            } else {
                json!({ "behavior": "deny", "message": message })
            };
            json!({ "type": "control_response", "response": { "subtype": "success", "request_id": request_id, "response": response } })
        };
        if let Some(bridged) = name.strip_prefix("mcp__octipus__") {
            // Transport only: the executor decides the call itself. The run must
            // be live, the target one of its bridge tools, and no stored
            // `cli-native:` DENY may stand.
            let run = self.run.get().and_then(Weak::upgrade);
            let target = if bridged == "call_discovered_tool" {
                let strict = input.keys().all(|k| k == "name" || k == "arguments")
                    && input.get("arguments").is_none_or(Value::is_object);
                input
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| strict && !n.is_empty())
            } else {
                Some(bridged)
            };
            let mut allowed = self.executor.is_some()
                && run.as_ref().is_some_and(|r| {
                    r.status() == "running"
                        && !r.worker().snapshot().aborted
                        && target.is_some_and(|t| r.worker().tools().iter().any(|d| d.name == t))
                });
            if allowed {
                let scope = Scope {
                    user_id: self.user.clone(),
                    session_id: self.session_id.clone(),
                    workspace_id: self.workspace.clone(),
                    email: false,
                    account_authority: false,
                };
                let legacy = permissions::check(
                    &self.db,
                    &self.rules,
                    &scope,
                    &format!("{NATIVE}{name}"),
                    &name,
                    &input,
                    None,
                    true,
                )
                .await?;
                allowed = legacy.level != permissions::Level::Deny;
            }
            return Ok(reply(
                allowed,
                "Octipus tool is not available to this active agent. Do not bypass this decision.",
                &input,
            ));
        }
        let codex_approval = raw["codexNativeApproval"] == true;
        if codex_approval {
            // An escalation bypasses the vendor sandbox under the server's
            // OS account. Only an attended install administrator may decide.
            let administrator: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1::uuid AND is_admin AND is_active)",
            )
            .bind(&self.user)
            .fetch_one(&self.db)
            .await
            .map_err(|error| error.to_string())?;
            if !administrator || !self.root || self.attended == Some(false) || self.monitor {
                return Ok(reply(
                    false,
                    "Native Codex approval needs an attended install administrator.",
                    &input,
                ));
            }
        }
        // A malformed question denies this one call; it must not end the run.
        let question = name == "AskUserQuestion";
        if question && !questions_ok(&raw["request"]["input"]) {
            return Ok(reply(
                false,
                "Octipus could not show this question: its input is malformed. Ask again with a non-empty question and labelled options.",
                &input,
            ));
        }
        let denied = "Octipus permission was denied or not granted. Do not bypass this decision.";
        let tool_id = format!("{NATIVE}{name}");
        // A read-only turn refuses before anyone is asked.
        if let Some(r) = octipus_tools::read_only_turn::refusal(
            &self.session_id,
            &self.user,
            &tool_id,
            &name,
            Some(&input),
        ) {
            return Ok(reply(false, &format!("Octipus {r}"), &input));
        }
        let scope = Scope {
            user_id: self.user.clone(),
            session_id: self.session_id.clone(),
            workspace_id: self.workspace.clone(),
            email: false,
            account_authority: false,
        };
        let check = permissions::check(
            &self.db,
            &self.rules,
            &scope,
            &tool_id,
            &name,
            &input,
            None,
            false,
        )
        .await?;
        let caller = self.caller().await;
        // Native tools never pass the executor, so the flow guard runs here: an
        // egress call after secret or mixed private reads needs a human even on
        // a stored ALLOW. `session` also settles the shared audience.
        let mut check = check;
        if let Some(mode) = caller.flow {
            let session = octipus_tools::flow_guard::session(&self.db, &self.session_id).await;
            if let Some(reason) = octipus_tools::flow_guard::decide(
                mode,
                &session,
                &tool_id,
                &name,
                Some(&input),
                check.level == permissions::Level::Deny,
            ) && !octipus_tools::flow_guard::owner_only_delivery(
                &self.user,
                &tool_id,
                &name,
                Some(&input),
            ) {
                check = permissions::Check {
                    level: permissions::Level::Ask,
                    source: Some("flow-guard".into()),
                    reason: Some(reason),
                };
            }
        }
        // A stored ALLOW authorizes asking, but cannot invent the user's answers.
        let level = if (question || codex_approval) && check.level != permissions::Level::Deny {
            permissions::Level::Ask
        } else {
            check.level
        };
        let call = ApprovalCall {
            tool_id: tool_id.clone(),
            action: name.clone(),
            tool_name: Some(name.clone()),
            args: Some(input.clone()),
            scoped_args: input.clone(),
            ..ApprovalCall::default()
        };
        let routed = route_approval(&self.db, &caller, &call, level, check.reason, check.source)
            .await
            .map_err(|e| e.message().to_owned())?;
        let mut input = input;
        let mut resolution = None;
        let mut allowed = match routed.route {
            Route::Execute => !codex_approval,
            Route::AskHuman => {
                let id = octipus_tools::approval::request(
                    &self.db,
                    &caller,
                    &tool_id,
                    &name,
                    &Value::Object(input.clone()),
                    &format!("CLI: {name}"),
                )
                .await
                .map_err(|e| e.message().to_owned())?;
                let (ok, answer) = octipus_tools::approval::wait(&self.db, &caller, &id).await;
                resolution = answer;
                ok
            }
            Route::Deny | Route::Blocked => false,
        };
        if allowed && question {
            // `parseCliAnswers` over the approval's resolution.
            match octipus_agent::permissions::parse_cli_answers(
                &Value::Object(input.clone()),
                resolution.as_deref(),
            ) {
                Ok(answers) => {
                    input.insert("answers".into(), Value::Object(answers));
                }
                Err(e) => {
                    tracing::warn!(agent = %self.agent_id, error = %e, "CLI question answers could not be read");
                    allowed = false;
                }
            }
        }
        // A stopped run answers nothing the user approved after the stop.
        if !self.run_live() {
            allowed = false;
        }
        if allowed && caller.flow.is_some() {
            octipus_tools::flow_guard::observe(
                &self.db,
                &self.session_id,
                &tool_id,
                &name,
                Some(
                    &raw["request"]["input"]
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
            )
            .await;
        }
        if allowed && !codex_approval && name == "Bash" && self.heavy_limited().await {
            octipus_tools::heavy::hold_slot(&mut input);
        }
        let why = routed
            .reason
            .map(|r| format!("Octipus {r}. Do not bypass this decision."));
        Ok(reply(
            allowed,
            why.as_deref().filter(|_| !allowed).unwrap_or(denied),
            &input,
        ))
    }
}

impl WorkerHost for Host {
    fn cli_settings(&self) -> BoxFuture<'_, Result<ResolvedSettings, String>> {
        Box::pin(async move {
            let state = self.state.upgrade().ok_or("front shut down")?;
            let tool = cli_tool_for(&self.row.model_id);
            let ctx = session_row(&self.db, &self.session_id)
                .await?
                .map(|s| s.context)
                .unwrap_or_default();
            let settings = apply_session_cli_settings(
                row_settings(&self.row),
                ctx.get("cliOverrides").unwrap_or(&Value::Null),
                (
                    &self.row.name,
                    &self.topic,
                    &self.role,
                    tool.map_or("", |t| t.adapter),
                ),
            )?;
            let env = match tool {
                Some(t) => provider_env(&state, t, &settings).await?,
                None => Vec::new(),
            };
            Ok(ResolvedSettings {
                settings,
                model_name: Some(self.row.name.clone()),
                owner: self.owner.clone(),
                provider_env: (!env.is_empty()).then(|| {
                    env.into_iter()
                        .map(|(k, v)| (k, Value::String(v)))
                        .collect()
                }),
            })
        })
    }
    /// `QuotaTracker.getStatus`: the `quota:<key>` entry of `kv_store`.
    fn quota_status(&self, key: &str) -> BoxFuture<'_, Result<QuotaStatus, String>> {
        let key = format!("quota:{key}");
        Box::pin(async move {
            let value: Option<String> = sqlx::query_scalar(
                "SELECT value FROM kv_store WHERE key = $1 AND (expires_at IS NULL OR expires_at > now())",
            )
            .bind(key)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())?;
            let state: Value = value
                .and_then(|v| serde_json::from_str(&v).ok())
                .unwrap_or_default();
            Ok(QuotaStatus {
                exhausted: state["exhausted"] == true,
                resets_at: state["resetsAt"].as_str().map(str::to_owned),
            })
        })
    }
    /// The `usage:<key>` entry: one object per window, the newest report of
    /// each, kept for a week after the last run that reported any.
    fn record_plan_usage(&self, key: &str, windows: Vec<Value>) -> BoxFuture<'_, ()> {
        let key = format!("usage:{key}");
        Box::pin(async move {
            let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let value: serde_json::Map<String, Value> = windows
                .into_iter()
                .filter_map(|mut w| {
                    let id = w.as_object_mut()?.remove("window")?.as_str()?.to_owned();
                    w["at"] = json!(at);
                    Some((id, w))
                })
                .collect();
            let written = sqlx::query(
                "INSERT INTO kv_store (key, value, expires_at)
                 VALUES ($1, $2, now() + interval '8 days')
                 ON CONFLICT (key) DO UPDATE SET expires_at = EXCLUDED.expires_at,
                   value = (kv_store.value::jsonb || EXCLUDED.value::jsonb)::text",
            )
            .bind(&key)
            .bind(Value::Object(value).to_string())
            .execute(&self.db)
            .await;
            if let Err(err) = written {
                tracing::warn!(%err, %key, "Could not save plan usage");
            }
        })
    }
    /// `QuotaTracker.markExhausted`: kept until the reset, else an hour.
    fn mark_exhausted(
        &self,
        key: &str,
        resets_at: Option<String>,
    ) -> BoxFuture<'_, Result<(), String>> {
        let key = format!("quota:{key}");
        Box::pin(async move {
            tracing::warn!(%key, ?resets_at, "Provider quota marked as exhausted");
            let value = json!({
                "exhausted": true,
                "exhaustedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "resetsAt": resets_at,
            });
            sqlx::query(
                "INSERT INTO kv_store (key, value, expires_at)
                 VALUES ($1, $2, now() + make_interval(secs => coalesce(
                   greatest(1, ceil(extract(epoch FROM ($3::text::timestamptz - now()))))::float8, 3600)))
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
            )
            .bind(key)
            .bind(value.to_string())
            .bind(resets_at)
            .execute(&self.db)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
    }
    fn session_context(&self, session_id: &str) -> BoxFuture<'_, Result<Option<Value>, String>> {
        let id = session_id.to_owned();
        Box::pin(async move { Ok(session_row(&self.db, &id).await?.map(|s| s.context)) })
    }
    fn set_cli_session(
        &self,
        session_id: &str,
        key: &str,
        record: Option<Value>,
    ) -> BoxFuture<'_, Result<(), String>> {
        let (id, key) = (session_id.to_owned(), key.to_owned());
        Box::pin(async move {
            if !is_uuid(&id) {
                return Ok(());
            }
            let q = match record {
                // `saveCliSession`: only into the generation it was made in.
                Some(rec) => {
                    let Some(generation) = rec["generation"].as_str() else {
                        return Ok(());
                    };
                    // The generation is checked in the statement itself, so a
                    // /clear between a read and this write cannot be overwritten.
                    sqlx::query(
                        "UPDATE sessions SET context = jsonb_set(coalesce(context, '{}'::jsonb), '{cliSessions}',
                           coalesce(context->'cliSessions', '{}'::jsonb) || jsonb_build_object($2::text, $3::text::jsonb))
                         WHERE id = $1::uuid
                           AND coalesce(context->>'conversationGeneration', context->>'clearedAt', '') = $4",
                    )
                    .bind(&id)
                    .bind(&key)
                    .bind(rec.to_string())
                    .bind(generation.to_owned())
                }
                None => sqlx::query(
                    "UPDATE sessions SET context = jsonb_set(context, '{cliSessions}', (context->'cliSessions') - $2::text)
                     WHERE id = $1::uuid AND context ? 'cliSessions'",
                )
                .bind(&id)
                .bind(&key),
            };
            q.execute(&self.db)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }
    fn context_messages(
        &self,
        session_id: &str,
        cleared_at: Option<&str>,
        after: &Cursor,
        generation: &str,
    ) -> BoxFuture<'_, Result<Vec<ContextRow>, String>> {
        let (id, cleared, after, generation) = (
            session_id.to_owned(),
            cleared_at.map(str::to_owned),
            after.clone(),
            generation.to_owned(),
        );
        Box::pin(async move {
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT id::text, role::text, content FROM messages
                  WHERE session_id = $1::uuid
                    AND coalesce(metadata->>'visibility', 'visible') <> 'internal'
                    AND role IN ('user', 'assistant')
                    -- Said while working: the CLI has its own, and each
                    -- answer stands without them.
                    AND coalesce(metadata->>'kind', '') <> 'progress'
                    AND (metadata->>'sessionGeneration' = $2
                         OR (metadata->>'sessionGeneration' IS NULL
                             AND ($3::text IS NULL OR created_at > $3::timestamptz)))
                    AND (created_at, id) > ($4::timestamptz, $5::uuid)
                  ORDER BY created_at, id",
            )
            .bind(&id)
            .bind(&generation)
            .bind(cleared)
            .bind(&after.created_at)
            .bind(&after.id)
            .fetch_all(&self.db)
            .await
            .map_err(|e| e.to_string())?;
            Ok(rows
                .into_iter()
                .map(|(id, role, content)| ContextRow { id, role, content })
                .collect())
        })
    }
    fn merge_agent_metadata(
        &self,
        _agent_id: &str,
        _patch: Value,
    ) -> BoxFuture<'_, Result<(), String>> {
        // The calling agent (root, child, worker) keeps its own row.
        ok(Ok(()))
    }
    fn record_usage(&self, record: Value, _incomplete: bool) -> BoxFuture<'_, ()> {
        // Returned with the completion: the caller's usage sink logs it.
        let mut u = self.usage.lock().unwrap_or_else(PoisonError::into_inner);
        accumulate_cli_usage(&mut u, &record["usage"]);
        ok(())
    }
    /// `redactAgentDiagnostics`: the vault values masked out of the failure text.
    fn redact(
        &self,
        stderr: String,
        run_error: Option<String>,
    ) -> BoxFuture<'_, Result<(String, Option<String>), String>> {
        Box::pin(async move {
            let state = self.state.upgrade().ok_or("front shut down")?;
            let values = crate::routes::agents_views::vault_values(
                &state,
                &self.user,
                self.workspace.as_deref(),
            )
            .await
            .map_err(|_| "Failure details withheld: credential redaction unavailable")?;
            let mask = |t: String| match octipus_tools::credential_redaction::redact_credential_data(
                &Value::String(t),
                &values,
            ) {
                Value::String(s) => s,
                _ => String::new(),
            };
            Ok((mask(stderr), run_error.map(mask)))
        })
    }
    /// `nativeCliEnvironment` (a host-identity environment keeps the owner's
    /// workstation configuration) then `environmentCredentialOptions`: the
    /// environment's PATH and vault-bound credentials, whose values are masked.
    fn runtime_env(
        &self,
        env: Env,
        skip_native: bool,
    ) -> BoxFuture<'_, Result<(Env, Vec<String>), String>> {
        Box::pin(async move {
            use octipus_tools::environment::{Backend, host_child_env, runtime_path};
            let (Some(profile), Some(state)) = (&self.profile, self.state.upgrade()) else {
                return Ok((env, Vec::new()));
            };
            let native = state
                .native
                .as_ref()
                .ok_or("native route without a database")?;
            let environment = crate::routes::settings_host::probe::runtime_environment(
                &self.db,
                native,
                profile,
                &self.agent_id,
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
            let host_identity = environment.backend == Backend::Host && environment.host_identity;
            let mut env = env;
            let mut secrets: Vec<String> = Vec::new();
            if host_identity {
                let host = host_child_env();
                secrets = host
                    .iter()
                    .filter(|(k, v)| {
                        octipus_tools::git::is_sensitive_env_name(k)
                            && v.len() >= MIN_INHERITED_SECRET_LENGTH
                    })
                    .map(|(_, v)| v.clone())
                    .collect();
                if !skip_native {
                    env = native_cli_environment(&environment.path_directories, &host, env);
                }
            }
            let get = |e: &Env, k: &str| e.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
            let set = |e: &mut Env, k: &str, v: String| {
                e.retain(|(n, _)| n != k);
                e.push((k.to_owned(), v));
            };
            if environment.backend != Backend::Ssh && !environment.path_directories.is_empty() {
                let path = get(&env, "PATH")
                    .or_else(|| std::env::var("PATH").ok())
                    .unwrap_or_default();
                let joined = environment
                    .path_directories
                    .iter()
                    .cloned()
                    .chain([path])
                    .collect::<Vec<_>>()
                    .join(":");
                set(&mut env, "PATH", runtime_path(&joined));
            }
            for b in &environment.credentials {
                let Some(v) = &b.value else {
                    return Err(format!(
                        "Credential {} is unavailable, expired or not permitted for execution environments. Connect it in Secrets and test readiness again.",
                        b.secret
                    ));
                };
                set(&mut env, &b.variable, v.0.clone());
                secrets.push(v.0.clone());
            }
            Ok((env, secrets))
        })
    }
    fn cli_binary(&self, _binary: &str) -> String {
        self.binary.to_string_lossy().into_owned()
    }
    fn antigravity_version(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(antigravity_version_probe(
            &self.binary,
            Duration::from_secs(2),
        ))
    }
    fn permission(&self) -> Option<PermissionFn> {
        let me = self.me.clone();
        Some(Arc::new(move |raw: Value| {
            let me = me.clone();
            Box::pin(async move {
                match me.upgrade() {
                    Some(host) => host.permit(raw).await,
                    None => Err("The CLI run has ended".into()),
                }
            })
        }))
    }
    fn commentary(&self, text: String, generation: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Some(state) = self.state.upgrade() else {
                return;
            };
            if !is_uuid(&self.session_id) {
                return;
            }
            let from = crate::root_tools::ProgressFrom {
                session_id: &self.session_id,
                user_id: &self.user,
                agent_id: &self.agent_id,
                generation: Some(&generation),
            };
            let kind = (json!("commentary"), Value::Null);
            if let Err(err) =
                crate::root_tools::post_progress(&state, &self.db, from, &text, kind).await
            {
                tracing::warn!(%err, agent_id = %self.agent_id, "CLI commentary not delivered");
            }
        })
    }
    fn hand_steers(&self, ids: &[String]) -> Vec<String> {
        let tickets: Vec<u64> = ids.iter().filter_map(|id| id.parse().ok()).collect();
        // Leaf locks only (the steering maps, then the queue): the worker
        // holds its own.
        self.state
            .upgrade()
            .and_then(|state| crate::swarm_host::steering_of(&state, &self.agent_id))
            .map(|q| {
                q.hand(&tickets)
                    .into_iter()
                    .map(|t| t.to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
    /// The agent manager's `bridgeEventsToGateway` for this run: streamed text,
    /// tool events and status reach the client like a native turn's.
    fn emit(&self, kind: &str, mut data: Value) {
        let kind = match kind {
            // The root agent's own loop reports its status, result and error.
            "status_change" | "complete" | "error" if self.root => return,
            "thought" => AgentEventKind::Thought,
            "action" => AgentEventKind::Action,
            "observation" => AgentEventKind::Observation,
            "error" => AgentEventKind::Error,
            "complete" => AgentEventKind::Complete,
            "permission_request" => AgentEventKind::PermissionRequest,
            "status_change" => AgentEventKind::StatusChange,
            _ => return,
        };
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let (Some(agents), false) = (state.agents.get(), self.session_id.is_empty()) else {
            return;
        };
        let applied = data
            .as_object_mut()
            .and_then(|fields| fields.remove("fileChangeApplied"))
            == Some(Value::Bool(true));
        // Route verified path evidence through the registry to persist it and publish
        // the normal gateway event once, under the turn's storage policy.
        if applied
            && kind == AgentEventKind::Action
            && data["type"] == "file_change"
            && let Some(handle) = agents.manager().get(&self.agent_id)
        {
            handle.emit(
                kind,
                json!({"type": "file_change", "path": data["path"], "action": data["action"]}),
            );
            return;
        }
        let now = chrono::Utc::now();
        let ctx = AgentContext {
            id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            user_id: self.user.clone(),
            workspace_id: self.workspace.clone(),
            funding: None,
            topic: self.topic.clone(),
            model: self.row.model_id.clone(),
            role: self.role.clone(),
            root: self.root,
            spoken: false,
            model_name: Some(self.row.name.clone()),
            model_from_workspace: self.row.from_workspace,
            run_id: None,
            content_storage_off: false,
            companion_briefing: false,
            execution_environment_id: None,
            pipeline_owned: false,
            hook_id: None,
            status: AgentStatus::Running,
            created_at: now,
            updated_at: now,
            completed_at: None,
        };
        let event = AgentEvent {
            kind,
            agent_id: self.agent_id.clone(),
            data,
            timestamp: now,
        };
        if let Some(e) = agent_event_to_gateway(&event, &ctx) {
            agents.service.runner.hub.publish_event(e);
        }
    }
}

impl RunHost for Host {
    fn session_access(&self) -> BoxFuture<'_, Result<Option<Value>, String>> {
        Box::pin(async move {
            Ok(Some(
                match session_row(&self.db, &self.session_id).await? {
                    Some(s) if s.user_id.as_deref().is_some_and(|u| u != self.user) => {
                        return Ok(None);
                    }
                    Some(s) => s.context,
                    None => json!({}),
                },
            ))
        })
    }
    fn history(&self) -> BoxFuture<'_, Result<HistoryLoad, String>> {
        Box::pin(async move {
            let ctx = session_row(&self.db, &self.session_id)
                .await?
                .map(|s| s.context)
                .unwrap_or_default();
            Ok(HistoryLoad {
                messages: self
                    .history
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
                generation: session_generation(&ctx),
                cleared_at: ctx
                    .get("clearedAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
    }
    fn persist_user_message(
        &self,
        _content: String,
    ) -> BoxFuture<'_, Result<Option<Cursor>, String>> {
        // The turn already stored its user row: its cursor is the latest one.
        Box::pin(async move {
            if !is_uuid(&self.session_id) {
                return Ok(None);
            }
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT id::text, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
                   FROM messages WHERE session_id = $1::uuid AND role = 'user'
                  ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(&self.session_id)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| e.to_string())?;
            Ok(row.map(|(id, created_at)| Cursor { id, created_at }))
        })
    }
    fn execute_tool(
        &self,
        call_id: String,
        name: String,
        args: Map<String, Value>,
        abort: CancellationToken,
    ) -> BoxFuture<'_, Result<ToolOutcome, ToolFault>> {
        use tracing::Instrument as _;
        // `execute_tool <name>` for a call the CLI makes through the bridge.
        let span = octipus_core::telemetry::execute_tool(
            &name,
            Some(call_id.as_str()).filter(|id| !id.is_empty()),
            None,
            &self.agent_id,
            &self.role,
        );
        let traced = span.clone();
        Box::pin(
            async move {
                let result = if name == "get_cli_run_context" {
                    match self.run.get().and_then(Weak::upgrade) {
                        Some(run) => run.run_context_tool(&args).await,
                        None => Err("The run has ended".into()),
                    }
                } else {
                    match self
                        .executor
                        .as_ref()
                        .and_then(|e| e(&name, Value::Object(args)))
                    {
                        Some(fut) => tokio::select! {
                            () = abort.cancelled() => Err("Tool execution cancelled".into()),
                            r = fut => r,
                        },
                        None => Err(format!(
                            "Tool \"{name}\" is not available on this backend yet."
                        )),
                    }
                };
                if result.is_err() {
                    octipus_core::telemetry::fail(&traced, "ToolError");
                }
                Ok(match result {
                    Ok(text) => ToolOutcome {
                        messages: vec![text],
                        is_error: false,
                    },
                    Err(e) => ToolOutcome {
                        messages: vec![format!("Error: {e}")],
                        is_error: true,
                    },
                })
            }
            .instrument(span),
        )
    }
    fn withheld(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            let Some(state) = self.state.upgrade() else {
                return Some("The server is shutting down.".into());
            };
            let content = Content::of_session(&self.session_id);
            crate::agent_host::egress(&state, &self.row, &content, Some(&self.user))
                .await
                .err()
        })
    }
    fn skill_index(
        &self,
        role: &str,
        native_prefix: Option<&str>,
    ) -> BoxFuture<'_, Result<String, String>> {
        let (role, native) = (role.to_owned(), native_prefix.map(str::to_owned));
        Box::pin(async move {
            let state = self.state.upgrade().ok_or("front shut down")?;
            crate::skill_tools::role_skill_index(
                &state,
                &self.user,
                self.workspace.as_deref(),
                &role,
                native.as_deref(),
            )
            .await
        })
    }
    fn plugin_sections(&self, role: &str) -> BoxFuture<'_, Vec<String>> {
        let role = role.to_owned();
        Box::pin(async move {
            let Some(state) = self.state.upgrade() else {
                return Vec::new();
            };
            let sections =
                crate::agent_host::plugin_sections(&state, self.workspace.as_deref(), &role).await;
            sections
                .into_iter()
                .map(|(_, text)| text.trim_start().to_owned())
                .collect()
        })
    }
    /// `workPlanRepository.read`: a session that is not the user's has no plan.
    fn work_plan(&self) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            if !is_uuid(&self.session_id) || !is_uuid(&self.user) {
                return Ok(json!({ "revision": 0, "current": null }));
            }
            let plan = crate::gateway::handlers::commands::read_plan(
                &self.db,
                &self.session_id,
                &self.user,
            )
            .await?;
            Ok(plan.map_or_else(
                || json!({ "revision": 0, "current": null }),
                |p| serde_json::to_value(p).unwrap_or_default(),
            ))
        })
    }
    /// `runPermissionProfile(context)`: the pipeline profile a stage worker runs under.
    fn permission_run(&self) -> BoxFuture<'_, Result<Option<PermissionRun>, String>> {
        Box::pin(async move {
            let mut caller = self.caller().await;
            caller.metadata = crate::turn_tools::stage_metadata(&self.agent_id);
            let Some(run) =
                octipus_tools::run_grants::run_permission_profile(&self.db, &caller).await
            else {
                return Ok(None);
            };
            let p = &run.profile;
            Ok(Some(PermissionRun {
                pipeline_id: run.pipeline_id.clone(),
                approved_at: run
                    .metadata
                    .get("permissionProfile")
                    .and_then(|v| v.get("approvedAt"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                execution_scope: serde_json::to_value(p.execution_scope)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned)),
                repositories: std::iter::once(p.repo_path.clone())
                    .chain(p.repo_paths.iter().cloned())
                    .collect(),
                commands: p
                    .commands
                    .iter()
                    .map(|c| octipus_tools::cli_agent::command::redacted_command(c))
                    .collect(),
            }))
        })
    }
    fn environment(&self) -> Option<RunEnvironment> {
        let p = self.profile.as_ref()?;
        Some(RunEnvironment {
            description: crate::routes::sessions::environment_description(Some(p)),
            host_services: p["hostServices"] == true,
            background_ask: p["background"] == "ask",
        })
    }
    fn give_back_steer(&self, id: &str, content: &str) -> bool {
        let Ok(ticket) = id.parse::<u64>() else {
            return false;
        };
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        crate::swarm_host::steering_of(&state, &self.agent_id)
            .is_some_and(|q| q.give_back(ticket, content.to_owned()))
    }
    fn detached_count(&self) -> usize {
        self.children().map_or(0, |c| c.count())
    }
    fn detached_list(&self) -> Vec<PendingDetached> {
        let list = self.children().map(|c| c.list()).unwrap_or_default();
        list.into_iter()
            .map(|p| PendingDetached {
                child_id: p.child_id,
                topic: p.info.topic,
                running_ms: p.running_ms,
            })
            .collect()
    }
    fn take_notices(&self) -> Vec<String> {
        self.children()
            .map(|c| c.take_notices())
            .unwrap_or_default()
    }
    fn auto_collect_timeout(&self) -> Duration {
        self.children()
            .map_or(Duration::ZERO, |c| c.finalize_timeout())
    }
    fn collect_all(&self, timeout: Duration) -> BoxFuture<'_, Vec<ChildResult>> {
        Box::pin(async move {
            match self.children() {
                Some(c) => c.collect_all(timeout).await,
                None => Vec::new(),
            }
        })
    }
    fn cancel_all(&self, reason: &str) {
        if let Some(c) = self.children() {
            c.cancel_all(reason);
        }
    }
    /// `cancelWaits(agentId)`: the run's pending approvals expire, which
    /// releases their waiters as unapproved.
    fn cancel_waits(&self) {
        self.permissions.cancel_waits(&self.agent_id);
    }
    fn redeliver_last(&self) -> usize {
        self.children().map_or(0, |c| c.redeliver_last())
    }
    fn interrupt_waits(&self) {
        if let Some(state) = self.state.upgrade()
            && let Some(host) = state.agents.get()
        {
            host.swarm.interrupt_waits(&self.agent_id);
        }
    }
    fn mark_collected(&self, node_id: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let store = PgSwarmStore::new(self.db.clone());
            store.mark_collected(&node_id).await
        })
    }
    fn inline_ui_repair(&self, _text: String) -> BoxFuture<'_, Result<Option<String>, String>> {
        ok(Ok(None))
    }
    fn store_inline_ui(&self, text: String) -> BoxFuture<'_, Result<String, String>> {
        ok(Ok(text))
    }
    fn audit(&self, _completed: bool, _details: Value) -> BoxFuture<'_, Result<(), String>> {
        ok(Ok(()))
    }
    fn update_status(&self, _patch: Value) -> BoxFuture<'_, Result<(), String>> {
        ok(Ok(()))
    }
    fn record_completion(&self, _record: Value) -> BoxFuture<'_, Result<(), String>> {
        ok(Ok(()))
    }
}

#[cfg(test)]
#[path = "cli_host_sign_in_tests.rs"]
mod sign_in_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use octipus_models::Message;

    fn version_wrapper(dir: &Path, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let wrapper = dir.join("agy");
        std::fs::write(&wrapper, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        wrapper
    }

    #[tokio::test]
    async fn antigravity_version_probe_accepts_a_version_and_bounds_output() {
        let dir = tempfile::tempdir().unwrap();
        let wrapper = version_wrapper(dir.path(), "printf '1.6.4\\n'");
        assert_eq!(
            antigravity_version_probe(&wrapper, Duration::from_secs(2))
                .await
                .as_deref(),
            Some("1.6.4\n")
        );

        let wrapper = version_wrapper(dir.path(), "while :; do printf '1.6.4\\n'; done");
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                antigravity_version_probe(&wrapper, Duration::from_secs(30))
            )
            .await
            .expect("oversized output is rejected before the probe deadline"),
            None
        );
    }

    #[tokio::test]
    async fn antigravity_version_probe_timeout_kills_wrapper_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let wrapper = version_wrapper(
            dir.path(),
            r#"
            (touch "$0.started"; sleep 1; touch "$0.survived") &
            wait
        "#,
        );
        assert_eq!(
            antigravity_version_probe(&wrapper, Duration::from_millis(450)).await,
            None
        );
        assert!(
            dir.path().join("agy.started").exists(),
            "descendant was started"
        );
        tokio::time::sleep(Duration::from_millis(650)).await;
        assert!(
            !dir.path().join("agy.survived").exists(),
            "descendant survived probe cleanup"
        );
    }

    /// A CLI stage of a pipeline lane runs in the lane's worktree, a swarm
    /// child in its own, and any other run has none.
    #[test]
    fn a_cli_run_takes_its_childs_or_lanes_worktree() {
        let lane = tempfile::tempdir().unwrap();
        let mut turn = CliTurn {
            executor: None,
            root: false,
            resume_key: None,
            waits_for_reset: false,
            worktree: None,
            agent_id: Some("cli-lane-agent".into()),
            topic: "build".into(),
            role: "coding".into(),
            attended: None,
            email: false,
            monitor: false,
        };
        assert_eq!(turn.tree(), None);
        let _scope = crate::turn_tools::stage_scope(
            "cli-lane-agent",
            "pipe-1",
            Some("item-1"),
            Some(&lane.path().to_string_lossy()),
            None,
        );
        assert_eq!(turn.tree(), std::fs::canonicalize(lane.path()).ok());
        turn.worktree = Some("/child".into());
        assert_eq!(turn.tree(), Some("/child".into()));
    }

    #[test]
    fn cli_usage_preserves_cache_breakdown_without_adding_it_to_input_twice() {
        let mut usage = Usage::default();
        accumulate_cli_usage(&mut usage, &json!({"available": false}));
        assert!(!usage.available);
        accumulate_cli_usage(
            &mut usage,
            &json!({
                "inputTokens": 200, "outputTokens": 15, "cacheReadTokens": 120,
                "cacheCreationTokens": 30, "available": true,
            }),
        );
        accumulate_cli_usage(
            &mut usage,
            &json!({
                "inputTokens": 90, "outputTokens": 5, "cacheReadTokens": 50,
                "cacheCreationTokens": 10, "available": true,
            }),
        );
        assert_eq!(usage.input_tokens, 290);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.total_tokens, 310);
        assert_eq!(usage.cache_read_tokens, Some(170));
        assert_eq!(usage.cache_creation_tokens, 40);
        assert!(usage.available);
    }

    #[test]
    fn split_keeps_system_apart_and_turns_tool_results_into_user_text() {
        let req = Request {
            messages: vec![
                Message::system("be brief"),
                Message::user("hi"),
                Message::assistant("hello", vec![]),
                Message {
                    role: Role::Tool,
                    content: "42".into(),
                    ..Message::user("")
                },
                Message::user("again"),
            ],
            ..Request::default()
        };
        let (system, rest) = split(&req);
        assert_eq!(system, "be brief");
        let rows: Vec<_> = rest
            .iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("user", "hi"),
                ("assistant", "hello"),
                ("user", "[tool result] 42"),
                ("user", "again")
            ]
        );
    }

    #[test]
    fn session_override_replaces_model_and_effort_flag_only_for_its_scope() {
        let base = CliSettings {
            extra_args: Some(vec!["--effort".into(), "low".into(), "--x".into()]),
            ..CliSettings::default()
        };
        let entries = json!([
            { "modelName": "m", "topic": "general", "model": "opus", "effort": "high" },
            { "modelName": "m", "topic": "general", "role": "general", "effort": "max" },
        ]);
        let scope = ("m", "general", "general", "Claude Code");
        let got = apply_session_cli_settings(base.clone(), &entries, scope).unwrap();
        assert_eq!(got.model.as_deref(), Some("opus"));
        assert!(got.session_model_override);
        assert_eq!(got.effort.as_deref(), Some("max"));
        assert_eq!(got.extra_args, Some(vec!["--x".into()]));
        let other =
            apply_session_cli_settings(base, &entries, ("n", "general", "general", "Claude Code"))
                .unwrap();
        assert_eq!(other.model, None);
        let bad = json!([{ "modelName": "m", "topic": "general", "effort": "nope" }]);
        assert!(apply_session_cli_settings(CliSettings::default(), &bad, scope).is_err());
    }

    #[test]
    fn cli_spawn_refusals_follow_node() {
        let row = crate::agent_host::raw_row("cli", "cli/claude-code");
        let host = json!({ "backend": "host", "hostIdentity": true });
        assert_eq!(cli_refusal(&row, None, false, false), None);
        assert_eq!(cli_refusal(&row, Some(&host), false, false), None);
        for p in [
            json!({ "backend": "host", "hostIdentity": false }),
            json!({ "backend": "ssh", "hostIdentity": true }),
            json!({ "backend": "sandbox" }),
        ] {
            let m = cli_refusal(&row, Some(&p), false, false).unwrap();
            assert!(
                m.starts_with("This environment requires an API or local model."),
                "{m}"
            );
        }
        assert!(
            cli_refusal(&row, None, true, false)
                .unwrap()
                .contains("another install")
        );
        assert!(
            cli_refusal(&row, None, false, true)
                .unwrap()
                .contains("read-only hook turn")
        );
    }
}

#[cfg(test)]
mod unsent_tests {
    use super::Unsent;

    #[test]
    fn steers_not_handed_on_go_back_under_their_tickets() {
        let queue = octipus_agent::Steering::default();
        let a = queue.steer(octipus_models::Message::user("a")).unwrap();
        let b = queue.steer(octipus_models::Message::user("b")).unwrap();
        let mut unsent = Unsent {
            queue: &queue,
            left: queue.drain_tickets().into(),
        };
        // The first went to the CLI; the run ends before the second.
        unsent.left.pop_front();
        drop(unsent);
        let back = queue.drain_tickets();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].0, b);
        assert_ne!(back[0].0, a);
        assert_eq!(back[0].1.content, "b");
    }
}
