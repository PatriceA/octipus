//! The worker layer of `CLIAgentWorker.executeCLI`
//! (src/core/cli-agent-worker.ts) around [`run_cli_hooked`]: one vendor CLI
//! invocation with its settings, quota and spend checks, vendor session
//! reuse (store key, fingerprint, resume, cold retries after a dead session
//! or an overflowing prompt), the run's environment (`cliEnvFor`, runtime
//! credentials and their masking, a managed scratch directory), live
//! steering over Claude's stream-json input (interrupt at a tool boundary,
//! acknowledged guidance), the permission relay, the turn and billable-token
//! budget kills, usage accounting with character estimates, commentary,
//! context telemetry, prompt dumps and quota detection.
//!
//! Everything owned by other subsystems — repositories, the quota tracker,
//! cost accounting, the permission decision path, credential redaction and
//! the agent service — is reached through [`WorkerHost`]. The prompt
//! assembly of `run()` (history, run-context block, bridge guidance) and the
//! bridge's own tool execution stay with the caller: it hands the worker its
//! messages, system parts and the bridge connection.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use octipus_models::js::{stringify, utf16_len};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::args::{
    BuildEnv, BuildRequest, CliConnection, CliImage, CliSettings, McpLaunch, Resume, build,
    stable_first, volatile_marker,
};
use super::codex_app::STEER_READ;
use super::codex_context::CodexContextReader;
use super::parser::{CliOutputParser, CliSignal};
use super::run::{
    ActiveClock, Before, Control, PermissionFn, RunHooks, RunIo, RunSpec, exit_failure,
    run_cli_hooked,
};
use super::session_store::{
    ResumeStyle, child_cli_session_key, claim_cli_session, cli_session_holder, fingerprint_run,
    owned_resume_key, release_cli_sessions, resume_style, root_cli_session_key, usable_record,
};
use super::vendors::{
    MuseRun, MuseSetup, dispose_muse_home, muse_session_log_exists, muse_workspace_for,
    prepare_muse_home,
};
use crate::credential_redaction::redact_credential_data;
use crate::environment::{SpaceRun, ToolHome, runtime_path_in, with_tool_home};
use crate::format::FILE_CHANGE_TOOLS;

/// `emptyCounters()`.
#[must_use]
pub fn empty_counters() -> Value {
    json!({ "toolCalls": 0, "filesChanged": 0, "commandsRun": 0, "approvalsRequired": 0,
        "approvalsDenied": 0, "autoApproved": 0, "permissionDenials": 0, "toolErrors": 0, "byName": {} })
}

/// `mergeCounters(a, b)` over the JSON form, keeping `byName` in insertion order.
#[must_use]
pub fn merge_counters(a: &Value, b: &Value) -> Value {
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let mut out = Map::new();
    for k in [
        "toolCalls",
        "filesChanged",
        "commandsRun",
        "approvalsRequired",
        "approvalsDenied",
        "autoApproved",
        "permissionDenials",
        "toolErrors",
    ] {
        out.insert(k.into(), octipus_models::js::number(num(a, k) + num(b, k)));
    }
    let mut by_name = a
        .get("byName")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (name, n) in b
        .get("byName")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let sum =
            by_name.get(name).and_then(Value::as_f64).unwrap_or(0.0) + n.as_f64().unwrap_or(0.0);
        by_name.insert(name.clone(), octipus_models::js::number(sum));
    }
    out.insert("byName".into(), Value::Object(by_name));
    for k in ["policyRefusals", "uncertainActionIds"] {
        let mut union: Vec<Value> = Vec::new();
        for v in [a, b]
            .iter()
            .filter_map(|x| x.get(k))
            .filter_map(Value::as_array)
            .flatten()
        {
            if !union.contains(v) {
                union.push(v.clone());
            }
        }
        if !union.is_empty() {
            out.insert(k.into(), Value::Array(union));
        }
    }
    Value::Object(out)
}

/// `CLI_MIN_CONTEXT_TOKENS`.
const CLI_MIN_CONTEXT_TOKENS: u64 = 128_000;
const CHECKPOINT_PREFIX: &str = "[Conversation checkpoint]";
const TOOL_DISCOVERY_TOOL_ID: &str = "tool_discovery";
/// How long Claude has to acknowledge a steering interrupt (Node's fixed
/// 30 s; [`WorkerSetup::interrupt_ack`] overrides it in tests).
pub const INTERRUPT_ACK: Duration = Duration::from_secs(30);
/// From this version Claude Code moves running work to the background for a
/// person's message with `priority: "now"`
/// (<https://code.claude.com/docs/en/agent-sdk/typescript>, `SDKUserMessage`).
const CLAUDE_LIVE_INPUT: [u32; 3] = [2, 1, 286];
/// How long a message waits for the running tools to end by themselves before
/// they move to the background. Most calls are over by then.
const TOOL_GRACE: Duration = Duration::from_secs(3);
/// How long the input stays open after a turn for work a message moved to the
/// background: Claude Code's own limit for such work at the end of a run.
const MOVED_WORK_WAIT: Duration = Duration::from_mins(10);
/// Moved work has ended: how long Claude has to start the turn about it.
const MOVED_WORK_REPORT: Duration = Duration::from_secs(30);

fn js_regex(pattern: &str) -> regress::Regex {
    regress::Regex::with_flags(pattern, "i").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

static PROMPT_TOO_LONG: LazyLock<regress::Regex> = LazyLock::new(|| {
    js_regex(
        "prompt is too long|ran out of room in the model.s context window|context[_ ]length[_ ]exceeded|exceeds? the context window|maximum context length",
    )
});
static DEAD_SESSION: LazyLock<regress::Regex> = LazyLock::new(|| {
    js_regex(
        "no conversation found|session not found|sessionNotFound|no rollout found for thread|invalid run configuration: unknown tool names",
    )
});
static BRIDGED_TOOL: LazyLock<regress::Regex> = LazyLock::new(|| {
    regress::Regex::new(r"^mcp__octipus(?:_run_[a-f0-9]+)?__|^octipus[_.]|^octipus_run_[a-f0-9]+\.")
        .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});
static TURN_LIMIT: LazyLock<regress::Regex> = LazyLock::new(|| {
    regress::Regex::new("max-turns limit").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});

fn matches(re: &regress::Regex, text: &str) -> bool {
    re.find(text).is_some()
}

/// One `CLIToolConfig` row, as far as the worker uses it.
#[derive(Debug)]
pub struct CliTool {
    pub name: &'static str,
    /// The adapter family (`adapter ?? name`).
    pub adapter: &'static str,
    pub quota_provider: &'static str,
    pub model_provider: &'static str,
    pub octipus_tools_only: bool,
    patterns: &'static [&'static str],
    quota: &'static str,
}

// Claude Code says "You've hit your session limit · resets 3:45pm".
const CLAUDE_QUOTA: &str =
    "rate.?limit|quota|exceeded|too many|hit your .{0,20}limit|usage limit|limit reached";

static CLI_TOOLS: [CliTool; 9] = [
    CliTool {
        name: "Claude Code",
        adapter: "Claude Code",
        quota_provider: "claude-code",
        model_provider: "anthropic",
        octipus_tools_only: false,
        patterns: &["cli/claude", "cli/claude-code"],
        quota: CLAUDE_QUOTA,
    },
    CliTool {
        name: "Antigravity",
        adapter: "Antigravity",
        quota_provider: "antigravity",
        model_provider: "google",
        octipus_tools_only: true,
        patterns: &["cli/antigravity", "cli/agy", "cli/gemini", "cli/gemini-cli"],
        quota: "rate.?limit|quota|exceeded|resource.?exhausted",
    },
    CliTool {
        name: "Copilot",
        adapter: "Copilot",
        quota_provider: "copilot",
        model_provider: "github",
        octipus_tools_only: true,
        patterns: &["cli/copilot", "cli/github-copilot"],
        quota: "rate.?limit|quota|exceeded|premium request|limit reached|usage limit",
    },
    // isProviderQuotaMessage || the adapter's own pattern.
    CliTool {
        name: "Codex CLI",
        adapter: "Codex CLI",
        quota_provider: "codex-cli",
        model_provider: "openai",
        octipus_tools_only: false,
        patterns: &["cli/codex", "cli/codex-cli"],
        quota: "(?:hit|reached|exceeded).{0,20}(?:usage|subscription) limit|quota.{0,20}(?:exhaust|exceed)|insufficient.quota|rate.?limit|quota|exceeded|limit reached",
    },
    CliTool {
        name: "Mistral Vibe",
        adapter: "Mistral Vibe",
        quota_provider: "mistral-vibe",
        model_provider: "mistral",
        octipus_tools_only: false,
        patterns: &["cli/vibe", "cli/mistral-vibe"],
        quota: "rate.?limit|quota|exceeded|insufficient|limit reached",
    },
    CliTool {
        name: "Muse Code",
        adapter: "Muse Code",
        quota_provider: "muse-code",
        model_provider: "meta",
        octipus_tools_only: true,
        patterns: &["cli/muse"],
        // isProviderQuotaMessage, then Muse's own wording.
        quota: "(?:hit|reached|exceeded).{0,20}(?:usage|subscription) limit|quota.{0,20}(?:exhaust|exceed)|insufficient.quota|rate.?limit|quota|allowance|exceeded|limit reached|usage limit",
    },
    CliTool {
        name: "Claude Code (z.ai GLM)",
        adapter: "Claude Code",
        quota_provider: "zai-cli",
        model_provider: "zai",
        octipus_tools_only: false,
        patterns: &["cli/glm", "cli/glm-code", "cli/zai"],
        quota: CLAUDE_QUOTA,
    },
    CliTool {
        name: "Claude Code (Moonshot Kimi)",
        adapter: "Claude Code",
        quota_provider: "moonshot-cli",
        model_provider: "moonshot",
        octipus_tools_only: false,
        patterns: &["cli/kimi", "cli/kimi-code", "cli/moonshot"],
        quota: CLAUDE_QUOTA,
    },
    CliTool {
        name: "Grok Build",
        adapter: "Grok Build",
        quota_provider: "grok-build",
        model_provider: "grok",
        octipus_tools_only: true,
        patterns: &["cli/grok-build", "cli/grok"],
        quota: "rate.?limit|quota|too many requests|usage limit",
    },
];

/// `getCLIToolConfig(modelId)`.
#[must_use]
pub fn cli_tool_for(model_id: &str) -> Option<&'static CliTool> {
    CLI_TOOLS.iter().find(|t| {
        t.patterns
            .iter()
            .any(|p| model_id == *p || model_id.strip_prefix(p).is_some_and(|r| r.starts_with('/')))
    })
}

/// Can this CLI model be the Companion model? Only an adapter whose every
/// action goes through the run's Octipus tools (`octipus_tools_only`): there
/// Companion's restricted toolbox is the whole of what the CLI can do. The
/// web picker keeps the same model ids in `src/shared/cli-capabilities.ts`
/// (`OCTIPUS_TOOLS_ONLY_CLI_MODELS`).
#[must_use]
pub fn companion_capable(model_id: &str) -> bool {
    cli_tool_for(model_id).is_some_and(|t| t.octipus_tools_only)
}

/// The adapters [`companion_capable`] admits, in table order: "Antigravity,
/// Copilot, Muse Code or Grok Build".
#[must_use]
pub fn companion_capable_names() -> String {
    let names: Vec<&str> = CLI_TOOLS
        .iter()
        .filter(|t| t.octipus_tools_only)
        .map(|t| t.name)
        .collect();
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => (*last).to_owned(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

impl CliTool {
    /// The CLI prints its whole result at exit (`bufferOutput`): it takes no
    /// message while it works.
    #[must_use]
    pub fn buffers_output(&self) -> bool {
        self.name == "Mistral Vibe"
    }

    /// `isQuotaError(output)`.
    #[must_use]
    pub fn is_quota_error(&self, output: &str) -> bool {
        matches(&js_regex(self.quota), output)
    }
}

/// `cliQuotaKey`.
#[must_use]
pub fn cli_quota_key(provider: &str, owner: Option<&CredentialOwner>) -> String {
    match owner {
        Some(o) if provider == "codex-cli" && o.token.is_none() => {
            format!("{provider}:chatgpt:user:{}", o.user_id)
        }
        Some(o) => format!("{provider}:user:{}", o.user_id),
        None => provider.to_owned(),
    }
}

/// Whose CLI login a run uses (`CliCredentialOwner`); `None` is the install's.
#[derive(Debug, Clone)]
pub struct CredentialOwner {
    pub user_id: String,
    pub token: Option<String>,
}

impl CredentialOwner {
    /// Identifies the managed subscription home for a saved thread.
    #[must_use]
    pub fn chatgpt_scope(&self) -> Option<String> {
        self.token
            .is_none()
            .then(|| format!("chatgpt:{}", self.user_id))
    }
}

type Env = Vec<(String, String)>;

fn set(env: &mut Env, key: &str, value: String) {
    if let Some(slot) = env.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
    } else {
        env.push((key.to_owned(), value));
    }
}

fn get<'e>(env: &'e Env, key: &str) -> Option<&'e str> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// `buildChildEnv`: PATH/HOME/locale and the CLI's own auth, never the
/// server's whole environment. `process` is the server's environment.
#[must_use]
pub fn build_child_env(
    model_provider: &str,
    tool_env: &Env,
    inherit_api_keys: bool,
    process: &Env,
) -> Env {
    let mut env = Env::new();
    let pass = |env: &mut Env, k: &str| {
        if let Some(v) = get(process, k) {
            set(env, k, v.to_owned());
        }
    };
    for k in [
        "PATH",
        "HOME",
        "LANG",
        "TERM",
        "TZ",
        "SHELL",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "CODEX_HOME",
        "SystemRoot",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "PATHEXT",
        "ComSpec",
        "TEMP",
        "TMP",
        "CLAUDE_CODE_GIT_BASH_PATH",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
        "CommonProgramFiles",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERNAME",
        "USERDOMAIN",
        "windir",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "OS",
    ] {
        pass(&mut env, k);
    }
    for (k, _) in process.iter().filter(|(k, _)| k.starts_with("LC_")) {
        pass(&mut env, k);
    }
    let auth: &[&str] = match model_provider {
        "anthropic" => &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        "openai" => &["OPENAI_API_KEY", "CODEX_API_KEY"],
        "google" => &[
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
        ],
        "mistral" => &["MISTRAL_API_KEY"],
        "meta" => &["META_API_KEY"],
        "grok" => &["XAI_API_KEY"],
        // Not `GH_TOKEN` or `GITHUB_TOKEN`: those are Octipus's own or a
        // repository's, and Copilot would sign in with them.
        "github" => &["COPILOT_GITHUB_TOKEN"],
        _ => &[],
    };
    // Where the CLI's own login is found.
    let login: &[&str] = match model_provider {
        "google" => &["ANTIGRAVITY_GEMINI_DIR"],
        "grok" => &["GROK_HOME", "GROK_AUTH_PATH"],
        // The keychain that holds `copilot login`, and an enterprise's host.
        "github" => &[
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "COPILOT_GH_HOST",
            "GH_HOST",
        ],
        _ => &[],
    };
    for k in login {
        pass(&mut env, k);
    }
    if inherit_api_keys {
        for k in auth {
            pass(&mut env, k);
        }
    }
    if model_provider == "anthropic" {
        pass(&mut env, "CLAUDE_CODE_OAUTH_TOKEN");
    }
    for (k, v) in tool_env {
        set(&mut env, k, v.clone());
    }
    let path = runtime_path_in(
        get(&env, "PATH").unwrap_or_default(),
        get(process, "HOME").unwrap_or_default(),
    );
    set(&mut env, "PATH", path);
    if get(&env, "npm_config_store_dir").is_none() {
        set(
            &mut env,
            "npm_config_store_dir",
            "/tmp/octipus-pnpm-store".into(),
        );
    }
    env.retain(|(k, _)| k != "CLAUDECODE");
    env
}

/// Every auth variable a vendor CLI reads, stripped from a personal run.
const SERVER_AUTH_VARS: [&str; 13] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "OPENAI_BASE_URL",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "MISTRAL_API_KEY",
    "XAI_API_KEY",
    "META_API_KEY",
];

const PERSONAL_CODEX_DIR: &str = ".codex-chatgpt";

fn personal_cli_home(workspace_root: &Path, user: &str) -> Option<PathBuf> {
    if user.len() != 36 || uuid::Uuid::try_parse(user).is_err() {
        return None;
    }
    Some(workspace_root.join("users").join(user).join("cli-home"))
}

/// The owner's isolated home for a managed subscription login.
#[must_use]
pub fn personal_codex_home(workspace_root: &Path, user: &str) -> Option<PathBuf> {
    Some(personal_cli_home(workspace_root, user)?.join(PERSONAL_CODEX_DIR))
}

