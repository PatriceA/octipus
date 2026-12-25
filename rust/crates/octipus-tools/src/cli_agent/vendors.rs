//! The launches of Grok Build (src/core/grok-cli-runtime.ts), Mistral Vibe
//! and Muse Code (src/core/cli-adapters.ts `buildVibeArgs`, `buildMuseArgs`,
//! `prepareMuseHome`), with the isolated homes they read their configuration
//! from. [`super::args::build`] dispatches here.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use octipus_models::js::{normalize, number_to_string, stringify};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::args::{
    BuildEnv, BuildRequest, BuiltCommand, CLI_BRIDGE_TOOL_TIMEOUT_SECONDS, CliConnection,
    extra_value, hex, hex_random, io_error, mkdir_private, validate_scoped_extra_args,
    write_private,
};
use super::toml_js;

/// `path.resolve(p)`: absolute against the cwd, `.` and `..` folded lexically.
fn resolve(p: &Path) -> PathBuf {
    let base = if p.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };
    let mut out = PathBuf::from("/");
    for c in base.components().chain(p.components()) {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// `mkdtemp(<dir>/<prefix>XXXXXX)`: a fresh 0700 directory, kept.
fn mkdtemp(dir: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    Ok(tempfile::Builder::new()
        .prefix(prefix)
        .rand_bytes(6)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)?
        .keep())
}

fn launch_args(env: &BuildEnv<'_>) -> Value {
    json!(env.mcp.args)
}

// ---- Grok Build -------------------------------------------------------------

/// `prepareGrokRuntime`: a managed Grok launch reads only its own config,
/// login and session history; the project is reached through Octipus tools.
///
/// # Errors
/// No bridge, a vendor MCP config or tool list on the row, or the runtime
/// directories could not be prepared.
#[allow(clippy::too_many_lines)] // prepareGrokRuntime, step by step
pub fn build_grok(env: &BuildEnv<'_>, req: &BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let Some(c) = req.connection else {
        return Err("Grok Build requires the scoped Octipus tool bridge".into());
    };
    let s = req.settings;
    if s.mcp_config_path.as_ref().is_some_and(|p| !p.is_empty())
        || s.allowed_tools.as_ref().is_some_and(|t| !t.is_empty())
    {
        return Err("Grok Build uses only this session’s Octipus tools; configure tools on the topic instead.".into());
    }
    let prompt = req
        .system_messages
        .iter()
        .map(String::as_str)
        .chain([req.prompt.as_str()])
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let workspace = c.working_directory.as_deref().map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        PathBuf::from,
    );
    let source_home = env
        .var("GROK_HOME")
        .map_or_else(|| env.home.join(".grok"), PathBuf::from);
    let auth_path = resolve(
        &env.var("GROK_AUTH_PATH")
            .map_or_else(|| source_home.join("auth.json"), PathBuf::from),
    );
    let mut hasher = Sha256::new();
    hasher.update(auth_path.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(resolve(&workspace).as_os_str().as_encoded_bytes());
    let state = env
        .home
        .join(".octipus")
        .join("grok-build")
        .join(hex(&hasher.finalize()));
    let cwd = state.join("work");
    // An empty workspace stops discovery: no project/vendor MCP, plugins or hooks.
    mkdir_private(&cwd.join(".git"))
        .and_then(|()| mkdir_private(&state.join("sessions")))
        .and_then(|()| mkdir_private(&env.cli_dir()))
        .map_err(grok_error)?;
    let temporary = mkdtemp(&env.cli_dir(), "grok-").map_err(grok_error)?;
    let home = temporary.join(".grok");
    let written = (|| -> std::io::Result<Vec<String>> {
        fs::DirBuilder::new().mode(0o700).create(&home)?;
        // GROK_AUTH_PATH keeps the vendor's refresh lock and atomic writes on
        // the original login; only the transcript directory is linked.
        std::os::unix::fs::symlink(state.join("sessions"), home.join("sessions"))?;
        let off = json!({ "skills": false, "rules": false, "agents": false, "mcps": false, "hooks": false, "sessions": false });
        let mcp_servers = json!({ "octipus": {
            "command": env.mcp.command, "args": launch_args(env),
            "env": { "OCTIPUS_AGENT_URL": c.url, "OCTIPUS_AGENT_KEY": c.key },
            "startup_timeout_sec": 30, "tool_timeout_sec": 7200 } });
        let config = json!({
            "cli": { "auto_update": false, "use_leader": false },
            "compat": { "claude": off, "cursor": off, "codex": off },
            "subagents": { "enabled": false },
            "memory": { "enabled": false },
            "mcp_servers": mcp_servers,
        });
        let text = config
            .as_object()
            .map(toml_js::stringify)
            .transpose()
            .map_err(std::io::Error::other)?
            .unwrap_or_default();
        write_private(&home.join("config.toml"), &text)?;
        write_private(
            &home.join("managed_config.toml"),
            "allow_managed_hooks_only = true\n",
        )?;
        let prompt_file = home.join("prompt.txt");
        write_private(&prompt_file, &prompt)?;
        let mut args: Vec<String> = [
            "--no-leader",
            "--prompt-file",
            &prompt_file.to_string_lossy(),
            "--output-format",
            "streaming-messages-json",
            "--tools",
            "search_tool,use_tool",
            "--no-subagents",
            "--disable-web-search",
            "--always-approve",
            "--max-turns",
        ]
        .map(String::from)
        .to_vec();
        // ponytail: the worker always passes a finite limit; Node would print `undefined`.
        args.push(
            c.max_iterations
                .map_or_else(|| "Infinity".into(), number_to_string),
        );
        if let Some(m) = s.model.as_ref().filter(|m| !m.is_empty()) {
            args.extend(["--model".into(), m.clone()]);
        }
        match req.resume {
            Some(r) => args.extend([
                if r.is_first_run {
                    "--session-id"
                } else {
                    "--resume"
                }
                .into(),
                r.id.clone(),
            ]),
            None => args.extend(["--session-id".into(), uuid::Uuid::new_v4().to_string()]),
        }
        Ok(args)
    })();
    let args = written.map_err(|e| {
        let _ = fs::remove_dir_all(&temporary);
        grok_error(e)
    })?;
    let t = temporary.to_string_lossy().into_owned();
    Ok(BuiltCommand {
        binary: "grok".into(),
        args,
        cwd: Some(cwd),
        env: vec![
            ("HOME".into(), t.clone()),
            ("USERPROFILE".into(), t.clone()),
            (
                "XDG_CONFIG_HOME".into(),
                temporary.join(".config").to_string_lossy().into_owned(),
            ),
            ("GROK_HOME".into(), home.to_string_lossy().into_owned()),
            (
                "GROK_AUTH_PATH".into(),
                auth_path.to_string_lossy().into_owned(),
            ),
            ("GROK_LOGIN_ENV".into(), "0".into()),
            ("GROK_MANAGED_MCPS_ENABLED".into(), "0".into()),
            ("GROK_MANAGED_MCP_GATEWAY_TOOLS_ENABLED".into(), "0".into()),
        ],
        cleanup_paths: vec![temporary],
        ..BuiltCommand::default()
    })
}

