//! `CLIArgumentBuilder` (src/core/cli-adapters.ts) for Claude Code, Codex CLI
//! and Antigravity, with the files a launch needs: the per-agent MCP config
//! that registers the Octipus bridge server, the empty config of a run
//! without a bridge, the locked Claude settings of a space/personal run, and
//! Antigravity's isolated runtime (src/core/agy-cli-runtime.ts).
//!
//! The bridge server's launch is a parameter ([`McpLaunch`]): Node started
//! `node mcp-server/dist/index.js`; the Rust install starts the `octipus-mcp`
//! binary, which serves the bridge when `OCTIPUS_AGENT_URL`/`_KEY` are set.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use octipus_models::js::{number_to_string, stringify, utf16_len};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::parser::{resolve_path, truthy};

/// Seconds a bridged tool call may run before the CLI gives up on it.
pub(crate) const CLI_BRIDGE_TOOL_TIMEOUT_SECONDS: u64 = 7200;
/// How Antigravity names a tool of the `octipus` server it shows in full; the
/// others go through `call_mcp_tool`.
pub const AGY_BRIDGED_PREFIX: &str = "mcp_octipus_";

/// Name of Antigravity's managed custom agent.
pub const AGY_MANAGED_AGENT: &str = "octipus-managed";
/// Claude's native subagent tools; delegation goes through `spawn_child` only.
const CLAUDE_NATIVE_SUBAGENT_TOOLS: [&str; 2] = ["Task", "Agent"];
const CODEX_NATIVE_SUBAGENT_FEATURES: [&str; 2] = ["multi_agent", "multi_agent_v2"];

/// The model row's CLI settings (`CLIAgentConfig`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CliSettings {
    pub model: Option<String>,
    pub session_model_override: bool,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub mcp_config_path: Option<String>,
    pub max_budget_usd: Option<f64>,
    pub extra_args: Option<Vec<String>>,
    pub inherit_api_keys: Option<bool>,
    /// Antigravity only: [`GOOGLE_CLOUD_SIGN_IN`]. Without it the CLI runs on
    /// its login, or on an API key with `inherit_api_keys`.
    pub sign_in: Option<String>,
    /// Set by [`super::cap`], never by a row: the policy file caps this run.
    #[serde(skip)]
    pub capped: bool,
}

/// The `signIn` of an Antigravity row that runs on Google Cloud credentials.
pub const GOOGLE_CLOUD_SIGN_IN: &str = "google-cloud";

impl CliSettings {
    #[must_use]
    pub fn google_cloud(&self) -> bool {
        self.sign_in.as_deref() == Some(GOOGLE_CLOUD_SIGN_IN)
    }

    /// Whether an Antigravity row runs on a Gemini API key.
    #[must_use]
    pub fn gemini_api_key(&self) -> bool {
        self.inherit_api_keys == Some(true) && !self.google_cloud()
    }
}

/// An original image read from the session workspace for this invocation.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliImage {
    pub path: String,
    pub mime_type: String,
    pub data: String,
}

/// A host MCP server Codex would load (`discoverCodexMcpServers`).
#[derive(Debug, Clone, Deserialize)]
pub struct NamedServer {
    pub name: String,
}

/// Run-scoped bridge configuration (`CliRunConnection`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
#[allow(clippy::struct_excessive_bools)] // the JSON shape of `CliRunConnection`
pub struct CliConnection {
    pub images: Vec<CliImage>,
    pub conversation_id: Option<String>,
    pub url: String,
    pub key: String,
    pub plan_mode: bool,
    /// `None` is a non-finite limit (no `--max-turns`).
    pub max_iterations: Option<f64>,
    pub working_directory: Option<String>,
    pub writable_runtime_paths: Vec<String>,
    pub codex_mcp_servers: Option<Vec<NamedServer>>,
    pub shell_guard: bool,
    pub space: bool,
    pub personal: bool,
    /// Version reported by the configured local Antigravity executable.
    #[serde(skip)]
    pub antigravity_version: Option<String>,
    /// Muse Code's isolated config home and workspace (`prepare_muse_home`).
    pub muse: Option<super::vendors::MuseRun>,
}

/// A vendor session to start (`is_first_run`) or resume.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resume {
    pub id: String,
    pub is_first_run: bool,
}

/// How a CLI starts the Octipus MCP bridge server as its stdio child.
#[derive(Debug, Clone)]
pub struct McpLaunch {
    pub command: String,
    pub args: Vec<String>,
}

/// Where the builder writes and what it reads from the environment.
pub struct BuildEnv<'a> {
    /// `os.tmpdir()`.
    pub tmp_dir: PathBuf,
    /// `os.homedir()`.
    pub home: PathBuf,
    pub mcp: McpLaunch,
    /// The shell guard's hook command line (`octipus cli-shell-guard`); a
    /// guarded launch is refused without one.
    pub shell_guard_hook: Option<String>,
    /// `process.env` lookup (model overrides, `ANTIGRAVITY_GEMINI_DIR`).
    pub var: &'a dyn Fn(&str) -> Option<String>,
}

/// One launch request (`build(toolName, prompt, …)`).
pub struct BuildRequest<'a> {
    /// The adapter key (`CLIToolConfig.adapter`).
    pub tool_name: &'a str,
    pub prompt: String,
    pub settings: &'a CliSettings,
    pub system_messages: &'a [String],
    pub system_prompt: Option<&'a str>,
    pub agent_id: Option<&'a str>,
    pub connection: Option<&'a CliConnection>,
    pub resume: Option<&'a Resume>,
    /// The run's remaining token budget (vibe `--max-tokens`).
    pub max_token_budget: Option<f64>,
}

/// A built launch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BuiltCommand {
    pub binary: String,
    pub args: Vec<String>,
    pub stdin_prompt: Option<String>,
    /// Stdin stays open for permission responses (Claude stream-json input).
    pub keep_stdin_open: bool,
    /// Added to the run's environment, in order.
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    /// Removed when the run ends.
    pub cleanup_paths: Vec<PathBuf>,
    /// Muse Code: the turn, written once the session is open (`museTurn`).
    pub muse_turn: Option<String>,
    /// Codex over its app-server: what to open and send (`CodexApp`).
    pub codex_app: Option<super::codex_app::CodexLaunch>,
    /// An agent over the Agent Client Protocol (`AcpClient`).
    pub acp: Option<super::acp::AcpLaunch>,
}

/// `CLI_SPACE_MODES`: the locked mode of an adapter, if it has one.
fn space_mode(adapter: &str) -> Option<&'static str> {
    match adapter {
        "Claude Code" => Some("permission mode default with the stdio permission tool"),
        "Codex CLI" => Some("read-only sandbox"),
        _ => None,
    }
}