/// `cliEnvFor`: an install row keeps `buildChildEnv`; a personal row runs in
/// its owner's CLI home with only the owner's token.
///
/// # Errors
/// An invalid owner id, an uncreatable home, or a vendor without a personal mode.
pub fn cli_env_for(
    owner: Option<&CredentialOwner>,
    tool: &CliTool,
    tool_env: &Env,
    inherit_api_keys: bool,
    process: &Env,
    workspace_root: &Path,
) -> Result<Env, String> {
    let Some(owner) = owner else {
        return Ok(build_child_env(
            tool.model_provider,
            tool_env,
            inherit_api_keys,
            process,
        ));
    };
    let mut env = build_child_env(tool.model_provider, tool_env, false, process);
    env.retain(|(k, _)| !SERVER_AUTH_VARS.contains(&k.as_str()));
    let home = personal_cli_home(workspace_root, &owner.user_id)
        .ok_or_else(|| format!("Invalid CLI credential owner: {}", owner.user_id))?;
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&home)
            .map_err(|e| e.to_string())?;
    }
    let h = home.to_string_lossy().into_owned();
    set(&mut env, "HOME", h.clone());
    set(&mut env, "USERPROFILE", h.clone());
    set(&mut env, "CLAUDE_CONFIG_DIR", format!("{h}/.claude"));
    set(&mut env, "CODEX_HOME", format!("{h}/.codex"));
    set(&mut env, "XDG_CONFIG_HOME", format!("{h}/.config"));
    let Some(token) = owner.token.as_ref() else {
        return if tool.adapter == "Codex CLI" {
            // Avoid mixing this user's ChatGPT login with their API-key rows.
            set(&mut env, "CODEX_HOME", format!("{h}/{PERSONAL_CODEX_DIR}"));
            Ok(env)
        } else {
            Err(format!("{} requires a personal token", tool.name))
        };
    };
    let var = match tool.model_provider {
        "anthropic" if token.starts_with("sk-ant-api") => "ANTHROPIC_API_KEY",
        "anthropic" => "CLAUDE_CODE_OAUTH_TOKEN",
        "openai" => "OPENAI_API_KEY",
        "google" => "GEMINI_API_KEY",
        "mistral" => "MISTRAL_API_KEY",
        _ => return Err(format!("{} cannot run on a personal credential", tool.name)),
    };
    set(&mut env, var, token.clone());
    Ok(env)
}

/// `openSpaceToolHome` over the caller-resolved space: the token only when
/// the member may have the agent write, and the member as git author.
fn open_space_tool_home(space: &SpaceRun) -> Result<ToolHome, String> {
    crate::environment::open_space_tool_home(space).map_err(|e| e.to_string())
}

/// `cliSpaceEnv`: `HOME`, git and gh config move to the run's tool home and
/// the host's identity variables go; the vendor's own config directory stays
/// where `env` had it, so the CLI itself is still signed in.
#[must_use]
pub fn cli_space_env(mut env: Env, home: &ToolHome) -> Env {
    if let Some(h) = get(&env, "HOME")
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
    {
        for (key, dir) in [("CLAUDE_CONFIG_DIR", ".claude"), ("CODEX_HOME", ".codex")] {
            if get(&env, key).is_none() {
                set(&mut env, key, format!("{h}/{dir}"));
            }
        }
    }
    with_tool_home(env, home)
}

/// `discoverCodexMcpServers`: the MCP servers Codex would load, so the run
/// can disable every one of them except the bridge.
///
/// # Errors
/// The listing failed or is malformed: an unscoped run is refused.
pub async fn discover_codex_mcp_servers(
    working_directory: &Path,
    run_env: &Env,
) -> Result<Vec<super::args::NamedServer>, String> {
    discover_codex_mcp_servers_of(Path::new("codex"), working_directory, run_env).await
}

/// [`discover_codex_mcp_servers`] with the `codex` the caller will start, so
/// a configured binary path is listed by itself.
///
/// # Errors
/// As [`discover_codex_mcp_servers`].
pub async fn discover_codex_mcp_servers_of(
    binary: &Path,
    working_directory: &Path,
    run_env: &Env,
) -> Result<Vec<super::args::NamedServer>, String> {
    if !working_directory.is_absolute() {
        return Err(
            "Scoped Codex MCP discovery requires the absolute session working directory".into(),
        );
    }
    // A bare `codex` from the run's own PATH, as execFile resolves it.
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(["mcp", "list", "--json"])
        .current_dir(working_directory)
        .env_clear()
        .kill_on_drop(true);
    for k in [
        "PATH",
        "HOME",
        "CODEX_HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SystemRoot",
        "PATHEXT",
        "ComSpec",
        "TEMP",
        "TMP",
        "TMPDIR",
    ] {
        if let Some(v) = get(run_env, k) {
            cmd.env(k, v);
        }
    }
    let unscoped = || {
        "Cannot inspect effective Codex MCP configuration; refusing to launch an unscoped CLI run. Check codex mcp list --json in the session directory.".to_owned()
    };
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| unscoped())?
        .map_err(|_| unscoped())?;
    if !out.status.success() || out.stdout.len() > 4 * 1024 * 1024 {
        return Err(unscoped());
    }
    let configured: Value = serde_json::from_slice(&out.stdout).map_err(|_| unscoped())?;
    let invalid = || {
        "Invalid Codex MCP configuration listing; refusing to launch an unscoped CLI run".to_owned()
    };
    let list = configured.as_array().ok_or_else(invalid)?;
    list.iter()
        .map(|s| match s.get("name").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => Ok(super::args::NamedServer {
                name: name.to_owned(),
            }),
            _ => Err(invalid()),
        })
        .collect()
}

/// A CLI runs a prompt that starts with `/` as a command of its own: a chat
/// opened with `/model` made Claude Code switch to a model named after the
/// rest of the chat. Octipus's own commands never get here.
#[must_use]
pub fn not_a_command(prompt: String) -> String {
    if prompt.trim_start().starts_with('/') {
        format!("[User] {prompt}")
    } else {
        prompt
    }
}

/// `boundColdHistory`: the checkpoint, then the newest parts that fit
/// `budget` (UTF-16 units plus two per part), with a note on what was left out.
#[must_use]
pub fn bound_cold_history(parts: &[String], budget: usize) -> Vec<String> {
    let size = |p: &String| utf16_len(p) + 2;
    if parts.iter().map(size).sum::<usize>() <= budget {
        return parts.to_vec();
    }
    let head: Vec<String> = parts
        .first()
        .filter(|p| p.starts_with(CHECKPOINT_PREFIX))
        .cloned()
        .into_iter()
        .collect();
    let mut room = budget.saturating_sub(head.iter().map(size).sum());
    let mut kept = Vec::new();
    for p in parts[head.len()..].iter().rev() {
        if size(p) > room {
            break;
        }
        room -= size(p);
        kept.push(p.clone());
    }
    kept.reverse();
    let omitted = parts.len() - head.len() - kept.len();
    let note = format!(
        "[Octipus] {omitted} earlier message{} left out here to fit the model's context.",
        if omitted == 1 {
            " of this conversation is"
        } else {
            "s of this conversation are"
        }
    );
    head.into_iter()
        .chain(std::iter::once(note))
        .chain(kept)
        .collect()
}

/// `configuredCliEffort`.
#[must_use]
pub fn configured_cli_effort(settings: &CliSettings, adapter: &str) -> Option<String> {
    if let Some(e) = settings.effort.as_ref().filter(|e| !e.is_empty()) {
        return Some(e.clone());
    }
    let flag = if adapter == "Muse Code" {
        "--reasoning-effort"
    } else {
        "--effort"
    };
    let args = settings.extra_args.as_deref().unwrap_or_default();
    let (mut found, mut i) = (None, 0);
    while i < args.len() {
        if args[i] == flag {
            i += 1;
            found = args.get(i).cloned();
        } else if let Some(v) = args[i].strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            found = Some(v.to_owned());
        }
        i += 1;
    }
    found
}

/// `providerResetAt`: the reset time a quota message names.
#[must_use]
pub fn provider_reset_at(message: &str) -> Option<String> {
    static AT: LazyLock<regress::Regex> =
        LazyLock::new(|| js_regex(r"(?:try again at|resets?(?: at)?)\s+(.+?)(?:\n|$)"));
    let m = AT.find(message)?;
    let text = message[m.group(1)?].trim_end_matches(['.', '!']);
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|d| d.with_timezone(&chrono::Utc))
        .or_else(|| spoken_reset(text, &chrono::Local::now()))
        .map(iso)
}

/// The reset as the CLIs print it for people, in this machine's time:
/// `3:45pm`, `Mon 12:00am`, `Oct 27th, 2026 9:20 AM`. A named time zone is
/// not read, so its text gives no time rather than a wrong one.
fn spoken_reset<Z: chrono::TimeZone>(
    text: &str,
    now: &chrono::DateTime<Z>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::Datelike;
    static SPOKEN: LazyLock<regress::Regex> = LazyLock::new(|| {
        js_regex(
            r"^(?:(sun|mon|tue|wed|thu|fri|sat)[a-z]*,?\s+)?(?:(jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec)[a-z]*\s+(\d{1,2})(?:st|nd|rd|th)?,?\s+(?:(\d{4}),?\s+)?(?:at\s+)?)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)\s*$",
        )
    });
    let m = SPOKEN.find(text)?;
    let part = |i: usize| m.group(i).map(|r| text[r].to_lowercase());
    let index = |names: &str, name: &str| {
        names
            .split(' ')
            .position(|n| n == name)
            .and_then(|i| u32::try_from(i).ok())
    };
    let hour: u32 = part(5)?.parse().ok().filter(|h| (1..=12).contains(h))?;
    let hour = hour % 12 + if part(7)? == "pm" { 12 } else { 0 };
    let minute = part(6).map_or(Some(0), |t| t.parse().ok())?;
    let at = |day: chrono::NaiveDate| {
        now.timezone()
            .from_local_datetime(&day.and_hms_opt(hour, minute, 0)?)
            .earliest()
    };
    let today = now.date_naive();
    let found = if let (Some(month), Some(day)) = (part(2), part(3)) {
        let month = index("jan feb mar apr may jun jul aug sep oct nov dec", &month)? + 1;
        let day = day.parse().ok()?;
        let year = part(4).map_or(Some(today.year()), |y| y.parse().ok())?;
        let dated = |y| at(chrono::NaiveDate::from_ymd_opt(y, month, day)?);
        dated(year)
            .filter(|t| t > now || part(4).is_some())
            .or_else(|| dated(year + 1))
    } else {
        let weekday = part(1).and_then(|d| index("sun mon tue wed thu fri sat", &d));
        today
            .iter_days()
            .take(8)
            .filter(|d| weekday.is_none_or(|w| d.weekday().num_days_from_sunday() == w))
            .find_map(|d| at(d).filter(|t| t > now))
    }?;
    Some(found.with_timezone(&chrono::Utc))
}

fn iso(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The object without its undefined (null) members, as `JSON.stringify` writes it.
fn defined(map: &Map<String, Value>) -> Value {
    Value::Object(
        map.iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    )
}

fn now_iso() -> String {
    iso(chrono::Utc::now())
}

/// One conversation message (`AgentMessage`, as far as a CLI prompt needs it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    /// A person's steer: the id its root queue gave it, so a steer the CLI
    /// was never shown can be given back at the end of the turn (S8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The images a person's steer carries (S4 step 5), for a CLI that
    /// takes them in its live input (Claude Code). Not kept in a snapshot.
    #[serde(skip)]
    pub images: Vec<CliImage>,
}

impl Message {
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            id: None,
            role: "user".into(),
            content: content.into(),
            images: Vec::new(),
        }
    }
}

/// A registered tool, as fingerprinting sees it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default)]
    pub tool_id: Option<String>,
}

/// `get_cli_run_context`, which the worker always registers.
#[must_use]
pub fn cli_run_context_tool() -> ToolDef {
    ToolDef {
        name: "get_cli_run_context".into(),
        description: "Read the current Octipus plan, feedback and new user guidance. Check before further work and before your final answer.".into(),
        parameters: json!({ "type": "object", "properties": {} }),
        tool_id: None,
    }
}

/// The parameters `get_cli_run_context` had for Codex until 2026-12-29, when
/// Codex acknowledged context guidance by id. Root sessions recorded with
/// them stay resumable.
fn codex_ack_parameters() -> Value {
    json!({ "type": "object", "properties": {
        "acknowledgeGuidanceIds": { "type": "array", "items": { "type": "string" },
            "description": "IDs of owner guidance handled or explicitly reported as blocked." } } })
}

/// A transcript position (`{ id, createdAt }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cursor {
    pub id: String,
    pub created_at: String,
}

/// A transcript row the resumed vendor has not seen yet.
#[derive(Debug, Clone, Deserialize)]
pub struct ContextRow {
    pub id: String,
    pub role: String,
    /// `toContextMessage(row).content`.
    pub content: String,
}

/// `getCLISettings()`: the row's settings after session overrides, and whose
/// credentials it runs on.
#[derive(Debug, Clone, Default)]
pub struct ResolvedSettings {
    pub settings: CliSettings,
    /// The model row's name (`accountingModelName`).
    pub model_name: Option<String>,
    pub owner: Option<CredentialOwner>,
    /// `toolConfig.buildEnv(settings)` (z.ai / Kimi endpoints), in order.
    pub provider_env: Option<Map<String, Value>>,
}

/// The quota tracker's answer.
#[derive(Debug, Clone, Default)]
pub struct QuotaStatus {
    pub exhausted: bool,
    pub resets_at: Option<String>,
}

/// A provider-wide reset is governed by the last exhausted Codex window to
/// reset. Additional model buckets and expired windows cannot block a run.
fn codex_quota_reset(
    windows: &Map<String, Value>,
    now: chrono::DateTime<chrono::Utc>,
    require_confirmation: bool,
) -> Option<String> {
    ["codex/primary", "codex/secondary"]
        .into_iter()
        .filter_map(|key| {
            let window = windows.get(key)?;
            if require_confirmation && window["quotaReached"] != true {
                return None;
            }
            let full = window["usedPercent"].as_f64().is_some_and(|p| p >= 100.0);
            let reset = chrono::DateTime::parse_from_rfc3339(window["resetsAt"].as_str()?).ok()?;
            (full && reset > now).then_some(reset)
        })
        .max()
        .map(|reset| {
            reset
                .to_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
}

/// The services a CLI invocation reaches outside this crate.
pub trait WorkerHost: Send + Sync {
    /// `getCLISettings` (registry row, install/protection gates, session overrides).
    fn cli_settings(&self) -> BoxFuture<'_, Result<ResolvedSettings, String>>;
    /// `cliNativeToolsRefusal(octipusToolsOnly)`.
    fn native_tools_refusal(&self, _octipus_tools_only: bool) -> Option<String> {
        None
    }
    fn quota_status(&self, key: &str) -> BoxFuture<'_, Result<QuotaStatus, String>>;
    fn mark_exhausted(
        &self,
        key: &str,
        resets_at: Option<String>,
    ) -> BoxFuture<'_, Result<(), String>>;
    /// The plan-usage windows a run's CLI reported, for the status panel.
    fn record_plan_usage(&self, _key: &str, _windows: Vec<Value>) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    /// `checkSpend`: `Err(Some(message))` refuses the run; `Err(None)` is an
    /// unavailable check, which does not block.
    fn check_spend(&self) -> BoxFuture<'_, Result<(), Option<String>>> {
        Box::pin(async { Ok(()) })
    }
    /// The session's `context` (`None`: no such session).
    fn session_context(&self, session_id: &str) -> BoxFuture<'_, Result<Option<Value>, String>>;
    /// `saveCliSession` (`record`, generation-checked) or `dropCliSession` (`None`).
    fn set_cli_session(
        &self,
        session_id: &str,
        key: &str,
        record: Option<Value>,
    ) -> BoxFuture<'_, Result<(), String>>;
    /// `messageRepository.findContextMessages(session, clearedAt, after, generation)`.
    fn context_messages(
        &self,
        session_id: &str,
        cleared_at: Option<&str>,
        after: &Cursor,
        generation: &str,
    ) -> BoxFuture<'_, Result<Vec<ContextRow>, String>>;
    fn merge_agent_metadata(
        &self,
        agent_id: &str,
        patch: Value,
    ) -> BoxFuture<'_, Result<(), String>>;
    /// `recordProviderUsage(…, 'cli', { model, usage }, incomplete)`.
    fn record_usage(&self, record: Value, incomplete: bool) -> BoxFuture<'_, ()>;
    /// `redactAgentDiagnostics` over the failure channels.
    fn redact(
        &self,
        stderr: String,
        run_error: Option<String>,
    ) -> BoxFuture<'_, Result<(String, Option<String>), String>>;
    /// `nativeCliEnvironment` (skipped for `octipusToolsOnly` and space runs)
    /// then `environmentCredentialOptions`: the final environment and the
    /// credential values to mask.
    fn runtime_env(
        &self,
        env: Env,
        skip_native: bool,
    ) -> BoxFuture<'_, Result<(Env, Vec<String>), String>>;
    /// `personalBuildCaches()`: writable paths and their environment.
    ///
    /// # Errors
    /// A cache directory is unsafe or cannot be created.
    fn build_caches(&self) -> Result<Option<(Vec<String>, Env)>, String> {
        Ok(None)
    }
    /// `configuredCliBinary`.
    fn cli_binary(&self, binary: &str) -> String {
        binary.to_owned()
    }
    /// The version of the configured Antigravity executable, when known.
    fn antigravity_version(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
    /// `codexRuntimeInfo(env, cwd)`: `{ model?, effort?, contextWindow? }`.
    fn codex_runtime_info(&self, _env: &Env, _cwd: &Path) -> BoxFuture<'_, Value> {
        Box::pin(async { json!({}) })
    }
    /// `answerCliPermissionRequest`; `None` refuses every request.
    fn permission(&self) -> Option<PermissionFn>;
    /// `observeFlow(sessionId, { toolId, action, args })`.
    fn observe_flow(&self, _tool_id: &str, _action: &str, _args: Option<&Value>) {}
    /// `AgentService.sendStatusUpdate(text, context, 'commentary', …, generation)`.
    fn commentary(&self, text: String, generation: String) -> BoxFuture<'_, ()>;
    /// `writePromptDump(fileName, body)`.
    fn prompt_dump(&self, _file_name: &str, _body: &str) {}
    /// An agent event (`emit(type, data)`).
    fn emit(&self, kind: &str, data: Value);
    /// The CLI is about to have these steers (their root queue ids):
    /// written to its input or shown in its context. It may read them then,
    /// so a Stop & send never takes them back (S4 step 4). Returns those it
    /// must not have: the steer a Stop & send holds back, which the root
    /// has back, so the worker drops it. Called under the worker's lock: it
    /// must not call back into the worker.
    fn hand_steers(&self, _ids: &[String]) -> Vec<String> {
        Vec::new()
    }
}

/// The worker's way to its host's [`WorkerHost::hand_steers`].
#[derive(Default, Clone)]
struct Hand(Option<Arc<dyn WorkerHost>>);

impl std::fmt::Debug for Hand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hand")
    }
}