#[allow(clippy::needless_pass_by_value)] // a `map_err` adaptor
fn grok_error(e: std::io::Error) -> String {
    tracing::warn!(%e, "Grok Build runtime preparation failed");
    "Cannot prepare isolated Grok Build runtime. Check runtime-directory permissions and support for transcript directory links.".into()
}

/// `grokToolIsolationError`: refuse a vendor build that ignored the managed
/// tool restrictions (its `system/init` lists other tools or MCP servers).
#[must_use]
pub fn grok_tool_isolation_error(event: &Value) -> Option<&'static str> {
    let ok = match (event.get("tools"), event.get("mcp_servers")) {
        (Some(Value::Array(tools)), Some(Value::Array(servers))) => {
            tools.iter().all(|t| {
                t.as_str().is_some_and(|t| {
                    t == "search_tool" || t == "use_tool" || t.starts_with("octipus__")
                })
            }) && servers
                .iter()
                .all(|s| s.is_object() && s.get("name") == Some(&json!("octipus")))
        }
        _ => false,
    };
    (!ok).then_some(
        "Grok Build did not honour scoped tool isolation. The run was stopped; check the installed Grok CLI version.",
    )
}

// ---- Mistral Vibe -----------------------------------------------------------

/// `resolveVibeMode`.
///
/// # Errors
/// A mode vibe has no counterpart for.
pub fn resolve_vibe_mode(mode: Option<&str>) -> Result<&'static str, String> {
    Ok(match mode.unwrap_or_default() {
        "" | "full" | "yolo" | "auto-approve" => "auto-approve",
        "accept-edits" | "workspace" | "auto_edit" | "auto" => "accept-edits",
        "default" => "default",
        "safe" | "plan" => "plan",
        other => return Err(format!("Unsupported Mistral Vibe permission mode: {other}")),
    })
}