fn space_refusal(adapter: &str) -> &'static str {
    match adapter {
        "Muse Code" => {
            "it keeps one login and its session logs in the server account's ~/.config/muse and ~/.local/share/muse, which Octipus cannot yet separate per member or per credential"
        }
        _ => "it has no mode in which its own tools stay behind Octipus's permission checks",
    }
}

/// `assertCliSpaceMode`.
///
/// # Errors
/// The adapter has no shared-space mode.
pub fn assert_cli_space_mode(adapter: &str) -> Result<&'static str, String> {
    space_mode(adapter).ok_or_else(|| {
        format!(
            "{adapter} cannot run in a shared space: {}. Pick an API model or another CLI model.",
            space_refusal(adapter)
        )
    })
}

/// `assertCliPersonalMode`.
///
/// # Errors
/// The adapter cannot run on a personal model.
pub fn assert_cli_personal_mode(adapter: &str) -> Result<&'static str, String> {
    space_mode(adapter).ok_or_else(|| {
        format!(
            "{adapter} cannot run on a personal model: {}.",
            space_refusal(adapter)
        )
    })
}

/// `SCOPED_EXTRA_ARGS`: `(flags, valued options)` a managed run accepts.
/// `(flags, valued options)`.
type ScopedPolicy = (
    &'static [&'static str],
    &'static [(&'static str, &'static [&'static str])],
);

fn scoped_policy(adapter: &str) -> Option<ScopedPolicy> {
    const EFFORT: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    Some(match adapter {
        "Claude Code" => (
            &[
                "--no-session-persistence",
                "--disable-slash-commands",
                "--no-chrome",
            ],
            &[("--effort", EFFORT)],
        ),
        "Codex CLI" => (
            &["--strict-config"],
            &[("--color", &["auto", "always", "never"])],
        ),
        "Mistral Vibe" | "Grok Build" => (&[], &[]),
        "Muse Code" => (
            &[],
            &[(
                "--reasoning-effort",
                &[
                    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
                ],
            )],
        ),
        "Antigravity" => (&["--disable-slash-commands"], &[("--effort", EFFORT)]),
        "Copilot" => (
            &[],
            &[(
                "--reasoning-effort",
                &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
            )],
        ),
        _ => return None,
    })
}

/// The value of `--flag value` or `--flag=value`.
pub(crate) fn extra_value(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().rposition(|a| a.starts_with(flag))?;
    match args[at].split_once('=') {
        Some((_, value)) => Some(value.to_owned()),
        None => args.get(at + 1).cloned(),
    }
}

/// `validateScopedExtraArgs`: only additive options may accompany a managed run.
///
/// # Errors
/// An option outside the adapter's policy (its value is never echoed).
pub fn validate_scoped_extra_args(adapter: &str, args: &[String]) -> Result<(), String> {
    let policy = scoped_policy(adapter);
    let reject = || {
        let allowed = policy.map_or_else(String::new, |(flags, values)| {
            flags
                .iter()
                .copied()
                .chain(values.iter().map(|(k, _)| *k))
                .collect::<Vec<_>>()
                .join(", ")
        });
        let allowed = if allowed.is_empty() {
            "none".into()
        } else {
            allowed
        };
        Err(format!(
            "Unsupported extraArgs for managed {adapter}. Allowed options: {allowed}. Configure model, permissions and budgets through their dedicated settings."
        ))
    };
    let Some((flags, values)) = policy else {
        return if args.is_empty() { Ok(()) } else { reject() };
    };
    let mut i = 0;
    while i < args.len() {
        let argument = &args[i];
        if flags.contains(&argument.as_str()) {
            i += 1;
            continue;
        }
        let (flag, inline) = match argument.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (argument.as_str(), None),
        };
        let Some((_, allowed)) = values.iter().find(|(k, _)| *k == flag) else {
            return reject();
        };
        let value = if inline.is_some() {
            inline
        } else {
            i += 1;
            args.get(i).map(String::as_str)
        };
        if !value.is_some_and(|v| allowed.contains(&v)) {
            return reject();
        }
        i += 1;
    }
    Ok(())
}

/// `resolveClaudePermissionMode`: shared levels or native Claude modes.
///
/// # Errors
/// A value of neither kind.
pub fn resolve_claude_permission_mode(mode: Option<&str>) -> Result<String, String> {
    const NATIVE: [&str; 7] = [
        "default",
        "manual",
        "dontAsk",
        "auto",
        "plan",
        "acceptEdits",
        "bypassPermissions",
    ];
    Ok(match mode {
        None | Some("" | "workspace") => "acceptEdits".into(),
        Some("safe") => "default".into(),
        Some("full") => "bypassPermissions".into(),
        Some(m) if NATIVE.contains(&m) => m.into(),
        Some(m) => {
            return Err(format!(
                "Invalid permissionMode \"{m}\" for Claude Code — use 'safe'|'workspace'|'full' or a native Claude mode ({})",
                NATIVE.join(", ")
            ));
        }
    })
}

/// `resolveCodexSandboxMode`: shared levels or native codex sandboxes.
///
/// # Errors
/// A value of neither kind.
pub fn resolve_codex_sandbox_mode(mode: Option<&str>) -> Result<String, String> {
    const NATIVE: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];
    Ok(match mode {
        None | Some("" | "auto" | "workspace") => "workspace-write".into(),
        Some("safe") => "read-only".into(),
        Some("full") => "danger-full-access".into(),
        Some(m) if NATIVE.contains(&m) => m.into(),
        Some(m) => {
            return Err(format!(
                "Invalid permissionMode \"{m}\" for Codex CLI — use 'safe'|'workspace'|'full' or a native codex sandbox ({})",
                NATIVE.join(", ")
            ));
        }
    })
}

/// `splitClaudeDisallowedTools`: `--disallowedTools` values out of extraArgs.
#[must_use]
pub fn split_claude_disallowed_tools(extra_args: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut disallowed, mut rest) = (Vec::new(), Vec::new());
    let add = |d: &mut Vec<String>, v: &str| {
        d.extend(
            v.split(',')
                .map(|t| octipus_models::js::trim(t).to_owned())
                .filter(|t| !t.is_empty()),
        );
    };
    let mut i = 0;
    while i < extra_args.len() {
        let (flag, inline) = match extra_args[i].split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (extra_args[i].as_str(), None),
        };
        if flag != "--disallowedTools" && flag != "--disallowed-tools" {
            rest.push(extra_args[i].clone());
        } else if let Some(v) = inline {
            add(&mut disallowed, v);
        } else {
            while i + 1 < extra_args.len() && !extra_args[i + 1].starts_with('-') {
                i += 1;
                add(&mut disallowed, &extra_args[i]);
            }
        }
        i += 1;
    }
    (disallowed, rest)
}