/// The fixed part of a worker.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // AgentContext flags
pub struct WorkerSetup {
    pub agent_id: String,
    pub session_id: String,
    pub model: String,
    pub role: String,
    pub root: bool,
    /// A child's `metadata.resumeKey`.
    pub resume_key: Option<String>,
    /// The session is a room (`isRoomSession`): never resumed.
    pub room: bool,
    /// `context.space`, resolved by the caller (`openSpaceToolHome`'s
    /// token, role and member): each invocation runs in a fresh tool home.
    pub space: Option<SpaceRun>,
    /// The steering-interrupt acknowledgement timeout ([`INTERRUPT_ACK`]).
    pub interrupt_ack: Duration,
    pub max_iterations: u32,
    pub max_token_budget: u64,
    pub timeout_ms: u64,
    pub context_window_size: u64,
    /// `WorkspaceFS.forSession(session).root`, absolute.
    pub workspace_cwd: PathBuf,
    /// A dev-mode `projectPath` (`isBorrowedProjectDir`): missing means gone.
    pub borrowed_project: bool,
    /// `worktreeCwdOverride`, already validated.
    pub worktree_cwd: Option<PathBuf>,
    /// The turn's image attachments, loaded.
    pub images: Vec<CliImage>,
    /// The run-scoped bridge (`this.connection`), when it started.
    pub connection: Option<CliConnection>,
    /// `agent.promptDumps !== false && !contentStorageOff`.
    pub prompt_dumps: bool,
    /// `agent.cliShellGuard !== false`.
    pub shell_guard: bool,
    /// How the bridge server starts (`octipus-mcp`).
    pub mcp: McpLaunch,
    /// The shell guard's hook command (`"<octipus>" cli-shell-guard`).
    pub shell_guard_hook: Option<String>,
    /// The bridge's tool names (`bridge.toolNames()`): a Muse run's toolset.
    pub bridge_tool_names: Vec<String>,
    /// `os.tmpdir()` and the home the adapters write under.
    pub tmp_dir: PathBuf,
    pub home: PathBuf,
    /// `workspace.rootPath` (personal CLI homes).
    pub workspace_root: PathBuf,
    /// The server's environment.
    pub process_env: Env,
}

/// The conversation state the caller assembles (`run()` / `addUserMessage`).
#[derive(Debug, Clone, Default)]
pub struct TurnState {
    pub messages: Vec<Message>,
    pub system_messages: Vec<String>,
    /// Where this run's own messages start.
    pub turn_start: usize,
    pub user_cursor: Option<Cursor>,
    pub generation: String,
    pub cleared_at: Option<String>,
}

/// How an invocation failed.
#[derive(Debug, Clone, PartialEq)]
pub enum CliErrorKind {
    Plain,
    /// `BudgetExceededError`.
    Budget {
        used: u64,
        cap: u64,
    },
    /// `ClassifiedError(QUOTA_EXHAUSTED)`.
    Quota {
        provider: String,
        resets_at: Option<String>,
    },
    /// `SpendBudgetExceededError`.
    Spend,
}

/// A failed invocation: the message, its kind and `cliDiagnostics`.
#[derive(Debug, Clone, PartialEq)]
pub struct CliError {
    pub message: String,
    pub kind: CliErrorKind,
    pub diagnostics: Option<Value>,
}

impl CliError {
    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: CliErrorKind::Plain,
            diagnostics: None,
        }
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `{ requestId, acknowledged, cancellationReported }`.
#[derive(Debug, Clone)]
struct Interrupt {
    request_id: String,
    acknowledged: bool,
    cancellation_reported: bool,
}

/// What the run's timer is for, once Claude takes live input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alarm {
    /// [`TOOL_GRACE`] is over: a queued message goes out now.
    Submit,
    /// [`TOOL_GRACE`] is over: a parent's message is still unread behind a tool.
    MoveTools,
    /// Nothing more to wait for: the input closes.
    Close,
}

/// Whether `version` (`2.1.358`) is at least `min`.
fn at_least(version: &str, min: [u32; 3]) -> bool {
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|p| p.parse().unwrap_or(0));
    [(); 3].map(|()| parts.next().unwrap_or(0)) >= min
}

/// Worker state shared between the run loop and [`CliWorker::steer`]/[`CliWorker::stop`].
#[derive(Debug, Default)]
#[allow(clippy::struct_excessive_bools)] // the worker's flags
struct Shared {
    turn: TurnState,
    max_iterations: u32,
    iteration: u32,
    total_tokens: u64,
    billable: u64,
    aborted: bool,
    budget_exceeded: bool,
    abort_reason: Option<String>,
    run_error: Option<String>,
    terminal_emitted: bool,
    accepting_steering: bool,
    steering_queue: Vec<Message>,
    /// The ids of steers the CLI was shown (a tool response, live input):
    /// never given back, even if they are queued again (S8).
    shown: HashSet<String>,
    /// Asks the host which steers may reach the CLI.
    hand: Hand,
    live_guidance: Vec<(String, Vec<Message>)>,
    /// The CLI takes messages into the running turn (Codex over its
    /// app-server, an ACP agent): no interrupt, no waiting for a tool boundary.
    native_steering: bool,
    accepts_live_guidance: bool,
    live_turn_active: bool,
    live_results_pending: u32,
    live_tools: HashSet<String>,
    seen_live_tools: HashSet<String>,
    interrupt: Option<Interrupt>,
    interrupt_ack: Duration,
    /// This Claude Code reads a message during a turn without an interrupt.
    live_input: bool,
    /// Messages come from a person (a root run), not from a parent agent.
    from_person: bool,
    /// Permission requests Claude waits on. An urgent message would withdraw them.
    open_permissions: u32,
    alarm: Option<Alarm>,
    /// The tools Claude was already asked to move to the background.
    asked_to_move: HashSet<String>,
    /// Background work of this run, and the part a message moved there.
    background: HashSet<String>,
    moved: HashSet<String>,
    wake_pending: bool,
    process_running: bool,
    control: Option<mpsc::UnboundedSender<Control>>,
    metadata: Map<String, Value>,
    diagnostics: Option<Map<String, Value>>,
    counters: Option<Value>,
    /// Earlier invocations' parser counters (`pastParserCounters`).
    past_counters: Option<Value>,
    /// Octipus tool calls in flight over the bridge (`activeBridgeCalls`).
    active_bridge_calls: u32,
    /// Live guidance an Octipus tool response has gone back past (`liveGuidancePassed`).
    live_passed: HashSet<String>,
    /// Events collected under the lock, emitted after it is released.
    outbox: Vec<(&'static str, Value)>,
}

impl Shared {
    fn emit(&mut self, kind: &'static str, data: Value) {
        self.outbox.push((kind, data));
    }

    /// `wakeForGuidance`.
    fn wake(&mut self, io: &mut RunIo) {
        if !self.accepts_live_guidance
            || !io.stdin_open()
            || self.aborted
            || self.steering_queue.is_empty()
        {
            return;
        }
        if self.native_steering {
            self.submit(io);
            return;
        }
        if self.live_input && self.interrupt.is_none() {
            self.wake_live(io);
            return;
        }
        if self.active_bridge_calls > 0
            || !self.live_tools.is_empty()
            || self.interrupt.is_some()
            || !self.live_guidance.is_empty()
            || self.live_results_pending > 1
        {
            return;
        }
        if !self.live_turn_active {
            self.submit(io);
            return;
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        self.interrupt = Some(Interrupt {
            request_id: request_id.clone(),
            acknowledged: false,
            cancellation_reported: false,
        });
        // Claude's streaming control protocol: never kills the process or a running tool.
        io.write(stringify(&json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "interrupt" } })) + "\n");
        self.emit(
            "thought",
            json!({ "type": "steering_wakeup", "delivery": "CLI interrupt at tool boundary" }),
        );
        io.set_timer(Some(self.interrupt_ack));
    }

    /// Hands the queue to a Claude Code that takes live input. A person's
    /// message is urgent: Claude moves its running work to the background and
    /// reads it at once. That ends an unanswered permission request, so the
    /// message waits for the answer. A parent agent's message is an ordinary
    /// one, read when the running tools end or move to the background.
    fn wake_live(&mut self, io: &mut RunIo) {
        if !self.from_person {
            self.submit(io);
            return;
        }
        if self.open_permissions > 0 {
            return;
        }
        if self.live_tools.is_empty() {
            self.submit(io);
        } else if self.alarm != Some(Alarm::Submit) {
            self.set_alarm(Alarm::Submit, TOOL_GRACE, io);
        }
    }

    /// A parent's message is unread behind a tool, which may also have started
    /// after it was sent: that tool gets [`TOOL_GRACE`], and one request to move.
    fn watch_unread(&mut self, io: &mut RunIo) {
        if self.live_input
            && !self.from_person
            && !self.live_guidance.is_empty()
            && self.alarm.is_none()
            && !self.live_tools.is_subset(&self.asked_to_move)
        {
            self.set_alarm(Alarm::MoveTools, TOOL_GRACE, io);
        }
    }

    fn set_alarm(&mut self, alarm: Alarm, after: Duration, io: &mut RunIo) {
        self.alarm = Some(alarm);
        io.set_timer(Some(after));
    }

    fn clear_alarm(&mut self, io: &mut RunIo) {
        if self.alarm.take().is_some() {
            io.set_timer(None);
        }
    }

    fn close_input(&mut self, io: &mut RunIo) {
        self.accepts_live_guidance = false;
        io.end_stdin();
    }

    fn on_alarm(&mut self, alarm: Alarm, io: &mut RunIo) {
        match alarm {
            Alarm::Submit if self.open_permissions == 0 => self.submit(io),
            // The answer to the permission request wakes the queue again.
            Alarm::Submit => {}
            Alarm::MoveTools => {
                if !self.live_guidance.is_empty() && !self.live_tools.is_empty() {
                    self.asked_to_move.clone_from(&self.live_tools);
                    let id = uuid::Uuid::new_v4().to_string();
                    io.write(stringify(&json!({ "type": "control_request", "request_id": id, "request": { "subtype": "background_tasks" } })) + "\n");
                }
            }
            Alarm::Close => {
                if !self.live_turn_active && self.live_guidance.is_empty() {
                    self.close_input(io);
                }
            }
        }
    }

    /// What live input needs to know from Claude's events.
    fn observe(&mut self, kind: Option<&str>, event: &Value, io: &mut RunIo) {
        match kind {
            Some("system") => self.on_claude_system(event, io),
            Some("control_request") => self.open_permissions += 1,
            Some("assistant") => self.turn_runs(io),
            _ => {}
        }
    }

    /// `system` events of a Claude Code: its version, a turn's start and the
    /// list of its background work.
    fn on_claude_system(&mut self, event: &Value, io: &mut RunIo) {
        match event.get("subtype").and_then(Value::as_str) {
            Some("init") => {
                self.live_input = event
                    .get("claude_code_version")
                    .and_then(Value::as_str)
                    .is_some_and(|v| at_least(v, CLAUDE_LIVE_INPUT));
                self.turn_runs(io);
            }
            Some("background_tasks_changed") => {
                let now: HashSet<String> = event
                    .get("tasks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t.get("task_id")?.as_str().map(str::to_owned))
                    .collect();
                // While a message is unread Claude starts nothing new: what
                // appears now made room for it.
                if !self.live_guidance.is_empty() {
                    self.moved.extend(now.difference(&self.background).cloned());
                }
                let had = !self.moved.is_empty();
                self.moved.retain(|t| now.contains(t));
                self.background = now;
                if had && self.moved.is_empty() && self.alarm == Some(Alarm::Close) {
                    self.set_alarm(Alarm::Close, MOVED_WORK_REPORT, io);
                }
            }
            _ => {}
        }
    }

    /// Claude works on a turn, also one it started for finished background work.
    fn turn_runs(&mut self, io: &mut RunIo) {
        if !self.live_input {
            return;
        }
        self.live_turn_active = true;
        if self.alarm == Some(Alarm::Close) {
            self.clear_alarm(io);
        }
    }

    /// A turn ended and no message waits: the input closes, unless work that a
    /// message moved to the background still runs. The next message must not
    /// have to wait for that.
    fn turn_over(&mut self, io: &mut RunIo) {
        if self.moved.is_empty() {
            self.close_input(io);
        } else {
            self.set_alarm(Alarm::Close, MOVED_WORK_WAIT, io);
        }
    }

    /// `failUnacknowledgedCancellation`.
    fn fail_unacknowledged(&mut self, reason: &str, io: Option<&mut RunIo>) -> bool {
        if !self
            .interrupt
            .as_ref()
            .is_some_and(|i| i.cancellation_reported && !i.acknowledged)
        {
            return false;
        }
        self.run_error.get_or_insert_with(|| {
            format!(
                "Claude Code failed during execution: {reason}; queued steering was not delivered"
            )
        });
        self.accepts_live_guidance = false;
        if let Some(io) = io {
            io.end_stdin();
        }
        true
    }

    /// `finishSteeringInterrupt`.
    fn finish_interrupt(&mut self, io: &mut RunIo) {
        if !self.interrupt.as_ref().is_some_and(|i| i.acknowledged) || self.live_turn_active {
            return;
        }
        io.set_timer(None);
        self.interrupt = None;
        self.submit(io);
    }

    /// `submitLiveGuidance`: one user turn per queued batch.
    fn submit(&mut self, io: &mut RunIo) {
        if !self.accepts_live_guidance
            || !io.stdin_open()
            || self.aborted
            || self.steering_queue.is_empty()
        {
            return;
        }
        // Known as handed before the write: a Stop & send then stops nothing.
        let guidance = self.take_handable();
        if guidance.is_empty() {
            return;
        }
        self.shown
            .extend(guidance.iter().filter_map(|m| m.id.clone()));
        let uuid = uuid::Uuid::new_v4().to_string();
        let content: Vec<&str> = guidance.iter().map(|m| m.content.as_str()).collect();
        if self.native_steering {
            io.steer(uuid.clone(), content.join("\n\n"));
            let count = guidance.len();
            self.live_guidance.push((uuid.clone(), guidance));
            self.emit("thought", json!({ "type": "steering_submitted", "delivery": "running turn", "id": uuid, "count": count }));
            return;
        }
        // ponytail: Node restores the batch when the pipe write fails; here a
        // failed write ends the run and the close path returns unacknowledged
        // guidance to the queue, which is where restore would put it.
        let text = content.join("\n\n");
        // A steer's images go with its text (S4 step 5).
        let images: Vec<Value> = guidance
            .iter()
            .flat_map(|m| &m.images)
            .map(|i| json!({ "type": "image", "source": { "type": "base64", "media_type": i.mime_type, "data": i.data } }))
            .collect();
        let body = if images.is_empty() {
            json!(text)
        } else {
            let mut blocks = vec![json!({ "type": "text", "text": text })];
            blocks.extend(images);
            Value::Array(blocks)
        };
        let mut frame =
            json!({ "type": "user", "uuid": uuid, "message": { "role": "user", "content": body } });
        if self.live_input {
            self.clear_alarm(io);
            if self.from_person {
                frame["priority"] = json!("now");
                frame["origin"] = json!({ "kind": "human" });
            }
        }
        io.write(stringify(&frame) + "\n");
        let count = guidance.len();
        self.live_guidance.push((uuid.clone(), guidance));
        self.live_results_pending += 1;
        self.live_turn_active = true;
        self.emit("thought", json!({ "type": "steering_submitted", "delivery": "CLI input stream", "id": uuid, "count": count }));
    }

    /// Ask the host about the queued steers (S4 step 4): the ones it holds
    /// back are its again and leave this queue, so nothing waits here that
    /// the CLI may not have; the others it now knows the CLI has.
    fn hand_over_queue(&mut self) {
        let ids: Vec<String> = self
            .steering_queue
            .iter()
            .filter_map(|m| m.id.clone())
            .collect();
        let held: HashSet<String> = match &self.hand.0 {
            Some(host) if !ids.is_empty() => host.hand_steers(&ids).into_iter().collect(),
            _ => return,
        };
        if !held.is_empty() {
            self.steering_queue
                .retain(|m| !m.id.as_ref().is_some_and(|id| held.contains(id)));
        }
    }

    /// Take the queued guidance the CLI may have now.
    fn take_handable(&mut self) -> Vec<Message> {
        self.hand_over_queue();
        std::mem::take(&mut self.steering_queue)
    }

    /// `stop()` from inside the run (turn limit, budget).
    fn stop_inside(&mut self, io: &mut RunIo) {
        self.aborted = true;
        io.stop("CLI agent stopped".into());
    }
}