/// `injectVibeMcpServer`: `config.toml` with the Octipus server in `mcp_servers`.
///
/// # Errors
/// The config is not TOML, or its `mcp_servers` is not a list.
pub fn inject_vibe_mcp_server(
    env: &BuildEnv<'_>,
    config: &str,
    connection: Option<&CliConnection>,
) -> Result<String, String> {
    let mut parsed = toml_js::parse(config)?;
    let existing = match parsed.get("mcp_servers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err("Vibe mcp_servers must be an array".into()),
    };
    let (url_name, key_name) = if connection.is_some() {
        ("OCTIPUS_AGENT_URL", "OCTIPUS_AGENT_KEY")
    } else {
        ("OCTIPUS_URL", "OCTIPUS_API_KEY")
    };
    // `resolveOctipusMcpLaunch`.
    let (url, key) = if let Some(c) = connection {
        (c.url.clone(), c.key.clone())
    } else {
        let port = env
            .var("API_PORT")
            .or_else(|| env.var("PORT"))
            .unwrap_or_else(|| "3005".into());
        let key = (env.var)("OCTIPUS_API_KEY").unwrap_or_else(|| {
            fs::read_to_string(env.home.join(".octipus").join("mcp-token"))
                .map(|t| octipus_models::js::trim(&t).to_owned())
                .unwrap_or_default()
        });
        (format!("http://127.0.0.1:{port}"), key)
    };
    let mut servers: Vec<Value> = if connection.is_some() {
        Vec::new()
    } else {
        existing
            .into_iter()
            .filter(|item| {
                !item.get("name").is_some_and(|n| {
                    let n = n.as_str().map_or_else(|| stringify(n), str::to_owned);
                    n == "octipus" || n == "assistant"
                })
            })
            .collect()
    };
    let mut server = Map::new();
    server.insert("name".into(), json!("octipus"));
    server.insert("transport".into(), json!("stdio"));
    server.insert("command".into(), json!(env.mcp.command));
    server.insert("args".into(), launch_args(env));
    if connection.is_some() {
        server.insert(
            "tool_timeout_sec".into(),
            json!(CLI_BRIDGE_TOOL_TIMEOUT_SECONDS),
        );
    }
    let mut vars = Map::new();
    vars.insert(url_name.into(), json!(url));
    if !key.is_empty() {
        vars.insert(key_name.into(), json!(key));
    }
    server.insert("env".into(), Value::Object(vars));
    servers.push(Value::Object(server));
    parsed.insert("mcp_servers".into(), Value::Array(servers));
    toml_js::stringify(&parsed)
}

/// `getOrCreateVibeHome`: a fresh `VIBE_HOME` per launch, seeded from the
/// user's `~/.vibe`, registering the Octipus server. `None` when vibe was
/// never set up and the run has no bridge.
fn vibe_home(
    env: &BuildEnv<'_>,
    connection: Option<&CliConnection>,
) -> Result<Option<PathBuf>, String> {
    let real = env
        .var("VIBE_HOME")
        .map_or_else(|| env.home.join(".vibe"), PathBuf::from);
    let real_config = real.join("config.toml");
    if !real_config.exists() && connection.is_none() {
        return Ok(None);
    }
    let dir = env.cli_dir().join(format!("vibe-home-{}", hex_random(8)));
    let made = (|| -> Result<(), String> {
        mkdir_private(&dir).map_err(io_error("Cannot create VIBE_HOME"))?;
        for name in [".env", "trusted_folders.toml"] {
            if real.join(name).exists() {
                fs::copy(real.join(name), dir.join(name))
                    .map_err(io_error("Cannot seed VIBE_HOME"))?;
            }
        }
        let config = if real_config.exists() {
            fs::read_to_string(&real_config).map_err(io_error("Cannot read the vibe config"))?
        } else {
            String::new()
        };
        let merged = inject_vibe_mcp_server(env, &config, connection)?;
        write_private(&dir.join("config.toml"), &merged)
            .map_err(io_error("Cannot write the vibe config"))
    })();
    match made {
        Ok(()) => Ok(Some(dir)),
        Err(e) if connection.is_some() => Err(e),
        Err(e) => {
            tracing::warn!(%e, "Failed to seed VIBE_HOME for Octipus MCP — vibe will run without it");
            Ok(None)
        }
    }
}

/// `buildVibeArgs` (programmatic `vibe -p … --output json`, parsed at exit).
///
/// # Errors
/// An unsupported permission mode, or `VIBE_HOME` could not be seeded for a bridged run.
pub fn build_vibe(env: &BuildEnv<'_>, req: &BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let (s, c) = (req.settings, req.connection);
    let mut args: Vec<String> = vec![
        "-p".into(),
        req.prompt.clone(),
        "--output".into(),
        "json".into(),
        "--trust".into(),
        "--agent".into(),
    ];
    args.push(if c.is_some_and(|c| c.plan_mode) {
        "plan".into()
    } else {
        resolve_vibe_mode(s.permission_mode.as_deref())?.into()
    });
    if let Some(n) = c.and_then(|c| c.max_iterations).filter(|n| n.is_finite()) {
        args.extend(["--max-turns".into(), number_to_string(n)]);
    }
    if let Some(usd) = s.max_budget_usd {
        args.extend(["--max-price".into(), number_to_string(usd)]);
    }
    if let Some(n) = req.max_token_budget.filter(|n| *n > 0.0) {
        args.extend(["--max-tokens".into(), number_to_string(n)]);
    }
    if let Some(tools) = s.allowed_tools.as_ref().filter(|t| !t.is_empty()) {
        if c.is_some() {
            args.extend(["--enabled-tools".into(), "octipus_*".into()]);
        }
        for t in tools {
            args.extend(["--enabled-tools".into(), t.clone()]);
        }
    }
    args.extend(s.extra_args.iter().flatten().cloned());
    let env_vars = vibe_home(env, c)?
        .map(|d| vec![("VIBE_HOME".to_owned(), d.to_string_lossy().into_owned())])
        .unwrap_or_default();
    Ok(BuiltCommand {
        binary: "vibe".into(),
        args,
        env: env_vars,
        ..BuiltCommand::default()
    })
}