/// The UTF-16 offset of `VOLATILE_MARKER` (the per-turn tail of a system prompt).
pub(crate) fn volatile_marker(text: &str) -> Option<usize> {
    static MARKER: LazyLock<regress::Regex> = LazyLock::new(|| {
        regress::Regex::new(r"\n\nCURRENT DATE ?&? ?\/?\s?TIME")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    MARKER.find(text).map(|m| m.start())
}

/// `stableFirst`: every stable system part ahead of every volatile tail.
#[must_use]
pub fn stable_first(parts: &[String]) -> Vec<String> {
    let (mut stable, mut tails) = (Vec::new(), Vec::new());
    for part in parts {
        match volatile_marker(part) {
            None => stable.push(part.clone()),
            Some(at) => {
                if at > 0 {
                    stable.push(part[..at].to_owned());
                }
                tails.push(part[at..].to_owned());
            }
        }
    }
    stable.extend(tails);
    stable
}

pub(crate) fn io_error(context: &str) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{context}: {e}")
}

/// Writes `content` to `path`, created with mode 0600 (`writeFileSync(…, { mode })`).
pub(crate) fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?
        .write_all(content.as_bytes())
}

pub(crate) fn mkdir_private(path: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// `sweepStaleFiles`: removes `prefix*` entries of `dir` older than `max_age`,
/// at most once an hour per directory and prefix (best effort).
pub fn sweep_stale_files(dir: &Path, prefix: &str, max_age: Duration) {
    static LAST: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);
    let key = format!("{}\0{prefix}", dir.display());
    {
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        if last
            .get(&key)
            .is_some_and(|t| t.elapsed() < Duration::from_hours(1))
        {
            return;
        }
        last.insert(key, Instant::now());
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now().checked_sub(max_age);
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let path = entry.path();
        let old = fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|m| cutoff.is_some_and(|c| m < c));
        if old {
            // ponytail: raced with another sweep or already gone; nothing to report.
            let _ = fs::remove_dir_all(&path).or_else(|_| fs::remove_file(&path));
        }
    }
}