/// `invocationUsage`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    input_tokens: i64,
    output_tokens: i64,
    total_tokens: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_creation_tokens: Option<i64>,
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimated: Option<bool>,
}

fn billable(input: i64, cache_read: i64, output: i64) -> u64 {
    u64::try_from((input - cache_read).max(0) + output).unwrap_or(0)
}

fn int(v: Option<&Value>) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)] // token counts
    v.and_then(Value::as_f64).map(|f| f as i64)
}

/// Sequential side effects of one invocation (Node's promise chains).
struct Effects(
    mpsc::UnboundedSender<BoxFuture<'static, ()>>,
    tokio::task::JoinHandle<()>,
);

impl Effects {
    fn new() -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<BoxFuture<'static, ()>>();
        let task = tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                f.await;
            }
        });
        Self(tx, task)
    }

    fn push(&self, f: BoxFuture<'static, ()>) {
        let _ = self.0.send(f);
    }

    async fn settle(self) {
        drop(self.0);
        let _ = self.1.await;
    }
}

/// Per-invocation state the hooks own.
#[allow(clippy::struct_excessive_bools)] // executeCLI's closure state
struct Invocation {
    shared: Arc<Mutex<Shared>>,
    host: Arc<dyn WorkerHost>,
    setup: Arc<WorkerSetup>,
    tool: &'static CliTool,
    keep_stdin_open: bool,
    /// The CLI takes messages while a turn runs (Codex over its app-server,
    /// an ACP agent).
    native_steering: bool,
    usage: Usage,
    captured_vendor_id: Option<String>,
    vendor_session_started: bool,
    vendor_replied: bool,
    resume: Option<Resume>,
    /// Codex runs: the run's environment, for the thread's context reader.
    codex_env: Option<Env>,
    /// `contextReader`: Codex's live context telemetry.
    context_reader: Option<CodexContextReader>,
    previously_acknowledged: Option<Cursor>,
    store: Option<StoreKey>,
    fingerprint: String,
    model_name: Option<String>,
    owner_id: Option<String>,
    credential_scope: Option<String>,
    start_iteration: u32,
    session_writes: Effects,
    context_writes: Effects,
    commentary: Effects,
    cli_run: Map<String, Value>,
    /// The vendor's last reported subscription allowance (Muse Code).
    allowance: Option<Value>,
    /// The latest report of each plan-usage window, by its `window` key.
    plan_usage: Map<String, Value>,
}

#[derive(Clone)]
struct StoreKey {
    key: String,
    root: bool,
}

impl StoreKey {
    /// `ownsStoreKey()`: a child's late save never overwrites a new holder's.
    fn owned(&self, session_id: &str, agent_id: &str) -> bool {
        self.root || cli_session_holder(session_id, &self.key).is_none_or(|h| h == agent_id)
    }
}

impl Invocation {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn flush(&self) {
        let out = std::mem::take(&mut self.lock().outbox);
        for (kind, data) in out {
            self.host.emit(kind, data);
        }
    }

    fn record(&self, id: &str, generation: &str, acknowledged: Option<&Cursor>) -> Value {
        let mut rec = json!({ "id": id, "fingerprint": self.fingerprint, "lastUsedAt": now_iso(),
            "generation": generation, "ownerAgentId": self.setup.agent_id });
        if let Some(a) = acknowledged {
            rec["acknowledged"] = json!(a);
        }
        if let Some(m) = &self.model_name {
            rec["modelName"] = json!(m);
        }
        if let Some(o) = &self.owner_id {
            rec["credentialOwner"] = json!(o);
        }
        if let Some(scope) = &self.credential_scope {
            rec["credentialScope"] = json!(scope);
        }
        rec
    }

    /// `recordSession`: an early write, queued behind the run's earlier ones.
    fn record_session(&self, id: &str, acknowledged: Option<&Cursor>) {
        let Some(store) = self
            .store
            .clone()
            .filter(|s| s.owned(&self.setup.session_id, &self.setup.agent_id))
        else {
            return;
        };
        let generation = self.lock().turn.generation.clone();
        let rec = self.record(id, &generation, acknowledged);
        let (host, session) = (self.host.clone(), self.setup.session_id.clone());
        self.session_writes.push(Box::pin(async move {
            if let Err(err) = host.set_cli_session(&session, &store.key, Some(rec)).await {
                tracing::warn!(%err, "Failed to store CLI session id");
            }
        }));
    }

    /// `observeContext`.
    fn observe_context(&mut self, observation: &Map<String, Value>) {
        let shared = self.shared.clone();
        let mut sh = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = sh
            .metadata
            .get("cliContext")
            .and_then(Value::as_object)
            .cloned();
        if let Some(p) = &previous
            && observation
                .iter()
                .all(|(k, v)| !v.is_object() && !v.is_array() && p.get(k) == Some(v))
        {
            return;
        }
        let mut ctx = previous.clone().unwrap_or_default();
        for (k, v) in observation {
            ctx.insert(k.clone(), v.clone());
        }
        let at = observation.get("at").cloned().unwrap_or_else(|| {
            if observation.contains_key("usedTokens") {
                json!(now_iso())
            } else {
                previous
                    .as_ref()
                    .and_then(|p| p.get("at").cloned())
                    .unwrap_or_else(|| json!(now_iso()))
            }
        });
        ctx.insert("at".into(), at);
        if let Some(m) = observation
            .get("model")
            .filter(|m| m.as_str().is_some_and(|s| !s.is_empty()))
        {
            self.cli_run.insert("model".into(), m.clone());
        }
        if let Some(e) = observation
            .get("effort")
            .filter(|e| e.as_str().is_some_and(|s| !s.is_empty()))
        {
            self.cli_run.insert("effort".into(), e.clone());
        }
        sh.metadata
            .insert("cliContext".into(), Value::Object(ctx.clone()));
        sh.metadata.insert("cliRun".into(), defined(&self.cli_run));
        drop(sh);
        let (host, agent) = (self.host.clone(), self.setup.agent_id.clone());
        let patch = json!({ "cliContext": ctx, "cliRun": defined(&self.cli_run) });
        self.context_writes.push(Box::pin(async move {
            if let Err(err) = host.merge_agent_metadata(&agent, patch).await {
                tracing::warn!(%err, "CLI context observation could not be saved");
            }
        }));
    }

    /// `refreshCliContext()`.
    fn refresh_context(&mut self) {
        if let Some(reading) = self
            .context_reader
            .as_mut()
            .and_then(CodexContextReader::read)
        {
            self.observe_context(&reading);
        }
    }

    fn turn_limit(sh: &mut Shared, io: &mut RunIo) {
        if sh.iteration > sh.max_iterations {
            sh.abort_reason = Some("CLI agent exceeded its turn limit".into());
            sh.stop_inside(io);
        }
    }

    #[allow(clippy::too_many_lines)] // one callback table, as the parser's options
    fn on_signal(&mut self, signal: CliSignal, io: &mut RunIo) {
        match signal {
            CliSignal::Emit { kind, data } => {
                if kind == "thought"
                    && let Some(stats) = data
                        .get("stats")
                        .filter(|s| s.get("totalTokens").is_some_and(|t| !t.is_null()))
                {
                    let messages_usage = matches!(
                        self.tool.model_provider,
                        "anthropic" | "zai" | "moonshot" | "grok"
                    );
                    let aggregate =
                        messages_usage || matches!(self.tool.adapter, "Antigravity" | "Copilot");
                    let n = |k: &str| int(stats.get(k)).unwrap_or(0);
                    let input = n("inputTokens")
                        + if messages_usage {
                            n("cacheRead") + n("cacheCreation")
                        } else {
                            0
                        };
                    let prev = if aggregate {
                        Usage::default()
                    } else {
                        self.usage.clone()
                    };
                    let total = n("totalTokens");
                    self.usage = Usage {
                        input_tokens: prev.input_tokens + input,
                        output_tokens: prev.output_tokens + n("outputTokens"),
                        total_tokens: prev.total_tokens + total,
                        cache_read_tokens: Some(
                            prev.cache_read_tokens.unwrap_or(0) + n("cacheRead"),
                        ),
                        cache_creation_tokens: int(stats.get("cacheCreation")),
                        available: stats
                            .get("usageAvailable")
                            .and_then(Value::as_bool)
                            .unwrap_or(total > 0),
                        estimated: None,
                    };
                }
                if kind == "action"
                    && data.get("type").and_then(Value::as_str) == Some("cli_tool_use")
                    && let Some(name) = data
                        .get("toolName")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                    && !matches(&BRIDGED_TOOL, name)
                {
                    self.host
                        .observe_flow(&format!("cli-native:{name}"), name, data.get("args"));
                }
                self.lock().emit(kind, data);
            }
            CliSignal::Context(observation) => {
                if let Value::Object(o) = observation {
                    self.observe_context(&o);
                }
            }
            CliSignal::Commentary(text) => {
                let (aborted, generation) = {
                    let sh = self.lock();
                    (sh.aborted, sh.turn.generation.clone())
                };
                if !self.setup.root || aborted {
                    return;
                }
                let host = self.host.clone();
                self.commentary.push(Box::pin(
                    async move { host.commentary(text, generation).await },
                ));
            }
            CliSignal::Turn => {
                let mut sh = self.lock();
                sh.iteration += 1;
                Self::turn_limit(&mut sh, io);
                let iteration = sh.iteration;
                sh.emit(
                    "thought",
                    json!({ "type": "iteration_update", "iteration": iteration }),
                );
            }
            CliSignal::TurnCount(turns) => {
                let mut sh = self.lock();
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // num_turns
                let total = self.start_iteration + turns.as_f64().unwrap_or(0.0).max(0.0) as u32;
                if total > sh.iteration {
                    sh.iteration = total;
                    Self::turn_limit(&mut sh, io);
                    sh.emit(
                        "thought",
                        json!({ "type": "iteration_update", "iteration": total }),
                    );
                }
            }
            CliSignal::TokenUsage(t) => {
                let n = |k: &str| int(t.get(k)).unwrap_or(0);
                if matches!(self.tool.adapter, "Antigravity" | "Copilot") {
                    self.usage = Usage {
                        input_tokens: self.usage.input_tokens + n("input"),
                        output_tokens: self.usage.output_tokens + n("output"),
                        total_tokens: self.usage.total_tokens + n("total"),
                        cache_read_tokens: Some(
                            self.usage.cache_read_tokens.unwrap_or(0) + n("cacheRead"),
                        ),
                        cache_creation_tokens: None,
                        available: true,
                        estimated: None,
                    };
                }
                let mut sh = self.lock();
                sh.total_tokens += u64::try_from(n("total")).unwrap_or(0);
                // Cache reads excluded: a resumed session replaying its context must not look expensive.
                sh.billable += billable(n("input"), n("cacheRead"), n("output"));
                let cap = self.setup.max_token_budget;
                if !sh.budget_exceeded && cap > 0 && sh.billable >= cap {
                    sh.budget_exceeded = true;
                    tracing::warn!(
                        used = sh.billable,
                        cap,
                        "CLI sub-agent exceeded token budget — killing subprocess"
                    );
                    sh.stop_inside(io);
                }
            }
            CliSignal::RunError(reason) => {
                self.lock().run_error.get_or_insert(reason);
            }
            CliSignal::SessionInit => self.vendor_session_started = true,
            CliSignal::VendorSession(id) => {
                let id = id
                    .map(|v| v.as_str().map_or_else(|| stringify(&v), str::to_owned))
                    .unwrap_or_default();
                if let Some(env) = &self.codex_env {
                    self.context_reader = Some(CodexContextReader::new(&id, env));
                    self.refresh_context();
                }
                self.captured_vendor_id = Some(id.clone()).filter(|i| !i.is_empty());
                let ack = self.previously_acknowledged.clone();
                self.record_session(&id, ack.as_ref());
            }
            CliSignal::Allowance(a) => self.allowance = Some(a),
            CliSignal::PlanUsage(windows) => {
                for window in windows {
                    if let Some(key) = window["window"].as_str() {
                        self.plan_usage.insert(key.to_owned(), window);
                    }
                }
            }
            CliSignal::VendorReply => {
                if self.vendor_replied {
                    return;
                }
                self.vendor_replied = true;
                let id = self
                    .captured_vendor_id
                    .clone()
                    .or_else(|| self.resume.as_ref().map(|r| r.id.clone()))
                    .filter(|i| !i.is_empty());
                if let Some(id) = id {
                    let ack = self
                        .lock()
                        .turn
                        .user_cursor
                        .clone()
                        .or_else(|| self.previously_acknowledged.clone());
                    self.record_session(&id, ack.as_ref());
                }
            }
            CliSignal::ToolCall => {}
        }
    }
}

impl RunHooks for Invocation {
    fn spawned(&mut self, io: &mut RunIo) {
        {
            let mut sh = self.lock();
            sh.process_running = true;
            sh.accepts_live_guidance = self.keep_stdin_open || self.native_steering;
            sh.native_steering = self.native_steering;
            sh.live_tools.clear();
            sh.seen_live_tools.clear();
            sh.live_turn_active = true;
            sh.live_results_pending = 1;
            sh.live_input = false;
            sh.open_permissions = 0;
            sh.alarm = None;
            sh.asked_to_move.clear();
            sh.background.clear();
            sh.moved.clear();
            sh.wake(io);
        }
        self.flush();
    }