/// vibe's `parseOutput`: the last assistant message of its JSON array, else the trimmed stdout.
#[must_use]
pub fn vibe_answer(stdout: &str) -> String {
    let fallback = || octipus_models::js::trim(stdout).to_owned();
    match serde_json::from_str::<Value>(stdout) {
        Ok(Value::Array(messages)) => messages
            .iter()
            .rev()
            .find(|m| m.get("role") == Some(&json!("assistant")))
            .and_then(|m| m.get("content"))
            .filter(|c| !c.is_null())
            // ponytail: Node returns a non-string `content` as-is; vibe always sends a string.
            .map_or_else(fallback, |c| {
                c.as_str().map_or_else(|| stringify(c), str::to_owned)
            }),
        _ => fallback(),
    }
}

// ---- Copilot ----------------------------------------------------------------

/// Name of Copilot's managed custom agent.
pub const COPILOT_MANAGED_AGENT: &str = "octipus-managed";

/// What of Copilot's `config.json` a run reads: who is signed in. The rest
/// names plugins and trusted folders, which would load code.
const COPILOT_LOGIN_KEYS: [&str; 3] = ["lastLoggedInUser", "loggedInUsers", "copilotTokens"];

/// The login of the Copilot home `source`, or `{}` when nobody has signed in.
fn copilot_login(source: &Path) -> Result<Value, String> {
    let file = source.join("config.json");
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
    };
    // Copilot writes `//` comment lines above the object.
    let body: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let config: Value =
        serde_json::from_str(&body).map_err(|e| format!("Cannot read {}: {e}", file.display()))?;
    let login: Map<String, Value> = COPILOT_LOGIN_KEYS
        .iter()
        .filter_map(|k| Some(((*k).to_owned(), config.get(k)?.clone())))
        .collect();
    Ok(Value::Object(login))
}

/// GitHub Copilot over ACP. It gets a home of its own per run and starts in
/// an empty directory: it runs the hooks of the repository it starts in, even
/// one nobody trusted. Its model sees the Octipus server's tools only.
///
/// # Errors
/// A missing bridge, settings that would add other tools, and file errors.
pub fn build_copilot(env: &BuildEnv<'_>, req: &BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let Some(c) = req.connection else {
        return Err("Copilot requires the scoped Octipus tool bridge".into());
    };
    let s = req.settings;
    if s.mcp_config_path.as_ref().is_some_and(|p| !p.is_empty())
        || s.allowed_tools.as_ref().is_some_and(|t| !t.is_empty())
    {
        return Err(
            "Copilot uses only this session’s Octipus tools; configure tools on the topic.".into(),
        );
    }
    let mut extra = s.extra_args.clone().unwrap_or_default();
    if let Some(effort) = s.effort.as_ref().filter(|e| !e.is_empty()) {
        extra.extend(["--reasoning-effort".into(), effort.clone()]);
    }
    validate_scoped_extra_args("Copilot", &extra)?;
    let instructions = if req.system_messages.is_empty() {
        req.system_prompt.unwrap_or_default().to_owned()
    } else {
        req.system_messages.join("\n\n")
    };
    let workspace = c.working_directory.as_deref().map_or_else(
        || std::env::current_dir().unwrap_or_default(),
        PathBuf::from,
    );
    let source = resolve(
        &env.var("COPILOT_HOME")
            .map_or_else(|| env.home.join(".copilot"), PathBuf::from),
    );
    let mut hasher = Sha256::new();
    hasher.update(source.as_os_str().as_encoded_bytes());
    hasher.update(b"\0");
    hasher.update(resolve(&workspace).as_os_str().as_encoded_bytes());
    let state = env
        .home
        .join(".octipus")
        .join("copilot")
        .join(hex(&hasher.finalize()));
    let cwd = state.join("work");
    // Session history outlives the run, for resume.
    let sessions = state.join("session-state");
    let login = copilot_login(&source)?;
    let fail = io_error("Cannot prepare the isolated Copilot runtime");
    mkdir_private(&cwd.join(".git")).map_err(&fail)?;
    mkdir_private(&sessions).map_err(&fail)?;
    let root = env.cli_dir();
    mkdir_private(&root).map_err(&fail)?;
    let home = mkdtemp(&root, "copilot-").map_err(&fail)?;
    let definition = format!(
        "---\nname: {COPILOT_MANAGED_AGENT}\ndescription: Execute work using the scoped Octipus tools\ntools: [\"octipus/*\"]\n---\n{instructions}\n"
    );
    let written = mkdir_private(&home.join("agents"))
        .and_then(|()| {
            write_private(
                &home
                    .join("agents")
                    .join(format!("{COPILOT_MANAGED_AGENT}.agent.md")),
                &definition,
            )
        })
        .and_then(|()| write_private(&home.join("config.json"), &stringify(&login)))
        .and_then(|()| {
            write_private(
                &home.join("settings.json"),
                &stringify(&json!({ "memory": false })),
            )
        })
        .and_then(|()| std::os::unix::fs::symlink(&sessions, home.join("session-state")));
    if let Err(e) = written {
        let _ = fs::remove_dir_all(&home);
        return Err(fail(e));
    }
    let mut args: Vec<String> = [
        "--acp",
        "--no-auto-update",
        "--no-custom-instructions",
        "--disable-builtin-mcps",
        "--available-tools=octipus",
        // Octipus's tools ask their own questions through the bridge.
        "--allow-tool=octipus",
        "--agent",
        COPILOT_MANAGED_AGENT,
    ]
    .map(String::from)
    .to_vec();
    if let Some(model) = env.model(s, &["COPILOT_MODEL"]) {
        args.extend(["--model".into(), model]);
    }
    if let Some(effort) = extra_value(&extra, "--reasoning-effort") {
        args.extend(["--reasoning-effort".into(), effort]);
    }
    let server = json!([{ "name": "octipus", "command": env.mcp.command, "args": env.mcp.args,
        "env": [{ "name": "OCTIPUS_AGENT_URL", "value": c.url },
            { "name": "OCTIPUS_AGENT_KEY", "value": c.key },
            // Copilot gives up on a tool call after 3 minutes.
            { "name": "OCTIPUS_AGENT_CALL_LIMIT_SECONDS",
                "value": super::acp::CALL_LIMIT.as_secs().to_string() }] }]);
    Ok(BuiltCommand {
        binary: "copilot".into(),
        args,
        env: vec![
            ("COPILOT_HOME".into(), home.to_string_lossy().into_owned()),
            ("COPILOT_AUTO_UPDATE".into(), "false".into()),
        ],
        cwd: Some(cwd.clone()),
        cleanup_paths: vec![home],
        acp: Some(super::acp::AcpLaunch {
            flavor: &super::acp::COPILOT,
            resume: req.resume.filter(|r| !r.is_first_run).map(|r| r.id.clone()),
            session: [
                ("cwd".to_owned(), json!(cwd)),
                ("mcpServers".to_owned(), server),
            ]
            .into_iter()
            .collect(),
            auth_method: None,
            // Copilot takes both as flags; it offers no option to set them.
            model: None,
            effort: None,
            prompt: req.prompt.clone(),
            open_limit: Some(super::codex_app::OPEN_LIMIT),
        }),
        ..BuiltCommand::default()
    })
}