impl BuildEnv<'_> {
    pub(crate) fn cli_dir(&self) -> PathBuf {
        self.tmp_dir.join("octipus-cli")
    }

    pub(crate) fn var(&self, name: &str) -> Option<String> {
        (self.var)(name).filter(|v| !v.is_empty())
    }

    /// `(override ? model : undefined) || process.env[…] || model`.
    pub(crate) fn model(&self, settings: &CliSettings, vars: &[&str]) -> Option<String> {
        let model = settings.model.clone().filter(|m| !m.is_empty());
        settings
            .session_model_override
            .then(|| model.clone())
            .flatten()
            .or_else(|| vars.iter().find_map(|v| self.var(v)))
            .or(model)
    }

    /// `getOrCreateMcpConfig`: the per-agent config registering the bridge, 0600.
    fn mcp_config(
        &self,
        agent_id: Option<&str>,
        connection: &CliConnection,
    ) -> Result<String, String> {
        let dir = self.cli_dir();
        let suffix = match agent_id.filter(|a| !a.is_empty()) {
            Some(id) => id.to_owned(),
            None => hex_random(6),
        };
        let path = dir.join(format!("mcp-config-{suffix}.json"));
        let config = json!({ "mcpServers": { "octipus": {
            "command": self.mcp.command, "args": self.mcp.args,
            "env": { "OCTIPUS_AGENT_URL": connection.url, "OCTIPUS_AGENT_KEY": connection.key },
        } } });
        fs::create_dir_all(&dir).map_err(io_error("Cannot create the CLI config directory"))?;
        sweep_stale_files(&dir, "mcp-config-", Duration::from_hours(7 * 24));
        let text = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
        write_private(&path, &text).map_err(io_error("Cannot write the CLI MCP config"))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// `getEmptyMcpConfigPath`: `{"mcpServers":{}}` for a run without a bridge.
    fn empty_mcp_config(&self) -> Result<String, String> {
        let dir = self.cli_dir();
        fs::create_dir_all(&dir).map_err(io_error("Cannot create the CLI config directory"))?;
        let path = dir.join("mcp-config-empty.json");
        write_private(&path, r#"{"mcpServers":{}}"#)
            .map_err(io_error("Cannot write the CLI MCP config"))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// The guard's hook command, or the refusal of a guarded launch without one.
    fn hook(&self) -> Result<&str, String> {
        self.shell_guard_hook.as_deref().filter(|hook| !hook.trim().is_empty()).ok_or_else(|| {
            "The CLI shell guard hook is not configured; turn agent.cliShellGuard off or start the run from the octipus binary.".into()
        })
    }

    /// `getClaudeShellGuardSettingsPath`: a `--settings` layer adding only the guard hook.
    fn claude_shell_guard_settings(&self) -> Result<String, String> {
        let dir = self.cli_dir();
        fs::create_dir_all(&dir).map_err(io_error("Cannot create the CLI config directory"))?;
        let path = dir.join("claude-shell-guard.json");
        let settings = json!({ "hooks": super::shell_guard::claude_hooks(self.hook()?) });
        fs::write(&path, stringify(&settings))
            .map_err(io_error("Cannot write the Claude shell guard settings"))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// `getClaudeSpaceSettingsPath(shellGuard)`: the locked settings of a space run.
    fn claude_space_settings(&self, shell_guard: bool) -> Result<String, String> {
        let dir = self.cli_dir();
        fs::create_dir_all(&dir).map_err(io_error("Cannot create the CLI config directory"))?;
        let path = dir.join(if shell_guard {
            "claude-space-guarded.json"
        } else {
            "claude-space.json"
        });
        let hooks = if shell_guard {
            super::shell_guard::claude_hooks(self.hook()?)
        } else {
            json!({})
        };
        let settings = json!({
            "permissions": { "allow": [], "defaultMode": "default", "disableBypassPermissionsMode": "disable" },
            "enableAllProjectMcpServers": false,
            "hooks": hooks,
        });
        write_private(&path, &stringify(&settings))
            .map_err(io_error("Cannot write the Claude space settings"))?;
        Ok(path.to_string_lossy().into_owned())
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

pub(crate) fn hex_random(bytes: usize) -> String {
    hex(&uuid::Uuid::new_v4().as_bytes()[..bytes])
}

fn locked(connection: Option<&CliConnection>) -> bool {
    connection.is_some_and(|c| c.space || c.personal)
}

/// `CLIArgumentBuilder.build` for the ported adapters.
///
/// # Errors
/// Node's refusals (scoped extra args, space/personal modes, invalid
/// permission modes, a missing bridge) and file errors writing the configs.
pub fn build(env: &BuildEnv<'_>, req: BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let BuildRequest {
        tool_name,
        mut prompt,
        settings,
        connection,
        ..
    } = req;
    if let Some(c) = connection
        && !c.images.is_empty()
        && !matches!(tool_name, "Claude Code" | "Codex CLI" | "Muse Code")
    {
        prompt.push_str(
            "\n\nOriginal image attachments (inspect with your native image-reading tool):\n",
        );
        let paths: Vec<String> = c.images.iter().map(|i| stringify(&json!(i.path))).collect();
        prompt.push_str(&paths.join("\n"));
    }
    if let Some(c) = connection {
        validate_scoped_extra_args(
            tool_name,
            settings.extra_args.as_deref().unwrap_or_default(),
        )?;
        if c.space {
            assert_cli_space_mode(tool_name)?;
        }
        if c.personal {
            assert_cli_personal_mode(tool_name)?;
        }
    }
    let lowered = super::cap::current()
        .map(|cap| super::cap::lower(tool_name, settings, cap))
        .transpose()?;
    let settings = lowered.as_ref().unwrap_or(settings);
    let req = BuildRequest {
        prompt,
        settings,
        ..req
    };
    let built = match tool_name {
        "Claude Code" => build_claude(env, req),
        "Codex CLI" => build_codex(env, req),
        "Antigravity" => build_antigravity(env, req),
        "Copilot" => super::vendors::build_copilot(env, &req),
        "Grok Build" => super::vendors::build_grok(env, &req),
        "Mistral Vibe" => super::vendors::build_vibe(env, &req),
        "Muse Code" => super::vendors::build_muse(env, &req),
        other => Err(format!("Unknown CLI tool: {other}")),
    }?;
    if let Err(why) = fits_command_line(tool_name, &built.args) {
        // They hold the run's bridge key.
        let written = launch_files(&built, connection.is_some());
        for path in built.cleanup_paths.iter().chain(&written) {
            let removed = if path.is_dir() {
                fs::remove_dir_all(path)
            } else {
                fs::remove_file(path)
            };
            if let Err(err) = removed {
                tracing::warn!(%err, path = %path.display(), "CLI run files were not removed");
            }
        }
        return Err(why);
    }
    Ok(built)
}

/// What [`build`] wrote for this launch alone beside `cleanup_paths`, and its
/// caller removes: the per-launch `VIBE_HOME` and, for a `bridged` run, the
/// MCP config.
pub(super) fn launch_files(built: &BuiltCommand, bridged: bool) -> Vec<PathBuf> {
    let home = built.env.iter().find(|(k, _)| k == "VIBE_HOME");
    let config = built.args.iter().position(|a| a == "--mcp-config");
    let config = config
        .filter(|_| bridged)
        .and_then(|i| built.args.get(i + 1));
    home.map(|(_, v)| v)
        .into_iter()
        .chain(config)
        .map(PathBuf::from)
        .collect()
}

/// The longest argument Linux passes to a program (`MAX_ARG_STRLEN`), without
/// the byte that ends it.
const MAX_ARG_BYTES: usize = 128 * 1024 - 1;

/// Refuse a launch the system would refuse with "Argument list too long".
fn fits_command_line(tool_name: &str, args: &[String]) -> Result<(), String> {
    let longest = args.iter().map(String::len).max().unwrap_or_default();
    if longest <= MAX_ARG_BYTES {
        return Ok(());
    }
    Err(format!(
        "The prompt is too long for {tool_name}: it takes less than 128 KB at once, and this is {} KB. Shorten the workspace instructions, the persona, the selected skills or the message, or choose an API model.",
        longest.div_ceil(1024)
    ))
}

#[allow(clippy::too_many_lines)] // one adapter, flag by flag as Node
fn build_claude(env: &BuildEnv<'_>, req: BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let BuildRequest {
        mut prompt,
        settings,
        system_messages,
        agent_id,
        connection,
        resume,
        ..
    } = req;
    let resumed = resume.filter(|r| !r.is_first_run);
    if resumed.is_some() && !system_messages.is_empty() {
        // A resumed turn replays the first turn's system prompt; the volatile
        // tail (date, memory, security reminder) rides on the user message.
        let joined = system_messages.join("\n");
        let volatile = match volatile_marker(&joined) {
            Some(at) => &joined[at..],
            None => &joined,
        };
        let volatile = octipus_models::js::trim(volatile);
        if !volatile.is_empty() {
            prompt = format!("{volatile}\n\n---\n\n{prompt}");
        }
    }
    let mut args: Vec<String> = vec!["-p".into()];
    if connection.is_none() {
        args.push(prompt.clone());
    }
    args.extend(["--verbose", "--output-format", "stream-json"].map(String::from));
    if let Some(r) = resume {
        args.push(
            if r.is_first_run {
                "--session-id"
            } else {
                "--resume"
            }
            .into(),
        );
        args.push(r.id.clone());
    }
    let mode = if connection.is_some_and(|c| c.plan_mode) {
        "plan".to_owned()
    } else if locked(connection) {
        "default".to_owned()
    } else {
        resolve_claude_permission_mode(settings.permission_mode.as_deref())?
    };
    args.extend(["--permission-mode".into(), mode]);
    if let Some(effort) = settings.effort.as_ref().filter(|e| !e.is_empty()) {
        args.extend(["--effort".into(), effort.clone()]);
    }
    if let Some(model) = env.model(settings, &["CLAUDE_MODEL"]) {
        args.extend(["--model".into(), model]);
    }
    if !system_messages.is_empty() && resumed.is_none() {
        args.extend(["--append-system-prompt".into(), system_messages.join("\n")]);
    }
    let mcp_config = match connection {
        Some(c) => Some(env.mcp_config(agent_id, c)?),
        None => match settings.mcp_config_path.as_ref().filter(|p| !p.is_empty()) {
            Some(p) => Some(p.clone()),
            None => Some(env.empty_mcp_config()?),
        },
    };
    args.push("--strict-mcp-config".into());
    if let Some(c) = connection {
        if let Some(n) = c.max_iterations.filter(|n| n.is_finite()) {
            args.extend(["--max-turns".into(), number_to_string(n)]);
        }
        args.extend(
            [
                "--input-format",
                "stream-json",
                "--replay-user-messages",
                "--permission-prompt-tool",
                "stdio",
            ]
            .map(String::from),
        );
    }
    if let Some(path) = mcp_config {
        args.extend(["--mcp-config".into(), path]);
    }
    if let Some(tools) = settings.allowed_tools.as_ref().filter(|t| !t.is_empty())
        && !locked(connection)
    {
        args.push("--allowedTools".into());
        args.extend(tools.iter().cloned());
    }
    if let Some(usd) = settings.max_budget_usd {
        args.extend(["--max-budget-usd".into(), number_to_string(usd)]);
    }
    let (disallowed, rest) =
        split_claude_disallowed_tools(settings.extra_args.as_deref().unwrap_or_default());
    let mut merged: Vec<String> = Vec::new();
    for t in disallowed
        .into_iter()
        .chain(CLAUDE_NATIVE_SUBAGENT_TOOLS.map(String::from))
    {
        if !merged.contains(&t) {
            merged.push(t);
        }
    }
    args.extend(["--disallowedTools".into(), merged.join(",")]);
    let guarded = connection.is_some_and(|c| c.shell_guard);
    // Capped too: a settings file of the account or the project can allow
    // tools past the mode.
    if locked(connection) || settings.capped {
        args.extend([
            "--setting-sources=".into(),
            "--settings".into(),
            env.claude_space_settings(guarded)?,
        ]);
    } else if guarded {
        args.extend(["--settings".into(), env.claude_shell_guard_settings()?]);
    }
    args.extend(rest);
    let stdin_prompt = connection.map(|c| {
        let content = if c.images.is_empty() {
            json!(prompt)
        } else {
            let mut blocks = vec![json!({ "type": "text", "text": prompt })];
            blocks.extend(c.images.iter().map(|i| {
                json!({ "type": "image", "source": { "type": "base64", "media_type": i.mime_type, "data": i.data } })
            }));
            Value::Array(blocks)
        };
        stringify(&json!({ "type": "user", "message": { "role": "user", "content": content } })) + "\n"
    });
    Ok(BuiltCommand {
        binary: "claude".into(),
        args,
        keep_stdin_open: connection.is_some(),
        env: if connection.is_some() {
            vec![(
                "MCP_TOOL_TIMEOUT".into(),
                (CLI_BRIDGE_TOOL_TIMEOUT_SECONDS * 1000).to_string(),
            )]
        } else {
            Vec::new()
        },
        stdin_prompt,
        ..BuiltCommand::default()
    })
}

fn json_str(s: &str) -> String {
    stringify(&json!(s))
}

/// The instructions and the prompt in one text. A resumed thread has the
/// instructions already and gets only their per-turn tail.
fn codex_prompt(system: Option<&str>, resumed: bool, prompt: &str) -> String {
    let system = system.unwrap_or_default();
    let instructions = match (resumed, volatile_marker(system)) {
        (true, Some(at)) => &system[at..],
        (true, None) => "",
        (false, _) => system,
    };
    [instructions, prompt]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n---\n\n")
}

/// The run's bridge server name, and the host's own servers to switch off.
fn codex_namespace(c: &CliConnection) -> Result<(String, &[NamedServer]), String> {
    let Some(configured) = c.codex_mcp_servers.as_ref() else {
        return Err("Scoped Codex launch requires discovered MCP configuration; refusing to launch an unscoped CLI run".into());
    };
    let seed = c.conversation_id.as_deref().unwrap_or(&c.url);
    let hex = hex(&Sha256::digest(seed.as_bytes()));
    let namespace = format!("octipus_run_{}", &hex[..16]);
    if configured.iter().any(|s| s.name == namespace) {
        return Err("Octipus MCP namespace conflicts with host configuration".into());
    }
    Ok((namespace, configured))
}

/// The thread settings of a run over `codex app-server`: what [`build_codex`]
/// passes to `codex exec` as flags.
fn codex_app_launch(
    env: &BuildEnv<'_>,
    c: &CliConnection,
    settings: &CliSettings,
    sandbox: &str,
    model: Option<String>,
) -> Result<super::codex_app::CodexLaunch, String> {
    let (namespace, configured) = codex_namespace(c)?;
    let mut servers: Map<String, Value> = configured
        .iter()
        .map(|s| (s.name.clone(), json!({ "enabled": false })))
        .collect();
    servers.insert(
        namespace,
        json!({ "command": env.mcp.command, "args": env.mcp.args,
            "env_vars": ["OCTIPUS_AGENT_URL", "OCTIPUS_AGENT_KEY"],
            "default_tools_approval_mode": "approve",
            "tool_timeout_sec": CLI_BRIDGE_TOOL_TIMEOUT_SECONDS }),
    );
    let features: Map<String, Value> = CODEX_NATIVE_SUBAGENT_FEATURES
        .iter()
        .map(|f| ((*f).to_owned(), json!(false)))
        .collect();
    let mut config = json!({ "mcp_servers": servers, "features": features });
    if sandbox == "workspace-write" && !locked(Some(c)) && !c.writable_runtime_paths.is_empty() {
        config["sandbox_workspace_write"] = json!({ "writable_roots": c.writable_runtime_paths });
    }
    if let Some(effort) = settings.effort.as_ref().filter(|e| !e.is_empty()) {
        config["model_reasoning_effort"] = json!(effort);
    }
    if c.shell_guard {
        // The app-server ignores `--dangerously-bypass-hook-trust` and then
        // skips the untrusted hook; this key is the same switch.
        config["bypass_hook_trust"] = json!(true);
        config["hooks"] = json!({ "PreToolUse": [{
            "matcher": super::shell_guard::SHELL_GUARD_TOOL_MATCHER,
            "hooks": [{ "type": "command", "command": env.hook()? }] }] });
    }
    let mut thread = Map::new();
    // A native escalation may be approved only in an unlocked workspace-write
    // run. Read-only and isolated runs use the scoped bridge for approvals.
    let approval = if sandbox == "workspace-write" && !locked(Some(c)) {
        "on-request"
    } else {
        "never"
    };
    thread.insert("approvalPolicy".into(), json!(approval));
    thread.insert("sandbox".into(), json!(sandbox));
    thread.insert("config".into(), config);
    if let Some(cwd) = &c.working_directory {
        thread.insert("cwd".into(), json!(cwd));
    }
    if let Some(model) = model {
        thread.insert("model".into(), json!(model));
    }
    Ok(super::codex_app::CodexLaunch {
        resume: None,
        thread,
        input: c
            .images
            .iter()
            .map(|i| json!({ "type": "localImage", "path": i.path }))
            .collect(),
        open_limit: Some(super::codex_app::OPEN_LIMIT),
    })
}

#[allow(clippy::too_many_lines)] // one adapter, flag by flag as Node
fn build_codex(env: &BuildEnv<'_>, req: BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let BuildRequest {
        prompt,
        settings,
        system_prompt,
        connection,
        resume,
        ..
    } = req;
    let model = env.model(settings, &["CODEX_MODEL"]);
    let sandbox = if connection.is_some_and(|c| c.plan_mode) || locked(connection) {
        "read-only".to_owned()
    } else {
        resolve_codex_sandbox_mode(settings.permission_mode.as_deref())?
    };
    let resumed = resume.filter(|r| !r.is_first_run);
    if let Some(c) = connection
        && env.var("OCTIPUS_CODEX_TRANSPORT").as_deref() != Some("exec")
    {
        let input = codex_prompt(system_prompt, resumed.is_some(), &prompt);
        let extra = settings.extra_args.iter().flatten();
        let mut launch = codex_app_launch(env, c, settings, &sandbox, model)?;
        launch.resume = resumed.map(|r| r.id.clone());
        launch
            .input
            .insert(0, json!({ "type": "text", "text": input }));
        launch
            .thread
            .insert("ephemeral".into(), json!(resume.is_none()));
        return Ok(BuiltCommand {
            binary: "codex".into(),
            args: std::iter::once("app-server".to_owned())
                // The other allowed flag, `--color`, is for `exec` only.
                .chain(extra.filter(|a| *a == "--strict-config").cloned())
                .collect(),
            codex_app: Some(launch),
            ..BuiltCommand::default()
        });
    }
    let mut args: Vec<String> = match resumed {
        Some(r) => vec!["exec".into(), "resume".into(), r.id.clone()],
        None => vec!["exec".into()],
    };
    args.extend(["--skip-git-repo-check".into(), "--json".into()]);
    if resume.is_none() {
        args.push("--ephemeral".into());
    }
    // `codex exec resume` takes no --sandbox; the config override works on both.
    if resumed.is_some() {
        args.extend(["-c".into(), format!("sandbox_mode=\"{sandbox}\"")]);
    } else {
        args.extend(["--sandbox".into(), sandbox.clone()]);
    }
    if let Some(c) = connection.filter(|c| {
        sandbox == "workspace-write" && !locked(Some(c)) && !c.writable_runtime_paths.is_empty()
    }) {
        args.extend([
            "-c".into(),
            format!(
                "sandbox_workspace_write.writable_roots={}",
                stringify(&json!(c.writable_runtime_paths))
            ),
        ]);
    }
    for feature in CODEX_NATIVE_SUBAGENT_FEATURES {
        args.extend(["--disable".into(), feature.into()]);
    }
    if let Some(c) = connection {
        let (namespace, configured) = codex_namespace(c)?;
        let mut servers: Vec<String> = configured
            .iter()
            .map(|s| format!("{}={{enabled=false}}", json_str(&s.name)))
            .collect();
        let launch_args: Vec<String> = env.mcp.args.iter().map(|a| json_str(a)).collect();
        let server = format!(
            "{{ command = {}, args = [{}], env_vars = [\"OCTIPUS_AGENT_URL\", \"OCTIPUS_AGENT_KEY\"], default_tools_approval_mode = \"approve\", tool_timeout_sec = {CLI_BRIDGE_TOOL_TIMEOUT_SECONDS} }}",
            json_str(&env.mcp.command),
            launch_args.join(", ")
        );
        servers.push(format!("{namespace}={server}"));
        args.extend([
            "-c".into(),
            format!("mcp_servers={{{}}}", servers.join(",")),
        ]);
    } else {
        // `-c mcp_servers={}` merges; only skipping config.toml reaches zero servers.
        args.push("--ignore-user-config".into());
    }
    if connection.is_some_and(|c| c.shell_guard) {
        // Hooks from -c are untrusted until reviewed in the TUI, and exec
        // skips untrusted hooks silently, hence the bypass.
        args.extend([
            "--dangerously-bypass-hook-trust".into(),
            "-c".into(),
            format!(
                "hooks.PreToolUse=[{{ matcher = {}, hooks = [{{ type = \"command\", command = {} }}] }}]",
                json_str(super::shell_guard::SHELL_GUARD_TOOL_MATCHER),
                json_str(env.hook()?)
            ),
        ]);
    }
    for image in connection.map_or(&[][..], |c| c.images.as_slice()) {
        args.extend(["--image".into(), image.path.clone()]);
    }
    if let Some(model) = model {
        args.extend(["-c".into(), format!("model={}", json_str(&model))]);
    }
    if let Some(effort) = settings.effort.as_ref().filter(|e| !e.is_empty()) {
        args.extend([
            "-c".into(),
            format!("model_reasoning_effort={}", json_str(effort)),
        ]);
    }
    args.extend(settings.extra_args.iter().flatten().cloned());
    let codex = |args: Vec<String>, stdin_prompt: Option<String>| BuiltCommand {
        binary: "codex".into(),
        args,
        stdin_prompt,
        ..BuiltCommand::default()
    };
    if system_prompt.is_some_and(|s| !s.is_empty()) {
        args.push("-".into());
        let combined = codex_prompt(system_prompt, resumed.is_some(), &prompt);
        return Ok(codex(args, Some(combined)));
    }
    if prompt.contains('\n') || utf16_len(&prompt) > 1024 {
        args.push("-".into());
        return Ok(codex(args, Some(prompt)));
    }
    args.push(prompt);
    Ok(codex(args, None))
}

/// What `agy` reads to run on Google Cloud's application default credentials
/// (<https://antigravity.google/docs/business/authentication>). The run has a
/// private HOME, so the file `gcloud` keeps under the real one is named.
fn google_cloud_env(env: &BuildEnv<'_>) -> Result<Vec<(String, String)>, String> {
    let var = |k: &str| (env.var)(k).filter(|v| !v.is_empty());
    let file = var("GOOGLE_APPLICATION_CREDENTIALS").map_or_else(
        || {
            var("CLOUDSDK_CONFIG")
                .map_or_else(|| env.home.join(".config").join("gcloud"), PathBuf::from)
                .join("application_default_credentials.json")
        },
        PathBuf::from,
    );
    let mut out = vec![("AGY_ADC_AUTH".to_owned(), "true".to_owned())];
    let project = var("GOOGLE_CLOUD_QUOTA_PROJECT").or_else(|| var("GOOGLE_CLOUD_PROJECT"));
    match std::fs::read(&file) {
        Ok(raw) => {
            let credentials: Value = serde_json::from_slice(&raw).map_err(|_| {
                format!(
                    "The Google Cloud credentials in {} are not valid JSON.",
                    file.display()
                )
            })?;
            let named = ["quota_project_id", "project_id"]
                .iter()
                .any(|k| credentials[k].as_str().is_some_and(|p| !p.is_empty()));
            // Without a project `agy` falls back to the service for personal accounts.
            if project.is_none() && !named {
                return Err("Antigravity on Google Cloud needs a project. Set GOOGLE_CLOUD_PROJECT for the Octipus server.".into());
            }
            out.push((
                "GOOGLE_APPLICATION_CREDENTIALS".into(),
                file.to_string_lossy().into_owned(),
            ));
        }
        // On a Google Cloud machine the metadata server has the credentials.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && var("GOOGLE_APPLICATION_CREDENTIALS").is_none() => {}
        Err(e) => {
            return Err(format!(
                "Cannot read the Google Cloud credentials in {}: {e}",
                file.display()
            ));
        }
    }
    if let Some(p) = project {
        out.push(("GOOGLE_CLOUD_QUOTA_PROJECT".into(), p));
    }
    if let Some(l) = var("GOOGLE_CLOUD_LOCATION") {
        out.push(("GOOGLE_CLOUD_LOCATION".into(), l));
    }
    Ok(out)
}

/// The first installed agy release verified to read a private MCP timeout in ACP.
fn agy_managed_timeout_supported(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    let version = [(); 3].map(|()| parts.next().and_then(|part| part.parse::<u32>().ok()));
    if let [Some(major), Some(minor), Some(patch)] = version {
        parts.next().is_none() && [major, minor, patch] >= [1, 6, 4]
    } else {
        false
    }
}

#[allow(clippy::too_many_lines)] // prepareAgyRuntime inlined
fn build_antigravity(env: &BuildEnv<'_>, req: BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let BuildRequest {
        prompt,
        settings,
        system_messages,
        system_prompt,
        connection,
        resume,
        ..
    } = req;
    let Some(c) = connection else {
        return Err("Antigravity requires the scoped Octipus tool bridge".into());
    };
    if settings
        .mcp_config_path
        .as_ref()
        .is_some_and(|p| !p.is_empty())
        || settings
            .allowed_tools
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    {
        return Err(
            "Antigravity uses only this session’s Octipus tools; configure tools on the topic."
                .into(),
        );
    }
    let instructions = if system_messages.is_empty() {
        system_prompt
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default()
    } else {
        system_messages.join("\n\n")
    };
    let mut extra = settings.extra_args.clone().unwrap_or_default();
    if let Some(effort) = settings.effort.as_ref().filter(|e| !e.is_empty()) {
        extra.extend(["--effort".into(), effort.clone()]);
    }
    validate_scoped_extra_args("Antigravity", &extra)?;
    let workspace = c.working_directory.clone().unwrap_or_else(|| {
        std::env::current_dir().map_or_else(|_| "/".into(), |d| d.to_string_lossy().into_owned())
    });
    let here = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let source = resolve_path(
        &here,
        &(env.var)("ANTIGRAVITY_GEMINI_DIR")
            .unwrap_or_else(|| env.home.join(".gemini").to_string_lossy().into_owned()),
    );
    let identity = Sha256::new()
        .chain_update(source.as_bytes())
        .chain_update(b"\0")
        .chain_update(resolve_path(&here, &workspace).as_bytes())
        .finalize();
    let identity = hex(&identity);
    let state = env.home.join(".octipus").join("antigravity").join(identity);
    let cwd = state.join("work");
    let prepare_error = |_| {
        "Cannot prepare isolated Antigravity runtime; check runtime paths and credential-link permissions.".to_owned()
    };
    mkdir_private(&cwd.join(".git")).map_err(prepare_error)?;
    // Link the directory, not the credential files: refresh locks and atomic
    // token replacement keep using the original account store.
    let original_app = Path::new(&source).join("antigravity-cli");
    let app = if original_app.exists() {
        original_app
    } else {
        state.join("unsigned-application")
    };
    if !app.exists() {
        mkdir_private(&app).map_err(prepare_error)?;
    }
    let root = env.cli_dir();
    mkdir_private(&root).map_err(prepare_error)?;
    let home = tempfile::Builder::new()
        .prefix("agy-")
        .rand_bytes(6)
        // mkdtemp's 0700: the home holds the bridge capability.
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(&root)
        .map_err(prepare_error)?;
    let gemini = home.path().join(".gemini");
    let model = env.model(settings, &["ANTIGRAVITY_MODEL", "GEMINI_MODEL"]);
    let cloud = if settings.google_cloud() {
        google_cloud_env(env)?
    } else {
        Vec::new()
    };
    let managed_timeout = c
        .antigravity_version
        .as_deref()
        .is_some_and(agy_managed_timeout_supported);
    let acp = match (env.var)("OCTIPUS_ANTIGRAVITY_TRANSPORT").as_deref() {
        Some("acp") => true,
        None | Some("") => managed_timeout,
        _ => false,
    };
    // ACP's session parameters can't carry the vendor's per-server timeout.
    // Load the bridge from the private configuration instead.
    let mcp_servers = if acp {
        json!([])
    } else {
        json!([{ "name": "octipus", "command": env.mcp.command, "args": env.mcp.args,
            "env": {}, "timeoutSeconds": CLI_BRIDGE_TOOL_TIMEOUT_SECONDS }])
    };
    // Native tools empty: no shell, no native spawning; MCP tools only.
    let definition = json!({ "name": AGY_MANAGED_AGENT, "description": "Execute work using the scoped Octipus tools",
        "mainAgent": true, "subagent": false, "tools": [], "mcpServers": mcp_servers });
    let settings_path = home.path().join("settings.json");
    let agent_settings = json!({ "toolPermission": "always-proceed", "model": "",
        "modelProvider": if settings.gemini_api_key() { "gemini" } else { "" },
        "customModelsConfig": {}, "agentMode": "", "disableSlashCommands": true,
        "artifactReviewPolicy": "always-proceed", "notifications": false, "statusLine": false, "title": false,
        "permissions": { "allow": [], "ask": [],
            "deny": ["command(*)", "read_file(*)", "write_file(*)", "read_url(*)", "execute_url(*)"] } });
    let written = mkdir_private(&gemini.join("config").join("agents"))
        .and_then(|()| std::os::unix::fs::symlink(&app, gemini.join("antigravity-cli")))
        .and_then(|()| {
            write_private(
                &gemini
                    .join("config")
                    .join("agents")
                    .join(format!("{AGY_MANAGED_AGENT}.md")),
                &format!("---\n{}\n---\n{instructions}\n", stringify(&definition)),
            )
        })
        .and_then(|()| {
            if acp && managed_timeout {
                write_private(
                    &gemini.join("config").join("mcp_config.json"),
                    &stringify(&json!({ "mcpServers": { "octipus": {
                        "command": env.mcp.command,
                        "args": env.mcp.args,
                        "env": { "OCTIPUS_AGENT_URL": c.url, "OCTIPUS_AGENT_KEY": c.key },
                        "timeoutSeconds": CLI_BRIDGE_TOOL_TIMEOUT_SECONDS
                    } } })),
                )
            } else {
                Ok(())
            }
        })
        .and_then(|()| write_private(&settings_path, &stringify(&agent_settings)));
    written.map_err(prepare_error)?;
    let home = home.keep();
    let home_str = home.to_string_lossy().into_owned();
    let mut launch_env = vec![
        ("HOME".into(), home_str.clone()),
        ("USERPROFILE".into(), home_str),
        (
            "XDG_CONFIG_HOME".into(),
            home.join(".config").to_string_lossy().into_owned(),
        ),
        (
            "ANTIGRAVITY_GEMINI_DIR".into(),
            gemini.to_string_lossy().into_owned(),
        ),
        ("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "1".into()),
        ("OCTIPUS_AGENT_URL".into(), c.url.clone()),
        ("OCTIPUS_AGENT_KEY".into(), c.key.clone()),
    ];
    launch_env.extend(cloud);
    if acp {
        let server = if managed_timeout {
            json!([])
        } else {
            // Older versions can still opt into ACP with the original
            // adapter's background wait within the vendor's 3-minute limit.
            json!([{ "name": "octipus", "command": env.mcp.command, "args": env.mcp.args,
                "env": [{ "name": "OCTIPUS_AGENT_URL", "value": c.url },
                    { "name": "OCTIPUS_AGENT_KEY", "value": c.key },
                    { "name": "OCTIPUS_AGENT_CALL_LIMIT_SECONDS",
                        "value": super::acp::CALL_LIMIT.as_secs().to_string() }] }])
        };
        return Ok(BuiltCommand {
            binary: "agy".into(),
            args: ["acp", "--agent", AGY_MANAGED_AGENT]
                .map(String::from)
                .to_vec(),
            env: launch_env,
            cwd: Some(cwd.clone()),
            cleanup_paths: vec![home],
            acp: Some(super::acp::AcpLaunch {
                flavor: &super::acp::ANTIGRAVITY,
                resume: resume.filter(|r| !r.is_first_run).map(|r| r.id.clone()),
                session: [
                    ("cwd".to_owned(), json!(cwd)),
                    ("mcpServers".to_owned(), server),
                ]
                .into_iter()
                .collect(),
                auth_method: settings.gemini_api_key().then_some("gemini-api-key"),
                model,
                effort: extra_value(&extra, "--effort"),
                prompt,
                open_limit: Some(super::codex_app::OPEN_LIMIT),
            }),
            ..BuiltCommand::default()
        });
    }
    let mut args: Vec<String> = [
        "--settings",
        &settings_path.to_string_lossy(),
        "--agent",
        AGY_MANAGED_AGENT,
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--dangerously-skip-permissions",
        "--disable-slash-commands",
    ]
    .map(String::from)
    .to_vec();
    if let Some(model) = model {
        args.extend(["--model".into(), model]);
    }
    if let Some(r) = resume.filter(|r| !r.is_first_run) {
        args.extend(["--conversation".into(), r.id.clone()]);
    }
    args.extend(
        extra
            .into_iter()
            .filter(|a| a != "--disable-slash-commands"),
    );
    Ok(BuiltCommand {
        binary: "agy".into(),
        args,
        stdin_prompt: Some(
            stringify(&json!({ "event": "user", "message": { "content": prompt } })) + "\n",
        ),
        keep_stdin_open: false,
        env: launch_env,
        cwd: Some(cwd),
        cleanup_paths: vec![home],
        ..BuiltCommand::default()
    })
}

/// Whether Antigravity's tool `name` reaches nothing but Octipus's server.
/// `manage_task` cannot be switched off; it lists and stops the background
/// commands of the run, which cannot start any.
#[must_use]
pub fn agy_octipus_tool(name: &str, server: &Value) -> bool {
    match name {
        "call_mcp_tool" | "list_resources" | "read_resource" => server == "octipus",
        "manage_task" => true,
        _ => name.starts_with(AGY_BRIDGED_PREFIX),
    }
}

/// `agyIsolationError`: Antigravity must run the isolated agent in its own
/// directory and call only the scoped Octipus server.
#[must_use]
pub fn agy_isolation_error(
    event: &Value,
    cwd: &Path,
    expected_conversation: Option<&str>,
) -> Option<&'static str> {
    match event.get("event").and_then(Value::as_str) {
        Some("init") => {
            let init = event.get("init");
            let conversation = event.get("conversation_id").and_then(Value::as_str);
            if expected_conversation.is_some_and(|e| conversation != Some(e)) {
                return Some(
                    "Antigravity session not found: the CLI opened a different conversation instead of resuming.",
                );
            }
            let agent_ok = init.and_then(|i| i.get("agent")).and_then(Value::as_str)
                == Some(AGY_MANAGED_AGENT);
            let cwd_ok = init.and_then(|i| i.get("cwd")).and_then(Value::as_str)
                == Some(&*cwd.to_string_lossy());
            if !agent_ok
                || !cwd_ok
                || conversation.is_none_or(|c| octipus_models::js::trim(c).is_empty())
            {
                return Some("Antigravity did not load the isolated Octipus agent.");
            }
            None
        }
        Some("step_update") => {
            let step = event.get("step_update");
            if truthy(step.and_then(|s| s.get("subagent_info"))) {
                return Some("Antigravity attempted native agent spawning outside Octipus.");
            }
            if step
                .and_then(|s| s.get("step_type"))
                .and_then(Value::as_str)
                == Some("tool")
            {
                let server = step.map_or(
                    &Value::Null,
                    |s| &s["tool_info"]["parameters"]["ServerName"],
                );
                let tool = step
                    .and_then(|s| s.get("tool_name"))
                    .and_then(Value::as_str);
                if !tool.is_some_and(|name| agy_octipus_tool(name, server)) {
                    return Some("Antigravity attempted a tool outside the scoped Octipus server.");
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_extra_args_accept_only_policy_options() {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(
            validate_scoped_extra_args("Claude Code", &v(&["--effort", "high", "--no-chrome"]))
                .is_ok()
        );
        assert!(validate_scoped_extra_args("Codex CLI", &v(&["--color=never"])).is_ok());
        let err =
            validate_scoped_extra_args("Codex CLI", &v(&["--sandbox", "danger"])).unwrap_err();
        assert_eq!(
            err,
            "Unsupported extraArgs for managed Codex CLI. Allowed options: --strict-config, --color. Configure model, permissions and budgets through their dedicated settings."
        );
        assert!(
            validate_scoped_extra_args("Nope", &v(&["--x"]))
                .unwrap_err()
                .contains("Allowed options: none.")
        );
        assert!(validate_scoped_extra_args("Claude Code", &v(&["--effort"])).is_err());
    }

    #[test]
    fn antigravity_may_call_only_the_octipus_server() {
        let error = |tool: &str, server: Value| {
            let step = json!({ "event": "step_update", "step_update": { "step_type": "tool",
                "tool_name": tool, "tool_info": { "parameters": { "ServerName": server } } } });
            agy_isolation_error(&step, Path::new("/w"), None)
        };
        assert_eq!(error("call_mcp_tool", json!("octipus")), None);
        assert_eq!(error("mcp_octipus_shell_exec", Value::Null), None);
        assert!(error("call_mcp_tool", json!("github")).is_some());
        assert!(error("mcp_github_search", Value::Null).is_some());
        assert!(error("run_command", json!("octipus")).is_some());
        assert_eq!(error("list_resources", json!("octipus")), None);
        assert!(error("read_resource", json!("github")).is_some());
        assert_eq!(error("manage_task", Value::Null), None);
    }

    #[test]
    fn disallowed_tools_merge_from_every_form() {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let (d, rest) = split_claude_disallowed_tools(&v(&[
            "--disallowedTools",
            "A,B",
            "C",
            "--x",
            "--disallowed-tools=D",
        ]));
        assert_eq!(d, v(&["A", "B", "C", "D"]));
        assert_eq!(rest, v(&["--x"]));
    }

    #[test]
    fn stable_parts_precede_volatile_tails() {
        let parts = ["a\n\nCURRENT DATE/TIME: x".to_owned(), "vault".to_owned()];
        assert_eq!(
            stable_first(&parts),
            ["a", "vault", "\n\nCURRENT DATE/TIME: x"]
        );
    }
}