    fn before_parse(&mut self, event: &Value, io: &mut RunIo) -> Before {
        if self.native_steering && event["type"] == STEER_READ {
            let mut sh = self.lock();
            if let Some(at) = sh
                .live_guidance
                .iter()
                .position(|(u, _)| event["id"] == **u)
            {
                let (id, guidance) = sh.live_guidance.remove(at);
                sh.turn.messages.extend(guidance);
                sh.emit("thought", json!({ "type": "steering_delivered", "delivery": format!("{} read the message", self.tool.name.trim_end_matches(" CLI")), "id": id }));
            }
            drop(sh);
            self.flush();
            return Before::Skip;
        }
        if !self.keep_stdin_open {
            return Before::Parse;
        }
        let kind = event.get("type").and_then(Value::as_str);
        let mut sh = self.lock();
        let mut out = Before::Parse;
        sh.observe(kind, event, io);
        if kind == Some("control_response")
            && let Some(interrupt) = sh.interrupt.clone()
            && event
                .get("response")
                .and_then(|r| r.get("request_id"))
                .and_then(Value::as_str)
                == Some(interrupt.request_id.as_str())
        {
            if event
                .get("response")
                .and_then(|r| r.get("subtype"))
                .and_then(Value::as_str)
                == Some("success")
            {
                if let Some(i) = sh.interrupt.as_mut() {
                    i.acknowledged = true;
                }
                sh.finish_interrupt(io);
            } else {
                let failed = sh.fail_unacknowledged("interrupt was rejected", Some(io));
                io.set_timer(None);
                sh.interrupt = None;
                if !failed {
                    sh.submit(io);
                }
            }
            drop(sh);
            self.flush();
            return Before::Skip;
        }
        if kind == Some("assistant") {
            // The whole parallel batch first, so one finished tool cannot interrupt its sibling.
            let content = event
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array);
            for block in content.into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(id) = block
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|i| !i.is_empty())
                    && sh.seen_live_tools.insert(id.to_owned())
                {
                    sh.live_tools.insert(id.to_owned());
                }
            }
        }
        if kind == Some("user")
            && let Some(uuid) = event.get("uuid").and_then(Value::as_str)
            && let Some(at) = sh.live_guidance.iter().position(|(u, _)| u == uuid)
        {
            let (_, guidance) = sh.live_guidance.remove(at);
            sh.turn.messages.extend(guidance);
            sh.emit("thought", json!({ "type": "steering_delivered", "delivery": "CLI acknowledged input", "id": uuid }));
            sh.wake_pending = true;
        }
        if kind == Some("result")
            && sh.interrupt.is_some()
            && event.get("subtype").and_then(Value::as_str) == Some("error_during_execution")
        {
            // Known issue #31: the interrupt is ours and still outstanding, so
            // this result is its cancellation whatever the vendor's diagnostic
            // says (`stop_reason=null`, `tool_use`, none). An interrupt that is
            // never acknowledged still fails through the ack timeout.
            if let Some(i) = sh.interrupt.as_mut() {
                i.cancellation_reported = true;
            }
            let mut replaced = event.clone();
            replaced["subtype"] = json!("success");
            replaced["is_error"] = json!(false);
            out = Before::Replace(replaced);
        }
        drop(sh);
        self.flush();
        out
    }

    fn after_parse(&mut self, event: &Value, io: &mut RunIo) {
        if self.native_steering {
            let codex = matches!(
                event["type"].as_str(),
                Some("turn.completed" | "turn.failed")
            );
            if codex || event["event"] == "result" {
                let mut sh = self.lock();
                if sh.run_error.is_none() && !sh.steering_queue.is_empty() {
                    sh.submit(io);
                } else if sh.run_error.is_some() || sh.live_guidance.is_empty() {
                    sh.accepts_live_guidance = false;
                    io.end_stdin();
                }
                // Otherwise the next turn has started with what was unread.
                drop(sh);
                self.flush();
            }
            return;
        }
        if !self.keep_stdin_open {
            return;
        }
        let kind = event.get("type").and_then(Value::as_str);
        let mut sh = self.lock();
        if kind == Some("result") {
            sh.live_results_pending = sh.live_results_pending.saturating_sub(1);
            // With live input one turn may answer several messages, so what
            // is still unread says whether another turn follows.
            sh.live_turn_active = if sh.live_input {
                !sh.live_guidance.is_empty()
            } else {
                sh.live_results_pending > 0
            };
            sh.live_tools.clear();
            if sh.run_error.is_some() {
                io.set_timer(None);
                sh.interrupt = None;
                sh.accepts_live_guidance = false;
                io.end_stdin();
            } else if sh.interrupt.is_some() {
                sh.finish_interrupt(io);
            } else if !sh.steering_queue.is_empty() && !sh.live_turn_active {
                sh.submit(io);
            } else if sh.live_guidance.is_empty() && !sh.live_turn_active {
                sh.turn_over(io);
            }
            sh.wake_pending = true;
        }
        if kind == Some("user")
            && let Some(content) = event
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
        {
            for block in content {
                if block.get("type").and_then(Value::as_str) == Some("tool_result")
                    && let Some(id) = block.get("tool_use_id").and_then(Value::as_str)
                {
                    sh.live_tools.remove(id);
                }
            }
            sh.wake_pending = true;
        }
        drop(sh);
        self.flush();
    }

    fn signal(&mut self, signal: CliSignal, io: &mut RunIo) {
        self.on_signal(signal, io);
        self.flush();
    }

    fn settle(&mut self, io: &mut RunIo) {
        {
            let mut sh = self.lock();
            if std::mem::take(&mut sh.wake_pending) {
                sh.wake(io);
            }
            sh.watch_unread(io);
        }
        self.flush();
    }

    fn answered(&mut self, _io: &mut RunIo) {
        let mut sh = self.lock();
        sh.open_permissions = sh.open_permissions.saturating_sub(1);
        sh.wake_pending = true;
    }

    fn timer(&mut self, io: &mut RunIo) {
        let alarm = self.lock().alarm.take();
        if let Some(alarm) = alarm {
            self.lock().on_alarm(alarm, io);
            self.flush();
            return;
        }
        {
            let mut sh = self.lock();
            let failed = sh.fail_unacknowledged("interrupt acknowledgement timed out", Some(io));
            sh.interrupt = None;
            if !failed {
                sh.emit("observation", json!({ "type": "warning",
                    "message": "CLI did not finish the steering interrupt within 30 seconds; submitting guidance through its input stream." }));
                sh.submit(io);
            }
        }
        self.flush();
    }

    fn poll(&mut self, _io: &mut RunIo) {
        self.refresh_context();
    }

    fn owns_stdin(&self) -> bool {
        true
    }
}

/// A private scratch directory for one invocation
/// (`createManagedTemporaryDirectory`): `TMPDIR`/`TMP`/`TEMP` point at it and
/// it is removed after the CLI's process group has gone.
struct Scratch {
    root: PathBuf,
    dir: PathBuf,
}

impl Scratch {
    fn create(tmp: &Path) -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt as _;
        let tmp = std::fs::canonicalize(tmp).map_err(|e| e.to_string())?;
        let base = tmp.join(format!(
            "octipus-owned-temp-{}",
            rustix::process::getuid().as_raw()
        ));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .map_err(|e| e.to_string())?;
        owned_base(&base)?;
        let root = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&base)
            .map_err(|e| e.to_string())?
            .keep();
        let dir = root.join("files");
        let made = std::fs::DirBuilder::new().mode(0o700).create(&dir).and_then(|()| {
            let owner = json!({ "version": 1, "token": uuid::Uuid::new_v4().to_string(), "ownerPid": std::process::id(), "released": false });
            std::fs::write(root.join("owner.json"), owner.to_string())
        });
        if let Err(e) = made {
            let _ = std::fs::remove_dir_all(&root);
            return Err(e.to_string());
        }
        // ponytail: no cross-process sweeper; `run_cli` waits for the process
        // group before returning, so removal at drop is after quiescence.
        Ok(Self { root, dir })
    }

    fn env(&self) -> Env {
        let d = self.dir.to_string_lossy().into_owned();
        vec![
            ("TMPDIR".into(), d.clone()),
            ("TMP".into(), d.clone()),
            ("TEMP".into(), d),
        ]
    }
}