// ---- Muse Code --------------------------------------------------------------

/// A Muse run's isolated configuration (`CliRunConnection.muse`).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct MuseRun {
    /// The empty, trusted workspace root (`museWorkspaceFor`).
    pub workspace: String,
    /// The run's `XDG_CONFIG_HOME` (`prepareMuseHome`).
    pub home: String,
}

/// JSON-RPC ids of a muse run's own requests.
const MUSE_OPEN_ID: u64 = 2;
const MUSE_TURN_ID: u64 = 3;
/// The user's login as `prepare_muse_home` saw it.
const MUSE_AUTH_BASE: &str = "auth-base";

/// `museBridgeToolName`.
#[must_use]
pub fn muse_bridge_tool_name(name: &str) -> String {
    format!("mcp__octipus__{name}")
}

/// `mspLine`: one MSP (JSON-RPC 2.0) line; `id: None` is a notification.
#[must_use]
pub fn msp_line(id: Option<u64>, method: &str, params: Option<Value>) -> String {
    let mut m = Map::new();
    m.insert("jsonrpc".into(), json!("2.0"));
    if let Some(id) = id {
        m.insert("id".into(), json!(id));
    }
    m.insert("method".into(), json!(method));
    if let Some(p) = params {
        m.insert("params".into(), p);
    }
    stringify(&Value::Object(m)) + "\n"
}

/// What a `muse serve` run's stdin does after `message` (`museProtocolStep`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MuseStep {
    pub write: Option<String>,
    pub end: bool,
}

/// `museProtocolStep`: send the turn once the session is open; end input
/// once the turn is over, a request failed, or muse asked something an
/// Octipus run never answers.
#[must_use]
pub fn muse_protocol_step(message: &Value, turn: &str) -> MuseStep {
    let truthy = |k: &str| super::parser::truthy(message.get(k));
    if message.get("id") == Some(&json!(MUSE_OPEN_ID)) && truthy("result") {
        return MuseStep {
            write: Some(turn.to_owned()),
            end: false,
        };
    }
    let asked = truthy("method") && message.get("id").is_some();
    MuseStep {
        write: None,
        end: truthy("error") || message.get("method") == Some(&json!("turn/completed")) || asked,
    }
}

/// `museWorkspaceFor`: an empty directory muse may trust, stable per workspace.
///
/// # Errors
/// The directory could not be created.
pub fn muse_workspace_for(tmp_dir: &Path, working_directory: &str) -> Result<PathBuf, String> {
    let digest = hex(&Sha256::digest(working_directory.as_bytes()));
    let dir = tmp_dir
        .join("octipus-cli")
        .join("muse-ws")
        .join(&digest[..16]);
    mkdir_private(&dir).map_err(io_error("Cannot create the Muse Code workspace"))?;
    Ok(dir)
}