/// Node's base check (`temporary-directory.ts`): `recursive` mkdir accepts a
/// pre-existing symlink or another user's directory, so `lstat` must show a
/// real directory owned by us before any run root is placed inside it.
fn owned_base(base: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(base).map_err(|e| e.to_string())?;
    if meta.is_dir() && meta.uid() == rustix::process::getuid().as_raw() {
        Ok(())
    } else {
        Err("Managed temporary directory base is not an owned directory".into())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Retry flags of a recovery invocation.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecOpts {
    /// Never load the stored vendor session.
    pub force_cold: bool,
    /// A quarter of the cold transcript budget.
    pub tightened: bool,
}

/// What the worker observed, for status, accounting and parity checks.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerSnapshot {
    pub messages: Vec<Message>,
    pub steering_queue: Vec<Message>,
    pub iteration: u32,
    pub max_iterations: u32,
    pub total_tokens: u64,
    pub billable_tokens: u64,
    pub aborted: bool,
    pub budget_exceeded: bool,
    pub abort_reason: Option<String>,
    pub run_error: Option<String>,
    pub metadata: Map<String, Value>,
    pub diagnostics: Option<Map<String, Value>>,
}

/// A CLI agent worker: one vendor CLI conversation for one agent.
pub struct CliWorker {
    setup: Mutex<Arc<WorkerSetup>>,
    host: Arc<dyn WorkerHost>,
    shared: Arc<Mutex<Shared>>,
    tools: Mutex<Vec<ToolDef>>,
    /// The run layer around this worker, when there is one.
    link: Mutex<Option<RunLink>>,
}

/// What the run layer lends its worker: the run's active-time clock (the
/// timeout spans every invocation and excludes pauses) and its `stop()`, run
/// when the runner stops the CLI itself (timeout, reported failure).
#[derive(Clone)]
pub struct RunLink {
    pub active: ActiveClock,
    pub stopped: Arc<dyn Fn() + Send + Sync>,
}

impl CliWorker {
    /// A worker whose registered tools are `tools` (`get_cli_run_context`
    /// is added, as the constructor registers it).
    #[must_use]
    pub fn new(setup: WorkerSetup, host: Arc<dyn WorkerHost>, mut tools: Vec<ToolDef>) -> Self {
        if !tools.iter().any(|t| t.name == "get_cli_run_context") {
            tools.push(cli_run_context_tool());
        }
        let shared = Shared {
            max_iterations: setup.max_iterations,
            interrupt_ack: setup.interrupt_ack,
            from_person: setup.root,
            accepting_steering: true,
            hand: Hand(Some(host.clone())),
            ..Shared::default()
        };
        Self {
            setup: Mutex::new(Arc::new(setup)),
            host,
            shared: Arc::new(Mutex::new(shared)),
            tools: Mutex::new(tools),
            link: Mutex::new(None),
        }
    }

    /// Attaches the run layer.
    pub fn link_run(&self, link: RunLink) {
        *self.link.lock().unwrap_or_else(PoisonError::into_inner) = Some(link);
    }

    fn run_link(&self) -> Option<RunLink> {
        self.link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn setup(&self) -> Arc<WorkerSetup> {
        self.setup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Changes the fixed part for later invocations (the run layer sets the
    /// bridge connection once the bridge has started).
    pub fn configure(&self, f: impl FnOnce(&mut WorkerSetup)) {
        let mut setup = self.setup.lock().unwrap_or_else(PoisonError::into_inner);
        f(Arc::make_mut(&mut setup));
    }

    /// The registered tools.
    #[must_use]
    pub fn tools(&self) -> Vec<ToolDef> {
        self.tools
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `registerTool` for each tool not registered yet.
    pub fn register_tools(&self, added: Vec<ToolDef>) {
        let mut tools = self.tools.lock().unwrap_or_else(PoisonError::into_inner);
        for tool in added {
            if !tools.iter().any(|t| t.name == tool.name) {
                tools.push(tool);
            }
        }
    }

    /// `wakeForGuidance()` from outside the run loop (a delivered bridge response).
    pub fn wake(&self) {
        let sh = self.lock();
        if let Some(tx) = &sh.control {
            let _ = tx.send(Control::Wake);
        }
    }

    /// Octipus tool calls in flight over the bridge.
    #[must_use]
    pub fn active_bridge_calls(&self) -> u32 {
        self.lock().active_bridge_calls
    }

    /// An Octipus tool call over the bridge started (`true`) or ended. At its
    /// end, live guidance submitted so far counts as passed.
    pub fn bridge_call(&self, started: bool) {
        let mut sh = self.lock();
        if started {
            sh.active_bridge_calls += 1;
        } else {
            sh.active_bridge_calls = sh.active_bridge_calls.saturating_sub(1);
            let ids: Vec<String> = sh.live_guidance.iter().map(|(id, _)| id.clone()).collect();
            sh.live_passed.extend(ids);
        }
    }

    /// Guidance a delegation wait should wake for: queued, or live input no
    /// tool response has gone back past yet.
    #[must_use]
    pub fn has_open_guidance(&self) -> bool {
        let sh = self.lock();
        !sh.steering_queue.is_empty()
            || sh
                .live_guidance
                .iter()
                .any(|(id, _)| !sh.live_passed.contains(id))
    }

    /// The person's steers still queued that the CLI was never shown: `(id,
    /// content)`, oldest first (S8).
    #[must_use]
    pub fn unshown_steers(&self) -> Vec<(String, String)> {
        let sh = self.lock();
        sh.steering_queue
            .iter()
            .filter_map(|m| m.id.as_ref().map(|id| (id, &m.content)))
            .filter(|(id, _)| !sh.shown.contains(*id))
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect()
    }

    /// Take these steers out of the queue: they went back to their root.
    pub fn drop_steers(&self, ids: &[String]) {
        self.lock()
            .steering_queue
            .retain(|m| m.id.as_ref().is_none_or(|id| !ids.contains(id)));
    }

    /// Appends guidance without waking the CLI (late plan feedback).
    pub fn queue_guidance(&self, message: Message) {
        self.lock().steering_queue.push(message);
    }

    /// The queued guidance a context read presents: copied while the CLI
    /// takes live input (it stays queued until acknowledged), otherwise
    /// taken from the queue and added to the conversation. The flag is
    /// whether the CLI takes live input.
    #[must_use]
    pub fn present_guidance(&self) -> (Vec<Message>, bool) {
        let mut sh = self.lock();
        if sh.accepts_live_guidance {
            // Native steering puts the message into the turn itself.
            let shown: Vec<Message> = if sh.native_steering {
                Vec::new()
            } else {
                sh.hand_over_queue();
                sh.steering_queue.clone()
            };
            let ids: Vec<String> = shown.iter().filter_map(|m| m.id.clone()).collect();
            sh.shown.extend(ids);
            return (shown, true);
        }
        let presented = sh.take_handable();
        sh.turn.messages.extend(presented.iter().cloned());
        (presented, false)
    }

    /// Records the run's failure reason (`this.runError = …`).
    pub fn set_run_error(&self, message: String) {
        self.lock().run_error = Some(message);
    }

    /// Marks the terminal event as emitted; false when it already was.
    pub fn mark_terminal(&self) -> bool {
        !std::mem::replace(&mut self.lock().terminal_emitted, true)
    }

    /// `getSideEffectCounters()`: every invocation's parsed stream merged
    /// with the bridge executor's tally; `None` when nothing was observed.
    #[must_use]
    pub fn merged_side_effect_counters(&self, native: &Value) -> Option<Value> {
        let sh = self.lock();
        let observed = sh.counters.is_some() || sh.past_counters.is_some();
        let zero = |k: &str| native.get(k).and_then(Value::as_f64).unwrap_or(0.0) == 0.0;
        if !observed && zero("toolCalls") && zero("permissionDenials") && zero("toolErrors") {
            return None;
        }
        let empty = empty_counters();
        let merged = merge_counters(
            sh.past_counters.as_ref().unwrap_or(&empty),
            sh.counters.as_ref().unwrap_or(&empty),
        );
        Some(merge_counters(&merged, native))
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn flush(&self) {
        let out = std::mem::take(&mut self.lock().outbox);
        for (kind, data) in out {
            self.host.emit(kind, data);
        }
    }

    /// Sets the conversation the next invocation sends.
    pub fn update_turn(&self, f: impl FnOnce(&mut TurnState)) {
        f(&mut self.lock().turn);
    }

    /// The worker's observable state.
    #[must_use]
    pub fn snapshot(&self) -> WorkerSnapshot {
        let sh = self.lock();
        WorkerSnapshot {
            messages: sh.turn.messages.clone(),
            steering_queue: sh.steering_queue.clone(),
            iteration: sh.iteration,
            max_iterations: sh.max_iterations,
            total_tokens: sh.total_tokens,
            billable_tokens: sh.billable,
            aborted: sh.aborted,
            budget_exceeded: sh.budget_exceeded,
            abort_reason: sh.abort_reason.clone(),
            run_error: sh.run_error.clone(),
            metadata: sh.metadata.clone(),
            diagnostics: sh.diagnostics.clone(),
        }
    }

    /// `getSideEffectCounters()` of the last invocation.
    #[must_use]
    pub fn side_effect_counters(&self) -> Option<Value> {
        self.lock().counters.clone()
    }

    /// `canAcceptSteering()`.
    #[must_use]
    pub fn can_accept_steering(&self) -> bool {
        let sh = self.lock();
        sh.accepting_steering && !sh.aborted
    }

    /// `steer(message)`: queue user guidance; a live Claude run is woken at
    /// once (see [`Shared::wake`]).
    #[must_use = "false: the worker no longer takes guidance"]
    pub fn steer(&self, message: Message) -> bool {
        {
            let mut sh = self.lock();
            if !sh.accepting_steering || sh.aborted {
                return false;
            }
            sh.steering_queue.push(message);
            // Without a turn limit it already is the largest number.
            sh.max_iterations = sh.max_iterations.saturating_add(1);
            let delivery = if sh.accepts_live_guidance {
                "CLI input stream"
            } else {
                "next Octipus tool response or follow-up turn"
            };
            sh.emit(
                "thought",
                json!({ "type": "steering_queued", "delivery": delivery }),
            );
            sh.wake_pending = true;
            if let Some(tx) = &sh.control {
                let _ = tx.send(Control::Wake);
            }
        }
        self.flush();
        true
    }

    /// `stop()`: the user or the parent stopped this worker. False when the
    /// run had already ended (nothing was stopped). The runner interrupts an
    /// active Codex turn before reaping its process.
    pub fn stop(&self) -> bool {
        {
            let mut sh = self.lock();
            if sh.terminal_emitted {
                return false;
            }
            sh.aborted = true;
            if !sh.process_running {
                release_cli_sessions(&self.setup().agent_id);
            }
            if let Some(tx) = &sh.control {
                let _ = tx.send(Control::Stop("CLI agent stopped".into()));
            }
            if sh.abort_reason.is_none() && sh.run_error.is_none() && !sh.budget_exceeded {
                sh.emit("status_change", json!({ "status": "stopped" }));
                sh.emit(
                    "complete",
                    json!({ "result": "Agent stopped", "stopped": true }),
                );
                sh.terminal_emitted = true;
            }
        }
        self.flush();
        true
    }

    /// The system parts the run has added so far.
    #[must_use]
    pub fn snapshot_system(&self) -> Vec<String> {
        self.lock().turn.system_messages.clone()
    }

    /// The run's wall-clock limit (`config.timeout`).
    #[must_use]
    pub fn timeout_ms(&self) -> u64 {
        self.setup().timeout_ms
    }

    /// The session is a room.
    #[must_use]
    pub fn room(&self) -> bool {
        self.setup().room
    }

    /// A child's `metadata.resumeKey`.
    #[must_use]
    pub fn resume_key(&self) -> Option<String> {
        self.setup().resume_key.clone()
    }

    /// The run's terminal event was emitted.
    #[must_use]
    pub fn terminal_emitted(&self) -> bool {
        self.lock().terminal_emitted
    }

    /// `acceptingSteering = false`: the run takes no more guidance.
    pub fn close_steering(&self) {
        self.lock().accepting_steering = false;
    }

    /// Marks the end of the run (`acceptingSteering = false`, claims released).
    pub fn finish(&self) {
        self.lock().accepting_steering = false;
        release_cli_sessions(&self.setup().agent_id);
    }

    fn build_prompt(&self, resuming: bool, resume_delta: &[String], budget: usize) -> String {
        not_a_command(self.conversation_prompt(resuming, resume_delta, budget))
    }

    fn conversation_prompt(
        &self,
        resuming: bool,
        resume_delta: &[String],
        budget: usize,
    ) -> String {
        let sh = self.lock();
        let messages = &sh.turn.messages;
        if resuming {
            let run_context = messages
                .iter()
                .find(|m| m.role == "user" && m.content.starts_with("Octipus run context:"));
            let current = messages
                .iter()
                .rev()
                .find(|m| m.role == "user" && !m.content.starts_with("Octipus run context:"));
            let mut parts = bound_cold_history(resume_delta, budget);
            parts.extend(
                run_context
                    .map(|m| m.content.clone())
                    .filter(|c| !c.is_empty()),
            );
            parts.extend(current.map(|m| m.content.clone()).filter(|c| !c.is_empty()));
            return parts.join("\n\n");
        }
        let flatten = |ms: &[Message]| -> Vec<String> {
            ms.iter()
                .filter_map(|m| match m.role.as_str() {
                    "user" => Some(m.content.clone()),
                    "assistant" => Some(format!("[Octipus] {}", m.content)),
                    _ => None,
                })
                .collect()
        };
        let start = sh.turn.turn_start.min(messages.len());
        let mut parts = bound_cold_history(&flatten(&messages[..start]), budget);
        parts.extend(flatten(&messages[start..]));
        parts.join("\n\n")
    }

    fn cold_history_budget(&self, tightened: bool) -> usize {
        #[allow(clippy::cast_possible_truncation)] // a character budget
        let chars = (self.setup().context_window_size.max(CLI_MIN_CONTEXT_TOKENS) * 3 / 2) as usize;
        if tightened { chars / 4 } else { chars }
    }

    fn diagnostics(
        exit_code: Option<i32>,
        signal: Option<&str>,
        stderr: &str,
        owner: Option<&str>,
        tool: &CliTool,
    ) -> Value {
        json!({ "exitCode": exit_code, "signal": signal, "stderr": stderr,
            "credentialSource": if owner.is_some() { "personal_cli" } else { "operator_cli" },
            "credentialOwnerId": owner, "quotaProvider": tool.quota_provider })
    }

    /// One CLI invocation (`executeCLI`), including its single cold retry.
    ///
    /// # Errors
    /// The invocation could not run or the CLI failed; a stopped run is `Ok`
    /// with what it captured (the caller reads [`WorkerSnapshot::aborted`]).
    pub fn execute_cli(&self, opts: ExecOpts) -> BoxFuture<'_, Result<String, CliError>> {
        Box::pin(self.execute_once(opts))
    }

    #[allow(clippy::too_many_lines)] // executeCLI, in order
    async fn execute_once(&self, opts: ExecOpts) -> Result<String, CliError> {
        let setup = self.setup();
        let Some(tool) = cli_tool_for(&setup.model) else {
            return Err(CliError::plain(format!(
                "No CLI tool config found for model: {}",
                setup.model
            )));
        };
        if let Some(refusal) = self.host.native_tools_refusal(tool.octipus_tools_only) {
            return Err(CliError::plain(refusal));
        }
        let resolved = self.host.cli_settings().await.map_err(CliError::plain)?;
        let settings = &resolved.settings;
        let owner = resolved.owner.as_ref();
        let owner_id = owner.map(|o| o.user_id.clone());
        let credential_scope = owner.and_then(CredentialOwner::chatgpt_scope);
        let resume_owner = credential_scope.as_deref().or(owner_id.as_deref());
        let quota_key = cli_quota_key(tool.quota_provider, owner);
        {
            let mut d = Map::new();
            d.insert("providerStartedAt".into(), Value::Null);
            d.insert(
                "credentialSource".into(),
                json!(if owner.is_some() {
                    "personal_cli"
                } else {
                    "operator_cli"
                }),
            );
            d.insert("credentialOwnerId".into(), json!(owner_id));
            d.insert("quotaProvider".into(), json!(tool.quota_provider));
            self.lock().diagnostics = Some(d);
        }
        let quota = self
            .host
            .quota_status(&quota_key)
            .await
            .map_err(CliError::plain)?;
        if quota.exhausted {
            return Err(CliError {
                message: format!(
                    "Quota exhausted for {}. Resets at {}",
                    tool.name,
                    quota.resets_at.as_deref().unwrap_or("unknown")
                ),
                kind: CliErrorKind::Quota {
                    provider: tool.quota_provider.into(),
                    resets_at: quota.resets_at,
                },
                diagnostics: None,
            });
        }
        match self.host.check_spend().await {
            Err(Some(message)) => {
                return Err(CliError {
                    message,
                    kind: CliErrorKind::Spend,
                    diagnostics: None,
                });
            }
            Err(None) => tracing::debug!("spend budget check unavailable (not blocking)"),
            Ok(()) => {}
        }

        let system_messages = self.lock().turn.system_messages.clone();
        let system_prompt =
            (!system_messages.is_empty()).then(|| stable_first(&system_messages).join("\n\n"));
        let adapter = tool.adapter;
        self.host.emit(
            "thought",
            json!({ "model": setup.model, "tool": tool.name, "status": "spawning" }),
        );

        let mut cwd = setup.workspace_cwd.clone();
        if !setup.images.is_empty() && setup.connection.is_none() {
            return Err(CliError::plain(
                "Image attachments require a connected CLI run",
            ));
        }
        if !cwd.exists() {
            if setup.borrowed_project {
                return Err(CliError::plain(format!(
                    "CLI agent cwd does not exist: {}. This session is pinned to a dev-mode project path; it was present when the session was created, so it has since been moved, deleted or unmounted. Refusing to run an agent in an empty directory.",
                    cwd.display()
                )));
            }
            std::fs::create_dir_all(&cwd).map_err(|e| CliError::plain(e.to_string()))?;
        }
        if let Some(w) = &setup.worktree_cwd {
            cwd = w.clone();
        }
        let cwd_str = cwd.to_string_lossy().into_owned();

        // Vendor session reuse: the root continues one per session; a child
        // only with its spawner's resume key, and never while another live
        // agent holds the key.
        let mut store: Option<StoreKey> = None;
        if resume_style(adapter).is_some() && !setup.room {
            if setup.root {
                store = Some(StoreKey {
                    key: root_cli_session_key(adapter, resume_owner),
                    root: true,
                });
            } else if let Some(rk) = setup.resume_key.as_deref().filter(|k| !k.is_empty()) {
                let key = child_cli_session_key(adapter, &owned_resume_key(rk, resume_owner));
                if claim_cli_session(&setup.session_id, &key, &setup.agent_id) {
                    store = Some(StoreKey { key, root: false });
                } else {
                    tracing::info!(
                        resume_key = rk,
                        "CLI resume key held by a running agent — starting cold"
                    );
                }
            }
        }
        let var = |k: &str| {
            get(&setup.process_env, k)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let env_model = || match adapter {
            "Claude Code" => var("CLAUDE_MODEL"),
            "Codex CLI" => var("CODEX_MODEL"),
            "Antigravity" => var("ANTIGRAVITY_MODEL").or_else(|| var("GEMINI_MODEL")),
            "Muse Code" => var("MUSE_MODEL"),
            "Copilot" => var("COPILOT_MODEL"),
            _ => None,
        };
        let override_model = settings
            .model
            .clone()
            .filter(|m| settings.session_model_override && !m.is_empty());
        let settings_model = settings.model.clone().filter(|m| !m.is_empty());
        let mut resume: Option<Resume> = None;
        let mut fingerprint = String::new();
        let mut previously_acknowledged: Option<Cursor> = None;
        let mut resume_delta: Vec<String> = Vec::new();
        if let Some(store) = &store {
            let model = override_model
                .clone()
                .or_else(env_model)
                .or_else(|| settings_model.clone())
                .unwrap_or_default();
            let registered = self.tools();
            let tools: Vec<&ToolDef> = registered
                .iter()
                .filter(|t| !FILE_CHANGE_TOOLS.contains(&t.name.as_str()))
                .collect();
            let instructions: Vec<&str> = system_messages
                .iter()
                .map(|p| volatile_marker(p).map_or(p.as_str(), |at| &p[..at]))
                .collect();
            let instructions = instructions.join("\n\n");
            let extra = if let Some(effort) = settings.effort.as_ref().filter(|e| !e.is_empty()) {
                let mut a = settings.extra_args.clone().unwrap_or_default();
                a.push(format!("effort:{effort}"));
                json!(a)
            } else {
                json!(settings.extra_args)
            };
            let provider_env = json!(resolved.provider_env);
            let identity = |tools_json: Value| {
                stringify(&json!([
                    setup.model,
                    tool.name,
                    extra,
                    provider_env,
                    tools_json,
                    owner_id
                ]))
            };
            // ponytail: byte order; Node sorts names with localeCompare, equal
            // for the lowercase/underscore tool names Octipus registers except
            // where `_` meets a letter at the same position.
            let sorted = |f: &dyn Fn(&ToolDef) -> Value| {
                let mut v: Vec<&ToolDef> = tools.clone();
                v.sort_by(|a, b| a.name.cmp(&b.name));
                Value::Array(v.into_iter().map(f).collect())
            };
            let tool_identity = if setup.root {
                sorted(&|t| json!([t.name, t.description, t.parameters]))
            } else {
                let mut ids: Vec<String> = tools
                    .iter()
                    .filter(|t| t.tool_id.as_deref() != Some(TOOL_DISCOVERY_TOOL_ID))
                    .map(|t| t.tool_id.clone().unwrap_or_else(|| t.name.clone()))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                ids.sort();
                json!([setup.role, ids])
            };
            fingerprint =
                fingerprint_run(&model, &cwd_str, &identity(tool_identity), &instructions);
            let context = if opts.force_cold {
                None
            } else {
                self.host
                    .session_context(&setup.session_id)
                    .await
                    .map_err(CliError::plain)?
            };
            let mut existing = context
                .as_ref()
                .and_then(|c| usable_record(c, &store.key, &fingerprint));
            if existing.is_none() && !opts.force_cold && setup.root && adapter == "Codex CLI" {
                // Recorded while Codex acknowledged guidance by id: the same
                // tools otherwise, so the session resumes.
                let legacy = sorted(&|t| {
                    let params = if t.name == "get_cli_run_context" {
                        codex_ack_parameters()
                    } else {
                        t.parameters.clone()
                    };
                    json!([t.name, t.description, params])
                });
                let legacy = fingerprint_run(&model, &cwd_str, &identity(legacy), &instructions);
                existing = context
                    .as_ref()
                    .and_then(|c| usable_record(c, &store.key, &legacy));
            }
            // A muse session muse no longer holds would fail the resume: start cold.
            if adapter == "Muse Code"
                && let Some(id) = existing
                    .as_ref()
                    .and_then(|e| e.get("id"))
                    .and_then(Value::as_str)
            {
                let env = cli_env_for(
                    owner,
                    tool,
                    &Vec::new(),
                    false,
                    &setup.process_env,
                    &setup.workspace_root,
                )
                .map_err(CliError::plain)?;
                let data_home = get(&env, "XDG_DATA_HOME")
                    .filter(|v| !v.is_empty())
                    .map_or_else(
                        || {
                            get(&env, "HOME")
                                .filter(|v| !v.is_empty())
                                .map_or_else(|| setup.home.clone(), PathBuf::from)
                                .join(".local/share")
                        },
                        PathBuf::from,
                    );
                if !muse_session_log_exists(id, &data_home) {
                    tracing::warn!(agent = %setup.agent_id, id, "Muse Code session log is gone — starting cold");
                    existing = None;
                }
            }
            // A root record without a cursor never proved it holds the conversation.
            if setup.root
                && existing
                    .as_ref()
                    .is_some_and(|e| e.get("acknowledged").is_none_or(Value::is_null))
            {
                existing = None;
            }
            previously_acknowledged = existing
                .as_ref()
                .and_then(|e| serde_json::from_value(e.get("acknowledged")?.clone()).ok());
            if let Some(ack) = &previously_acknowledged {
                let (generation, cleared, cursor) = {
                    let sh = self.lock();
                    (
                        sh.turn.generation.clone(),
                        sh.turn.cleared_at.clone(),
                        sh.turn.user_cursor.clone(),
                    )
                };
                resume_delta = self
                    .host
                    .context_messages(&setup.session_id, cleared.as_deref(), ack, &generation)
                    .await
                    .map_err(CliError::plain)?
                    .into_iter()
                    .filter(|r| cursor.as_ref().is_none_or(|c| c.id != r.id))
                    .map(|r| format!("[{}] {}", r.role, r.content))
                    .collect();
            }
            let existing_id = existing
                .as_ref()
                .and_then(|e| e.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            resume = Some(match resume_style(adapter) {
                Some(ResumeStyle::CallerMinted) => Resume {
                    is_first_run: existing_id.is_none(),
                    id: existing_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
                },
                _ => Resume {
                    is_first_run: existing_id.is_none(),
                    id: existing_id.unwrap_or_default(),
                },
            });
        }

        let resuming = resume.as_ref().is_some_and(|r| !r.is_first_run);
        let prompt = self.build_prompt(
            resuming,
            &resume_delta,
            self.cold_history_budget(opts.tightened),
        );
        let system_parts = stable_first(&system_messages);
        let resumed_system: Option<Vec<String>> = resuming.then(|| {
            system_parts
                .iter()
                .filter(|p| volatile_marker(p).is_some())
                .cloned()
                .collect()
        });

        // A space run needs the bridge: its adapter's space mode routes native
        // tools through Octipus's decision path over it (CLI_SPACE_MODES).
        if setup.space.is_some() && setup.connection.is_none() {
            return Err(CliError::plain(
                "A CLI model in a shared space needs the Octipus bridge, which did not start",
            ));
        }
        if owner.is_some() && setup.connection.is_none() {
            return Err(CliError::plain(
                "A personal CLI model needs the Octipus bridge, which did not start",
            ));
        }
        let mut tool_env: Env = Vec::new();
        let provider_env: Env = resolved
            .provider_env
            .iter()
            .flatten()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str().map_or_else(|| stringify(v), str::to_owned),
                )
            })
            .collect();
        let codex_servers = if setup.connection.is_some() && adapter == "Codex CLI" {
            // The config.toml the run will read: the run's own HOME/CODEX_HOME.
            let env = cli_env_for(
                owner,
                tool,
                &Vec::new(),
                false,
                &setup.process_env,
                &setup.workspace_root,
            )
            .map_err(CliError::plain)?;
            Some(
                discover_codex_mcp_servers(&cwd, &env)
                    .await
                    .map_err(CliError::plain)?,
            )
        } else {
            None
        };
        let caches = if setup.space.is_some() {
            None
        } else {
            self.host.build_caches().map_err(CliError::plain)?
        };
        // Muse: a per-run config whose only tools are this bridge's.
        let muse_env = if adapter == "Muse Code" {
            Some(
                cli_env_for(
                    owner,
                    tool,
                    &Vec::new(),
                    false,
                    &setup.process_env,
                    &setup.workspace_root,
                )
                .map_err(CliError::plain)?,
            )
        } else {
            None
        };
        let muse = match (&setup.connection, &muse_env) {
            (Some(_), Some(menv)) => {
                let workspace =
                    muse_workspace_for(&setup.tmp_dir, &cwd_str).map_err(CliError::plain)?;
                let binary = self.host.cli_binary("muse");
                let muse_setup = MuseSetup {
                    tmp_dir: &setup.tmp_dir,
                    home: &setup.home,
                    binary: &binary,
                    env: menv,
                    mcp: &setup.mcp,
                };
                let home = prepare_muse_home(&muse_setup, &workspace, &setup.bridge_tool_names)
                    .await
                    .map_err(CliError::plain)?;
                Some(MuseRun {
                    workspace: workspace.to_string_lossy().into_owned(),
                    home: home.to_string_lossy().into_owned(),
                })
            }
            _ => None,
        };
        let _muse_cleanup = MuseGuard(
            muse.as_ref().map(|m| PathBuf::from(&m.home)),
            muse_env.clone().unwrap_or_default(),
            setup.home.clone(),
        );
        let antigravity_version = if adapter == "Antigravity"
            && setup.connection.is_some()
            && get(&setup.process_env, "OCTIPUS_ANTIGRAVITY_TRANSPORT") != Some("stream-json")
        {
            self.host.antigravity_version().await
        } else {
            None
        };
        let connection = setup.connection.clone().map(|mut c| {
            let iteration = self.lock().iteration;
            let max = self.lock().max_iterations;
            c.images.clone_from(&setup.images);
            c.working_directory = Some(cwd_str.clone());
            c.writable_runtime_paths = caches.as_ref().map(|(p, _)| p.clone()).unwrap_or_default();
            c.codex_mcp_servers = codex_servers;
            c.shell_guard = setup.shell_guard;
            c.max_iterations = Some(f64::from(max.saturating_sub(iteration).max(1)));
            c.space = setup.space.is_some();
            c.personal = owner.is_some();
            c.antigravity_version = antigravity_version;
            c.muse.clone_from(&muse);
            c
        });
        let built = {
            let var_fn = |k: &str| get(&setup.process_env, k).map(str::to_owned);
            let build_env = BuildEnv {
                tmp_dir: setup.tmp_dir.clone(),
                home: setup.home.clone(),
                mcp: setup.mcp.clone(),
                shell_guard_hook: setup.shell_guard_hook.clone(),
                var: &var_fn,
            };
            let prompt_for_build = if tool.name == "Mistral Vibe"
                && let Some(s) = &system_prompt
            {
                format!("{s}\n\n{prompt}")
            } else {
                prompt.clone()
            };
            let resumed_joined = resumed_system.as_ref().map(|r| r.join("\n\n"));
            build(
                &build_env,
                BuildRequest {
                    tool_name: adapter,
                    prompt: prompt_for_build,
                    settings,
                    system_messages: resumed_system.as_deref().unwrap_or(&system_parts),
                    system_prompt: resumed_joined.as_deref().or(system_prompt.as_deref()),
                    agent_id: Some(&setup.agent_id),
                    connection: connection.as_ref(),
                    resume: resume.as_ref(),
                    #[allow(clippy::cast_precision_loss)] // token counts stay far below 2^52
                    max_token_budget: Some(
                        setup.max_token_budget.saturating_sub(self.lock().billable) as f64,
                    ),
                },
            )
            .map_err(CliError::plain)?
        };
        // The worker's to remove (Node's launchCleanup).
        let _launch_cleanup: Vec<PathGuard> =
            super::args::launch_files(&built, setup.connection.is_some())
                .into_iter()
                .map(|path| PathGuard(Some(path)))
                .collect();

        let configured_model = override_model
            .clone()
            .or_else(env_model)
            .or_else(|| settings_model.clone())
            .or_else(|| {
                resolved
                    .provider_env
                    .as_ref()
                    .and_then(|e| e.get("ANTHROPIC_MODEL"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
        let mut cli_run = Map::new();
        cli_run.insert("adapter".into(), json!(tool.name));
        if let Some(m) = &configured_model {
            cli_run.insert("model".into(), json!(m));
        }
        // Node's literal holds `effort` (maybe undefined) before `resumed`:
        // a later effort keeps that slot. Null stands for undefined.
        cli_run.insert(
            "effort".into(),
            configured_cli_effort(settings, adapter).map_or(Value::Null, Value::String),
        );
        cli_run.insert("resumed".into(), json!(resuming));
        self.lock()
            .metadata
            .insert("cliRun".into(), defined(&cli_run));
        // ponytail: prompt-composition telemetry (measureCliPayload) is the
        // prompt-budget item's; only `cliRun` is saved here.
        if let Err(err) = self
            .host
            .merge_agent_metadata(&setup.agent_id, json!({ "cliRun": defined(&cli_run) }))
            .await
        {
            tracing::warn!(%err, "CLI prompt sizes could not be saved");
        }

        let binary = self.host.cli_binary(&built.binary);
        for (k, v) in caches
            .iter()
            .flat_map(|(_, e)| e.iter())
            .chain(&built.env)
            .chain(&provider_env)
        {
            set(&mut tool_env, k, v.clone());
        }
        let start_iteration = self.lock().iteration;

        if setup.prompt_dumps {
            let ts = now_iso().replace([':', '.'], "-");
            let shown: Vec<String> = std::iter::once(binary.clone())
                .chain(built.args.iter().map(|a| {
                    let n = utf16_len(a);
                    if n > 400 {
                        format!("<{n} chars — see sections above>")
                    } else {
                        a.clone()
                    }
                }))
                .collect();
            let stdin = if setup.images.is_empty() {
                built
                    .stdin_prompt
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(none)".into())
            } else {
                "[multimodal input: original image bytes omitted from prompt dump]".into()
            };
            let body = [
                format!("# Agent {}", setup.agent_id),
                format!("tool: {}", tool.name),
                format!("model: {}", setup.model),
                format!("cwd: {cwd_str}"),
                String::new(),
                "## System Prompt".into(),
                system_prompt
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(none)".into()),
                String::new(),
                "## User Prompt".into(),
                if prompt.is_empty() {
                    "(none)".into()
                } else {
                    prompt.clone()
                },
                String::new(),
                "## stdinPrompt".into(),
                stdin,
                String::new(),
                "## CLI args".into(),
                "```".into(),
                shown.join(" "),
                "```".into(),
            ]
            .join("\n");
            let name: String = tool.name.split_whitespace().collect::<Vec<_>>().join("-");
            self.host
                .prompt_dump(&format!("{ts}_{}_{name}.md", setup.agent_id), &body);
        }

        // In a space the CLI's tools run in the run's own tool home (§9.5),
        // removed when this invocation ends.
        let tool_home = setup
            .space
            .as_ref()
            .map(open_space_tool_home)
            .transpose()
            .map_err(CliError::plain)?;
        let mut base = tool_env.clone();
        if let Some(c) = &setup.connection {
            set(&mut base, "OCTIPUS_AGENT_URL", c.url.clone());
            set(&mut base, "OCTIPUS_AGENT_KEY", c.key.clone());
        }
        let base = cli_env_for(
            owner,
            tool,
            &base,
            settings.inherit_api_keys == Some(true),
            &setup.process_env,
            &setup.workspace_root,
        )
        .map_err(CliError::plain)?;
        let base = match &tool_home {
            Some(home) => cli_space_env(base, home),
            None => base,
        };
        let (mut env, secrets) = self
            .host
            .runtime_env(base, tool.octipus_tools_only || tool_home.is_some())
            .await
            .map_err(CliError::plain)?;
        if tool.octipus_tools_only {
            for (k, v) in &built.env {
                set(&mut env, k, v.clone());
            }
        }
        if let Some((k, v)) = setup
            .process_env
            .iter()
            .find(|(k, _)| k == crate::heavy::HEAVY_ENV)
        {
            set(&mut env, k, v.clone());
        }
        let scratch = Scratch::create(&setup.tmp_dir).map_err(CliError::plain)?;
        for (k, v) in scratch.env() {
            set(&mut env, &k, v);
        }

        {
            let mut sh = self.lock();
            if let Some(previous) = sh.counters.take() {
                let past = sh.past_counters.take().unwrap_or_else(empty_counters);
                sh.past_counters = Some(merge_counters(&past, &previous));
            }
        }
        let mut inv = Invocation {
            shared: self.shared.clone(),
            host: self.host.clone(),
            setup: setup.clone(),
            tool,
            keep_stdin_open: built.keep_stdin_open,
            native_steering: built.codex_app.is_some() || built.acp.is_some(),
            usage: Usage::default(),
            captured_vendor_id: None,
            vendor_session_started: false,
            vendor_replied: false,
            resume: resume.clone(),
            codex_env: (adapter == "Codex CLI").then(|| env.clone()),
            context_reader: None,
            previously_acknowledged: previously_acknowledged.clone(),
            store: store.clone(),
            fingerprint: fingerprint.clone(),
            model_name: resolved.model_name.clone(),
            owner_id: owner_id.clone(),
            credential_scope,
            start_iteration,
            session_writes: Effects::new(),
            context_writes: Effects::new(),
            commentary: Effects::new(),
            cli_run,
            allowance: None,
            plan_usage: Map::new(),
        };
        if adapter == "Codex CLI" {
            let defaults = self.host.codex_runtime_info(&env, &cwd).await;
            let mut obs = Map::new();
            let effort = inv.cli_run.get("effort").filter(|e| !e.is_null()).cloned();
            if let Some(m) = configured_model
                .clone()
                .map(Value::String)
                .or_else(|| defaults.get("model").cloned().filter(|v| !v.is_null()))
            {
                obs.insert("model".into(), m);
            }
            if let Some(e) =
                effort.or_else(|| defaults.get("effort").cloned().filter(|v| !v.is_null()))
            {
                obs.insert("effort".into(), e);
            }
            if let Some(w) = defaults
                .get("contextWindow")
                .filter(|w| w.as_f64().is_some_and(|n| n != 0.0))
            {
                obs.insert("contextWindow".into(), w.clone());
            }
            obs.insert("source".into(), json!("CLI configuration"));
            inv.observe_context(&obs);
            if let Some(r) = resume.as_ref().filter(|r| !r.id.is_empty()) {
                inv.context_reader = Some(CodexContextReader::new(&r.id, &env));
            }
        }

        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut sh = self.lock();
            if sh.aborted {
                return Err(CliError::plain("Agent was aborted before CLI spawn"));
            }
            sh.control = Some(tx);
        }
        let spec = RunSpec {
            adapter: adapter.into(),
            display_name: tool.name.into(),
            // The worker's env already holds the adapter's: provider values win over it, as in Node.
            built: super::args::BuiltCommand {
                binary: binary.clone(),
                env: Vec::new(),
                ..built.clone()
            },
            base_env: env,
            workspace_cwd: cwd.clone(),
            octipus_tools_only: tool.octipus_tools_only,
            expected_conversation: resume
                .as_ref()
                .filter(|r| !r.is_first_run)
                .map(|r| r.id.clone()),
            timeout: (setup.timeout_ms > 0).then(|| Duration::from_millis(setup.timeout_ms)),
            active: self.run_link().map(|l| l.active),
            mask: secrets.clone(),
            buffer_output: tool.buffers_output(),
        };
        let mut parser =
            CliOutputParser::new(cwd.clone()).with_bridged_tools(|n| matches(&BRIDGED_TOOL, n));
        if let Some(d) = self.lock().diagnostics.as_mut() {
            d.insert("providerStartedAt".into(), json!(now_iso()));
        }
        let outcome = run_cli_hooked(
            &spec,
            &mut parser,
            self.host.permission(),
            &mut inv,
            Some(rx),
        )
        .await;
        let stopped_by_user = {
            let mut sh = self.lock();
            sh.control = None;
            sh.process_running = false;
            sh.aborted
        };
        if stopped_by_user {
            release_cli_sessions(&setup.agent_id);
        }
        drop(scratch);
        if outcome.is_ok() {
            inv.refresh_context();
        }
        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => {
                inv.session_writes.settle().await;
                inv.context_writes.settle().await;
                inv.commentary.settle().await;
                return Err(CliError::plain(format!("Failed to spawn {binary}: {e}")));
            }
        };
        let Invocation {
            session_writes,
            context_writes,
            commentary,
            usage,
            captured_vendor_id,
            vendor_session_started,
            allowance,
            plan_usage,
            ..
        } = inv;
        let mut usage = usage;
        let code = outcome.exit_code;
        let signal = outcome.signal.clone();
        let mut stderr = outcome.stderr.clone();
        let mut self_stopped = false;
        {
            let mut sh = self.lock();
            if let Some(d) = sh.diagnostics.as_mut() {
                d.insert("exitCode".into(), json!(code));
                d.insert("signal".into(), json!(signal));
            }
            // Close: unacknowledged live input goes back to the queue.
            sh.accepts_live_guidance = false;
            sh.fail_unacknowledged("CLI exited before acknowledging the interrupt", None);
            sh.interrupt = None;
            sh.live_tools.clear();
            sh.seen_live_tools.clear();
            sh.live_turn_active = false;
            sh.live_results_pending = 0;
            sh.live_input = false;
            let returned: Vec<Message> = sh.live_guidance.drain(..).flat_map(|(_, g)| g).collect();
            sh.steering_queue.splice(0..0, returned);
            if let Some(e) = outcome.run_error.clone() {
                sh.run_error.get_or_insert(e);
            }
            if let super::run::RunResult::Stopped { reason, .. } = &outcome.result
                && !sh.aborted
            {
                // The runner's own stop: its timeout, or a failure it reported as run_error.
                sh.aborted = true;
                self_stopped = true;
                if outcome.run_error.is_none() {
                    sh.abort_reason.get_or_insert(reason.clone());
                }
            }
            sh.counters.clone_from(&outcome.counters);
        }
        if self_stopped && let Some(link) = self.run_link() {
            (link.stopped)();
        }
        context_writes.settle().await;
        let text = outcome.text.clone();
        let images_chars: usize = if adapter == "Claude Code" {
            setup.images.iter().map(|i| utf16_len(&i.data)).sum()
        } else {
            0
        };
        if !usage.available {
            let est = |s: &str| i64::try_from(utf16_len(s).div_ceil(4)).unwrap_or(i64::MAX);
            let stdin_chars = built
                .stdin_prompt
                .as_deref()
                .map_or(0, utf16_len)
                .saturating_sub(images_chars);
            let input = est(system_prompt.as_deref().unwrap_or_default())
                + est(&prompt)
                + i64::try_from(stdin_chars.div_ceil(4)).unwrap_or(0)
                + i64::try_from(setup.images.len()).unwrap_or(0) * 1500;
            let output = est(&text);
            usage = Usage {
                input_tokens: input,
                output_tokens: output,
                total_tokens: input + output,
                available: true,
                estimated: Some(true),
                ..Usage::default()
            };
            let mut sh = self.lock();
            sh.total_tokens += u64::try_from(usage.total_tokens).unwrap_or(0);
            sh.billable += billable(usage.input_tokens, 0, usage.output_tokens);
        }
        let (aborted, run_error, budget_exceeded) = {
            let sh = self.lock();
            (sh.aborted, sh.run_error.clone(), sh.budget_exceeded)
        };
        let mut record = json!({ "model": setup.model, "usage": usage });
        if let Some(m) = &resolved.model_name {
            record["modelConfigName"] = json!(m);
        }
        self.host
            .record_usage(record, code != Some(0) || aborted || run_error.is_some())
            .await;
        let is_codex = tool.quota_provider == "codex-cli";
        let now = chrono::Utc::now();
        let codex_confirmed_reset = is_codex
            .then(|| codex_quota_reset(&plan_usage, now, true))
            .flatten();
        let codex_observed_reset = is_codex
            .then(|| codex_quota_reset(&plan_usage, now, false))
            .flatten();
        // Codex can report subscription windows for either credential owner.
        // The other providers still report usage only for the install's login.
        if (owner.is_none() || is_codex) && !plan_usage.is_empty() {
            let windows = plan_usage
                .into_values()
                .map(|mut window| {
                    if let Some(fields) = window.as_object_mut() {
                        fields.remove("quotaReached");
                    }
                    window
                })
                .collect();
            self.host.record_plan_usage(&quota_key, windows).await;
        }
        // The vendor said its subscription allowance is spent: the next
        // run would fail, so the quota is marked now, until the reported reset.
        let allowance_spent = codex_confirmed_reset.is_some()
            || allowance
                .as_ref()
                .and_then(|a| a.get("usedPercent"))
                .and_then(Value::as_f64)
                .is_some_and(|p| p >= 100.0);
        let allowance_resets = codex_confirmed_reset.or_else(|| {
            allowance
                .as_ref()
                .and_then(|a| a.get("resetsAt"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        if allowance_spent {
            self.host
                .mark_exhausted(&quota_key, allowance_resets.clone())
                .await
                .map_err(CliError::plain)?;
        }
        session_writes.settle().await;

        let generation = self.lock().turn.generation.clone();
        let save = |id: &str, ack: Option<&Cursor>| {
            let mut rec = json!({ "id": id, "fingerprint": fingerprint, "lastUsedAt": now_iso(),
                "generation": generation, "ownerAgentId": setup.agent_id });
            if let Some(a) = ack {
                rec["acknowledged"] = json!(a);
            }
            if let Some(m) = &resolved.model_name {
                rec["modelName"] = json!(m);
            }
            if let Some(o) = &owner_id {
                rec["credentialOwner"] = json!(o);
            }
            rec
        };
        let owns = |s: &StoreKey| s.owned(&setup.session_id, &setup.agent_id);
        if let Some(s) = store.as_ref().filter(|s| !s.root && owns(s)) {
            let confirmed = captured_vendor_id.clone().or_else(|| {
                vendor_session_started
                    .then(|| resume.as_ref().map(|r| r.id.clone()))
                    .flatten()
            });
            let hit_turn_limit = run_error
                .as_deref()
                .is_some_and(|e| matches(&TURN_LIMIT, e));
            if budget_exceeded {
                if let Err(err) = self
                    .host
                    .set_cli_session(&setup.session_id, &s.key, None)
                    .await
                {
                    tracing::warn!(%err, "Failed to drop over-budget CLI session id");
                }
            } else if (aborted || hit_turn_limit)
                && let Some(id) = confirmed.filter(|i| !i.is_empty())
                && let Err(err) = self
                    .host
                    .set_cli_session(&setup.session_id, &s.key, Some(save(&id, None)))
                    .await
            {
                tracing::warn!(%err, "Failed to store stopped CLI session id");
            }
        }
        commentary.settle().await;

        if budget_exceeded {
            let (used, cap) = (self.lock().billable, setup.max_token_budget);
            let message = octipus_agent::swarm::ChildError::Budget {
                agent_id: setup.agent_id.clone(),
                used,
                cap,
                projected: None,
            }
            .to_string();
            return Err(CliError {
                message,
                kind: CliErrorKind::Budget { used, cap },
                diagnostics: None,
            });
        }
        if aborted {
            return Ok(if text.is_empty() {
                "Task was stopped. Would you like to adjust the request or start something new?"
                    .into()
            } else {
                text
            });
        }
        let mut run_error = run_error;
        if !stderr.is_empty() || run_error.is_some() {
            let (s, r) = self.host.redact(stderr, run_error).await.map_err(|_| {
                CliError::plain(
                    "CLI failure diagnostics withheld: credential redaction is unavailable",
                )
            })?;
            stderr = s;
            run_error = r;
            self.lock().run_error.clone_from(&run_error);
        }
        let diagnostics =
            Self::diagnostics(code, signal.as_deref(), &stderr, owner_id.as_deref(), tool);
        let failed = code != Some(0) || signal.is_some() || run_error.is_some();
        let evidence = format!("{stderr}\n{}", run_error.as_deref().unwrap_or_default());
        if failed && (allowance_spent || tool.is_quota_error(&evidence)) {
            let resets_at = if allowance_spent {
                allowance_resets.clone()
            } else {
                None
            }
            .or_else(|| provider_reset_at(&evidence))
            .or(codex_observed_reset);
            if !allowance_spent {
                self.host
                    .mark_exhausted(&quota_key, resets_at.clone())
                    .await
                    .map_err(CliError::plain)?;
            }
            return Err(CliError {
                message: format!("Quota exhausted for {}: {evidence}", tool.name),
                kind: CliErrorKind::Quota {
                    provider: tool.quota_provider.into(),
                    resets_at,
                },
                diagnostics: Some(diagnostics),
            });
        }
        let errored = run_error.is_some() || code.is_some_and(|c| c != 0);
        // The dead-session check comes before the run-error rejection: Claude
        // reports a stale id on both channels.
        if !opts.force_cold
            && errored
            && let Some(r) = &resume
            && matches(&DEAD_SESSION, &evidence)
        {
            if let Some(s) = &store {
                self.host
                    .set_cli_session(&setup.session_id, &s.key, None)
                    .await
                    .map_err(CliError::plain)?;
            }
            tracing::warn!(
                adapter,
                id = r.id,
                "Vendor CLI session is gone — retrying cold with the full prompt"
            );
            self.lock().run_error = None;
            return self
                .execute_cli(ExecOpts {
                    force_cold: true,
                    tightened: false,
                })
                .await;
        }
        if !opts.tightened && errored && matches(&PROMPT_TOO_LONG, &evidence) {
            if let Some(s) = store.as_ref().filter(|s| owns(s))
                && let Err(err) = self
                    .host
                    .set_cli_session(&setup.session_id, &s.key, None)
                    .await
            {
                tracing::warn!(%err, "Failed to drop overflowing CLI session id");
            }
            tracing::warn!(
                adapter,
                resumed = resuming,
                "CLI prompt did not fit the model context — retrying cold on a shorter transcript"
            );
            self.lock().run_error = None;
            return self
                .execute_cli(ExecOpts {
                    force_cold: true,
                    tightened: true,
                })
                .await;
        }
        if let Some(e) = run_error {
            return Err(CliError {
                message: e,
                kind: CliErrorKind::Plain,
                diagnostics: Some(diagnostics),
            });
        }
        if code != Some(0) || signal.is_some() {
            return Err(CliError {
                message: exit_failure(&binary, code, signal.as_deref(), &stderr),
                kind: CliErrorKind::Plain,
                diagnostics: Some(diagnostics),
            });
        }
        let vendor_id = captured_vendor_id
            .or_else(|| resume.as_ref().map(|r| r.id.clone()))
            .filter(|i| !i.is_empty());
        if let (Some(s), Some(id)) = (store.as_ref().filter(|s| owns(s)), vendor_id) {
            let ack = self
                .lock()
                .turn
                .user_cursor
                .clone()
                .or(previously_acknowledged);
            self.host
                .set_cli_session(&setup.session_id, &s.key, Some(save(&id, ack.as_ref())))
                .await
                .map_err(CliError::plain)?;
        }
        let masked = if secrets.is_empty() {
            text
        } else {
            redact_credential_data(&Value::String(text.clone()), &secrets)
                .as_str()
                .map_or(text, str::to_owned)
        };
        Ok(if masked.is_empty() {
            "(no response)".into()
        } else {
            masked
        })
    }
}

/// Removes a launch file when the invocation ends.
struct PathGuard(Option<PathBuf>);

impl Drop for PathGuard {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            // ponytail: best effort, as Node's launch cleanup.
            let _ = std::fs::remove_dir_all(p).or_else(|_| std::fs::remove_file(p));
        }
    }
}

/// Disposes a run's muse home however the invocation ends (`launchCleanup`).
struct MuseGuard(Option<PathBuf>, Env, PathBuf);

impl Drop for MuseGuard {
    fn drop(&mut self) {
        if let Some(home) = &self.0 {
            dispose_muse_home(home, &self.1, &self.2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_personal_chatgpt_quota_does_not_block_the_same_users_api_key() {
        let subscription = CredentialOwner {
            user_id: "owner".into(),
            token: None,
        };
        let api = CredentialOwner {
            user_id: "owner".into(),
            token: Some("example".into()),
        };
        assert_eq!(
            cli_quota_key("codex-cli", Some(&subscription)),
            "codex-cli:chatgpt:user:owner"
        );
        assert_eq!(
            cli_quota_key("codex-cli", Some(&api)),
            "codex-cli:user:owner"
        );
        assert_eq!(cli_quota_key("codex-cli", None), "codex-cli");
    }

    #[test]
    fn codex_quota_uses_current_account_windows_and_the_latest_reset() {
        let now = "2027-01-01T10:00:00Z".parse().unwrap();
        let mut windows = json!({
            "codex/primary": {"usedPercent": 100, "resetsAt": "2027-01-01T14:00:00+02:00"},
            "codex/secondary": {"usedPercent": 100, "quotaReached": true, "resetsAt": "2027-01-02T00:00:00Z"},
            "codex_other/primary": {"usedPercent": 100, "quotaReached": true, "resetsAt": "2027-02-01T00:00:00Z"},
        }).as_object().unwrap().clone();
        let latest = "2027-01-02T00:00:00.000Z";
        assert_eq!(
            codex_quota_reset(&windows, now, true).as_deref(),
            Some(latest)
        );
        assert_eq!(
            codex_quota_reset(&windows, now, false).as_deref(),
            Some(latest)
        );
        windows["codex/secondary"]["resetsAt"] = json!("2027-01-01T09:00:00Z");
        assert_eq!(codex_quota_reset(&windows, now, true), None);
        assert_eq!(
            codex_quota_reset(&windows, now, false).as_deref(),
            Some("2027-01-01T12:00:00.000Z")
        );
        windows["codex/primary"]["usedPercent"] = json!(42);
        assert_eq!(codex_quota_reset(&windows, now, false), None);
    }

    /// As Codex 0.180.0 writes it when its session file is gone.
    #[test]
    fn a_lost_codex_thread_is_a_dead_session() {
        let stderr = "Error: thread/resume: thread/resume failed: no rollout found for thread id 01980000-0000-7000-8000-000000000001 (code -32600)";
        assert!(matches(&DEAD_SESSION, stderr));
    }

    #[test]
    fn a_full_codex_context_is_too_long() {
        let message = "Codex ran out of room in the model's context window. Start a new thread or clear earlier history before retrying.";
        assert!(matches(&PROMPT_TOO_LONG, message));
    }

    #[test]
    fn scratch_rejects_unsafe_bases() {
        let bad = "Managed temporary directory base is not an owned directory";
        let tmp = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let base = tmp.path().join(format!(
            "octipus-owned-temp-{}",
            rustix::process::getuid().as_raw()
        ));
        std::os::unix::fs::symlink(target.path(), &base).unwrap();
        assert_eq!(Scratch::create(tmp.path()).err().as_deref(), Some(bad));
        assert_eq!(std::fs::read_dir(target.path()).unwrap().count(), 0);
        std::fs::remove_file(&base).unwrap();
        let ok = Scratch::create(tmp.path()).unwrap();
        assert!(ok.dir.is_dir() && ok.dir.starts_with(&base));
        // Foreign owner: `/` belongs to root (meaningless when run as root).
        if rustix::process::getuid().as_raw() != 0 {
            assert_eq!(owned_base(Path::new("/")).err().as_deref(), Some(bad));
        }
    }

    #[test]
    fn a_chat_opened_with_a_slash_command_is_text_to_the_cli() {
        let chat = "/model\n\n[Octipus] No session override set.\n\nimplement the plan";
        assert_eq!(not_a_command(chat.into()), format!("[User] {chat}"));
        assert!(not_a_command("\n /model".into()).starts_with("[User]"));
        assert_eq!(not_a_command("fix a/b".into()), "fix a/b");
    }

    #[test]
    fn cold_history_keeps_checkpoint_and_newest() {
        let parts: Vec<String> = ["[Conversation checkpoint] s", "aaaa", "bbbb", "cccc"]
            .map(String::from)
            .to_vec();
        let kept = bound_cold_history(&parts, 40);
        assert_eq!(kept[0], "[Conversation checkpoint] s");
        assert!(kept[1].contains("2 earlier messages of this conversation are"));
        assert_eq!(kept.last().map(String::as_str), Some("cccc"));
        assert_eq!(bound_cold_history(&parts, 1000), parts);
    }

    #[test]
    fn a_limit_in_plain_words_is_read() {
        let claude = cli_tool_for("cli/claude").unwrap();
        for text in [
            "You've hit your session limit · resets 3:45pm",
            "You've hit your weekly limit · resets Mon 12:00am",
        ] {
            assert!(claude.is_quota_error(text), "{text}");
            assert!(provider_reset_at(text).is_some(), "{text}");
        }
        assert!(!claude.is_quota_error("The file hit the size of the screen"));
        // Wednesday, 14:00 at UTC+1.
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-23T14:00:00+01:00").unwrap();
        let at = |text: &str| spoken_reset(text, &now).map(iso);
        for (text, want) in [
            ("3:45pm", "2026-12-23T14:45:00.000Z"),
            ("2pm", "2026-12-24T13:00:00.000Z"),
            ("12am", "2026-12-23T23:00:00.000Z"),
            ("Mon 12:00am", "2026-12-27T23:00:00.000Z"),
            ("Oct 27th, 2027 9:20 AM", "2027-10-27T08:20:00.000Z"),
            ("Jan 2 at 9am", "2027-01-02T08:00:00.000Z"),
        ] {
            assert_eq!(at(text).as_deref(), Some(want), "{text}");
        }
        for text in ["3pm (America/New_York)", "13pm", "soon", "Feb 30 9am"] {
            assert_eq!(at(text), None, "{text}");
        }
    }

    #[test]
    fn only_clis_with_octipus_tools_only_can_be_the_companion_model() {
        for id in [
            "cli/antigravity",
            "cli/agy",
            "cli/gemini-cli",
            "cli/copilot",
            "cli/github-copilot/gpt-6",
            "cli/muse",
            "cli/muse/large",
            "cli/grok-build",
            "cli/grok",
        ] {
            assert!(companion_capable(id), "{id}");
        }
        for id in [
            "cli/claude",
            "cli/claude-code",
            "cli/codex",
            "cli/vibe",
            "cli/glm",
            "cli/kimi",
            "cli/musex",
            "gpt-4o",
        ] {
            assert!(!companion_capable(id), "{id}");
        }
        assert_eq!(
            companion_capable_names(),
            "Antigravity, Copilot, Muse Code or Grok Build"
        );
    }

    /// The web picker's copy of the model ids must match the table.
    #[test]
    fn the_web_picker_lists_the_same_cli_model_ids() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../src/shared/cli-capabilities.ts"
        );
        let source = std::fs::read_to_string(path).unwrap();
        let start = source
            .find("OCTIPUS_TOOLS_ONLY_CLI_MODELS")
            .expect("the constant exists");
        // The array literal after `= [`, not the `string[]` of its type.
        let list = &source[start..];
        let list = &list[list.find("= [").unwrap() + 3..];
        let list = &list[..list.find(']').unwrap()];
        let mut web: Vec<&str> = list
            .split(',')
            .map(|s| s.trim().trim_matches('\''))
            .filter(|s| !s.is_empty())
            .collect();
        let mut table: Vec<&str> = CLI_TOOLS
            .iter()
            .filter(|t| t.octipus_tools_only)
            .flat_map(|t| t.patterns.iter().copied())
            .collect();
        web.sort_unstable();
        table.sort_unstable();
        assert_eq!(web, table);
    }

    #[test]
    fn tool_table_effort_and_reset() {
        assert_eq!(
            cli_tool_for("cli/claude-code/opus").map(|t| t.name),
            Some("Claude Code")
        );
        assert!(cli_tool_for("cli/claudex").is_none());
        assert!(
            cli_tool_for("cli/codex")
                .is_some_and(|t| t.is_quota_error("You've hit your usage limit"))
        );
        let s = CliSettings {
            extra_args: Some(vec!["--effort".into(), "low".into(), "--effort=max".into()]),
            ..CliSettings::default()
        };
        assert_eq!(
            configured_cli_effort(&s, "Claude Code").as_deref(),
            Some("max")
        );
        assert_eq!(
            provider_reset_at("limit. Try again at 2026-12-01T00:00:00Z.").as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    /// Copilot signs in with `GH_TOKEN` or `GITHUB_TOKEN` if it sees one.
    #[test]
    fn copilot_gets_only_the_token_meant_for_it() {
        let set = |k: &str| (k.to_owned(), "x".to_owned());
        let process = vec![
            set("GH_TOKEN"),
            set("GITHUB_TOKEN"),
            set("COPILOT_GITHUB_TOKEN"),
            set("XDG_RUNTIME_DIR"),
        ];
        // Of those, what the child gets; it gets a few things of its own too.
        let keys = |inherit: bool| -> Vec<String> {
            let env = build_child_env("github", &Vec::new(), inherit, &process);
            env.into_iter()
                .map(|(k, _)| k)
                .filter(|k| process.iter().any(|(set, _)| set == k))
                .collect()
        };
        assert_eq!(keys(false), ["XDG_RUNTIME_DIR"]);
        assert_eq!(keys(true), ["XDG_RUNTIME_DIR", "COPILOT_GITHUB_TOKEN"]);
    }
}