/// `$XDG_CONFIG_HOME/muse` of a child with `env`.
fn muse_config_dir(env: &[(String, String)], home: &Path) -> PathBuf {
    let get = |k: &str| {
        env.iter()
            .rev()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
    };
    get("XDG_CONFIG_HOME")
        .map_or_else(
            || {
                get("HOME")
                    .map_or_else(|| home.to_path_buf(), PathBuf::from)
                    .join(".config")
            },
            PathBuf::from,
        )
        .join("muse")
}

/// `museAuthStamp`: mtime and size, never the contents.
fn muse_auth_stamp(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(m) => {
            let ms = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0.0, |d| {
                    // Node's `mtimeMs`: seconds × 1e3 + nanoseconds / 1e6, in doubles.
                    #[allow(clippy::cast_precision_loss)]
                    let s = d.as_secs() as f64;
                    s * 1e3 + f64::from(d.subsec_nanos()) / 1e6
                });
            format!("{} {}", number_to_string(ms), m.len())
        }
        Err(_) => "none".into(),
    }
}

/// How a muse home's preparation runs `muse skills list`.
pub struct MuseSetup<'a> {
    /// `os.tmpdir()`.
    pub tmp_dir: &'a Path,
    /// `os.homedir()`, when `env` names no `HOME`.
    pub home: &'a Path,
    /// The muse binary (`configuredCliBinary('muse')`).
    pub binary: &'a str,
    /// The run's environment (`cliEnvFor`).
    pub env: &'a [(String, String)],
    pub mcp: &'a super::args::McpLaunch,
}

/// `prepareMuseHome`: a per-run `XDG_CONFIG_HOME` whose only tools are the
/// run's Octipus bridge (`run.toolset`), with every skill switched off and
/// the user's login linked, never copied. Remove with [`dispose_muse_home`].
///
/// # Errors
/// The home could not be written or `muse skills list --json` failed.
pub async fn prepare_muse_home(
    setup: &MuseSetup<'_>,
    workspace: &Path,
    tools: &[String],
) -> Result<PathBuf, String> {
    let real = muse_config_dir(setup.env, setup.home);
    let root = setup.tmp_dir.join("octipus-cli");
    fs::create_dir_all(&root).map_err(io_error("Cannot create the CLI config directory"))?;
    sweep_stale_muse_homes(&root, setup.env, setup.home);
    let home =
        mkdtemp(&root, "muse-home-").map_err(io_error("Cannot create the Muse Code home"))?;
    match fill_muse_home(setup, &real, &home, workspace, tools).await {
        Ok(()) => Ok(home),
        Err(e) => {
            dispose_muse_home(&home, setup.env, setup.home);
            Err(e)
        }
    }
}

async fn fill_muse_home(
    setup: &MuseSetup<'_>,
    real: &Path,
    home: &Path,
    workspace: &Path,
    tools: &[String],
) -> Result<(), String> {
    let dir = home.join("muse");
    let auth = real.join("auth.json");
    write_private(&home.join(MUSE_AUTH_BASE), &muse_auth_stamp(&auth))
        .and_then(|()| fs::DirBuilder::new().mode(0o700).create(&dir))
        .map_err(io_error("Cannot write the Muse Code home"))?;
    if auth.exists() {
        std::os::unix::fs::symlink(&auth, dir.join("auth.json"))
            .map_err(io_error("Cannot link the Muse Code login"))?;
    }
    let user_path = real.join("settings.json");
    let user: Value = if user_path.exists() {
        let text = fs::read_to_string(&user_path)
            .map_err(io_error("Cannot read the Muse Code settings"))?;
        normalize(serde_json::from_str(&text).map_err(|e| e.to_string())?)
    } else {
        json!({})
    };
    let mut settings = Map::new();
    settings.insert("schema_version".into(), json!(1));
    for key in ["provider", "model", "model_reasoning_efforts"] {
        if let Some(v) = user.get(key) {
            settings.insert(key.into(), v.clone());
        }
    }
    let toolset: Vec<String> = tools.iter().map(|t| muse_bridge_tool_name(t)).collect();
    settings.insert(
        "run".into(),
        json!({ "toolset": toolset, "subagent_delegation_mode": "off" }),
    );
    settings.insert(
        "context".into(),
        json!({ "foreign_personal_rules": false, "foreign_personal_skills": false }),
    );
    settings.insert(
        "local_session_messaging".into(),
        json!({ "enabled": false }),
    );
    if !tools.is_empty() {
        // Secret leaves stay `${VAR}` references; the worker sets both.
        settings.insert("mcpServers".into(), json!({ "octipus": {
            "command": setup.mcp.command, "args": setup.mcp.args, "required": true,
            "env": { "OCTIPUS_AGENT_URL": "${OCTIPUS_AGENT_URL}", "OCTIPUS_AGENT_KEY": "${OCTIPUS_AGENT_KEY}" },
            "tool_timeout_sec": CLI_BRIDGE_TOOL_TIMEOUT_SECONDS } }));
        let mut projects = Map::new();
        projects.insert(
            workspace.to_string_lossy().into_owned(),
            json!({ "decision": "trusted" }),
        );
        let trust = json!({ "schema_version": 1, "projects": projects });
        write_private(&dir.join("trust.json"), &stringify(&trust))
            .map_err(io_error("Cannot write the Muse Code trust list"))?;
    }
    let write = |settings: &Map<String, Value>| {
        let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
        write_private(&dir.join("settings.json"), &text)
            .map_err(io_error("Cannot write the Muse Code settings"))
    };
    write(&settings)?;
    let listing = muse_skills_listing(setup, home, workspace).await?;
    let skills = serde_json::from_str::<Value>(&listing)
        .map_err(|e| e.to_string())?
        .get("skills")
        .cloned();
    let Some(Value::Array(skills)) = skills else {
        return Err("Invalid Muse Code skills listing".into());
    };
    let mut activation = Map::new();
    for skill in &skills {
        let (Some(scope), Some(path)) = (
            skill.get("scope").and_then(Value::as_str),
            skill.get("path").and_then(Value::as_str),
        ) else {
            continue;
        };
        if skill.get("activation") == Some(&json!("off")) {
            continue;
        }
        if let Value::Object(per) = activation
            .entry(scope.to_owned())
            .or_insert_with(|| json!({}))
        {
            per.insert(path.into(), json!("off"));
        }
    }
    if !activation.is_empty() {
        settings.insert("skills".into(), json!({ "activation": activation }));
        write(&settings)?;
    }
    Ok(())
}

/// `muse skills list --json --workspace <ws>` under the run's config home.
async fn muse_skills_listing(
    setup: &MuseSetup<'_>,
    home: &Path,
    workspace: &Path,
) -> Result<String, String> {
    let fail = |m: String| format!("Cannot list Muse Code skills (muse skills list --json): {m}");
    let run = tokio::process::Command::new(setup.binary)
        .args(["skills", "list", "--json", "--workspace"])
        .arg(workspace)
        .current_dir(workspace)
        .env_clear()
        .envs(setup.env.iter().map(|(k, v)| (k, v)))
        .env("XDG_CONFIG_HOME", home)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .map_err(|_| fail("timed out".into()))?
        .map_err(|e| fail(e.to_string()))?;
    if !out.status.success() {
        return Err(fail(format!(
            "Command failed: {}\n{}",
            setup.binary,
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `disposeMuseHome`: remove a run's muse home. A login muse wrote there (a
/// token refresh by rename) is the current one: it is moved back over the
/// user's unless that changed meanwhile, never deleted or left behind.
pub fn dispose_muse_home(home: &Path, env: &[(String, String)], user_home: &Path) {
    let auth = home.join("muse").join("auth.json");
    let kept = (|| -> std::io::Result<()> {
        let Ok(meta) = fs::symlink_metadata(&auth) else {
            return Ok(());
        };
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let real = muse_config_dir(env, user_home).join("auth.json");
        if meta.len() == 0 {
            tracing::warn!(home = %home.display(), "Muse Code left an empty login file; the user login is kept");
        } else if muse_auth_stamp(&real) != fs::read_to_string(home.join(MUSE_AUTH_BASE))? {
            tracing::warn!(home = %home.display(), "Muse Code login changed elsewhere during a run; kept the newer one");
        } else {
            // Copy next to the target, then rename: atomic across filesystems.
            if let Some(parent) = real.parent() {
                mkdir_private(parent)?;
            }
            let staged = real.with_file_name(format!(
                "auth.json.octipus-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::copy(&auth, &staged)?;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
            fs::rename(&staged, &real)?;
            tracing::warn!(home = %home.display(), "Muse Code rewrote its login during a run; moved it back to the user configuration");
        }
        Ok(())
    })();
    if let Err(err) = kept {
        // Keep the directory: it may hold the only copy of a refreshed login.
        tracing::error!(%err, home = %home.display(), "Muse Code login written during a run could not be moved back; its run directory is kept");
        return;
    }
    let _ = fs::remove_dir_all(home);
}

/// Dispose `muse-home-*` directories older than a day (a crashed server).
fn sweep_stale_muse_homes(root: &Path, env: &[(String, String)], user_home: &Path) {
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_hours(24)) else {
        return;
    };
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let stale = e.file_name().to_string_lossy().starts_with("muse-home-")
            && e.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m < cutoff);
        if stale {
            dispose_muse_home(&e.path(), env, user_home);
        }
    }
}

/// `museSessionLogExists`: whether muse holds a session log for `id`
/// (`$XDG_DATA_HOME/muse/sessions/YYYY/MM/DD/<id>/session.jsonl`).
#[must_use]
pub fn muse_session_log_exists(id: &str, data_home: &Path) -> bool {
    let root = data_home.join("muse").join("sessions");
    let numeric = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|r| {
                r.flatten()
                    .filter(|e| {
                        let n = e.file_name();
                        let n = n.to_string_lossy();
                        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                    })
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    numeric(&root).iter().any(|y| {
        numeric(y).iter().any(|m| {
            numeric(m)
                .iter()
                .any(|d| d.join(id).join("session.jsonl").exists())
        })
    })
}

/// `buildMuseArgs`: `muse serve` speaking MSP over stdio; the prompt travels
/// in the turn on stdin, never in argv.
///
/// # Errors
/// No bridge (so no muse home), or a permission mode on the row.
pub fn build_muse(env: &BuildEnv<'_>, req: &BuildRequest<'_>) -> Result<BuiltCommand, String> {
    let Some((c, muse)) = req.connection.and_then(|c| c.muse.as_ref().map(|m| (c, m))) else {
        return Err("Muse Code runs only with the Octipus tool bridge, which did not start".into());
    };
    let s = req.settings;
    if s.permission_mode.as_ref().is_some_and(|m| !m.is_empty()) {
        return Err("Muse Code runs with Octipus tools only, so a CLI permission mode does not apply: Octipus's tool permissions decide every call. Clear the permission mode on this model.".into());
    }
    let mut args: Vec<String> = [
        "serve",
        "--disable-request-user-input",
        "-c",
        "run.reminder_roster=[]",
    ]
    .map(String::from)
    .to_vec();
    if req.resume.is_none() {
        args.push("--no-session-log".into());
    }
    let model = env.model(s, &["MUSE_MODEL"]);
    let extra = s.extra_args.as_deref().unwrap_or_default();
    let effort = s.effort.clone().or_else(|| {
        extra
            .iter()
            .position(|a| a == "--reasoning-effort")
            .and_then(|i| extra.get(i + 1).cloned())
    });
    let uuid7 = || uuid::Uuid::now_v7().to_string();
    let session_id = req
        .resume
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(uuid7);
    let mut open = Map::new();
    open.insert("commandId".into(), json!(uuid7()));
    open.insert("sessionId".into(), json!(session_id));
    let method = if req.resume.is_some_and(|r| !r.is_first_run) {
        open.insert("excludeItems".into(), json!(true));
        "session/resume"
    } else {
        open.insert("workspaceRoots".into(), json!([muse.workspace]));
        open.insert("approvalMode".into(), json!("allowAll"));
        "session/start"
    };
    if let Some(m) = &model {
        open.insert("modelId".into(), json!(m));
    }
    let placement = c.working_directory.as_ref().filter(|w| !w.is_empty()).map(|w| {
        format!("Muse Code's own workspace root is an empty placeholder. This run's files are in {w}; reach them only through the Octipus tools.")
    });
    let text = [
        req.system_prompt.map(str::to_owned),
        placement,
        Some(req.prompt.clone()),
    ]
    .into_iter()
    .flatten()
    .filter(|p| !p.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n---\n\n");
    let mut input = vec![json!({ "type": "text", "text": text })];
    input.extend(
        c.images
            .iter()
            .map(|i| json!({ "type": "image", "base64Data": i.data, "mediaType": i.mime_type })),
    );
    let mut turn = Map::new();
    turn.insert("commandId".into(), json!(uuid7()));
    turn.insert("sessionId".into(), json!(session_id));
    turn.insert("input".into(), Value::Array(input));
    if let Some(e) = effort.filter(|e| !e.is_empty()) {
        turn.insert("reasoningEffort".into(), json!(e));
    }
    let stdin = msp_line(
        Some(1),
        "initialize",
        Some(json!({ "clientInfo": { "name": "octipus", "version": "1" } })),
    ) + &msp_line(None, "initialized", None)
        + &msp_line(Some(MUSE_OPEN_ID), method, Some(Value::Object(open)));
    Ok(BuiltCommand {
        binary: "muse".into(),
        args,
        env: vec![("XDG_CONFIG_HOME".into(), muse.home.clone())],
        stdin_prompt: Some(stdin),
        muse_turn: Some(msp_line(
            Some(MUSE_TURN_ID),
            "turn/start",
            Some(Value::Object(turn)),
        )),
        ..BuiltCommand::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_steps_follow_the_session() {
        let turn = "TURN\n";
        assert_eq!(
            muse_protocol_step(&json!({ "id": 2, "result": {} }), turn)
                .write
                .as_deref(),
            Some(turn)
        );
        assert!(muse_protocol_step(&json!({ "method": "turn/completed" }), turn).end);
        assert!(muse_protocol_step(&json!({ "id": 9, "method": "ask" }), turn).end);
        assert!(muse_protocol_step(&json!({ "id": 3, "error": { "message": "x" } }), turn).end);
        assert_eq!(
            muse_protocol_step(&json!({ "method": "item/delta" }), turn),
            MuseStep::default()
        );
    }

    #[test]
    fn grok_isolation_accepts_only_scoped_tools() {
        let ok = json!({ "tools": ["search_tool", "octipus__notes"], "mcp_servers": [{ "name": "octipus" }] });
        assert!(grok_tool_isolation_error(&ok).is_none());
        let bad = json!({ "tools": ["Bash"], "mcp_servers": [] });
        assert!(grok_tool_isolation_error(&bad).is_some());
        assert!(grok_tool_isolation_error(&json!({})).is_some());
    }

    #[test]
    fn vibe_answer_is_the_last_assistant_message() {
        assert_eq!(
            vibe_answer(
                r#"[{"role":"assistant","content":"a"},{"role":"tool"},{"role":"assistant","content":"b"}]"#
            ),
            "b"
        );
        assert_eq!(vibe_answer("  plain  "), "plain");
    }
}
