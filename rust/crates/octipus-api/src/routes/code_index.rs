//! `/api/code-index/*` (src/api/routes/code-index.ts) over the managed
//! `CocoIndex` Code server (`CocoIndexService` of
//! src/core/code-index/cocoindex.ts, `embedCocoIndex` of
//! cocoindex-embedding.ts). The `ccc` CLI installs and indexes; its MCP
//! server is registered and connected through the native bridge
//! ([`octipus_tools::mcp_client`]).

use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, delete, get, post};
use octipus_models::embed::{EmbedContext, EmbedHost, embed};
use octipus_models::js;
use octipus_tools::mcp_client::bridge;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::mcp::Store;
use super::notes::body_object;
use crate::install_host::InstallHost;
use crate::pipeline::{Failure, Principal, Reply, Workspace};
use crate::{AppState, NativeRoute};

/// `COCOINDEX_SERVER_ID`.
const SERVER_ID: &str = "cocoindex-code";
/// `COCOINDEX_MANAGED_ENV` and its marker.
const MANAGED_ENV: &str = "OCTIPUS_MANAGED_CONNECTOR";
const MANAGED_MARKER: &str = "cocoindex-code";
const DEFAULT_MODEL: &str = "Snowflake/snowflake-arctic-embed-xs";
/// `COCOINDEX_EMBEDDING_PATH`.
const EMBEDDING_PATH: &str = "/api/code-index/cocoindex";
const INDEX_METADATA_FILE: &str = "octipus-connector.json";
const INSTALL_PACKAGE: &str = "cocoindex-code[full]";
const CCC: &str = "ccc";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
const INSTALL_TIMEOUT: Duration = Duration::from_mins(20);
const INDEX_TIMEOUT: Duration = Duration::from_hours(2);
const FIRST_INDEX_TIMEOUT_MS: u64 = 30 * 60_000;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const EMBED_MAX_CHARS: usize = 4_000;
const EMBED_BATCH_MAX: usize = 8_000_000;
const EMBEDDING_OFF: &str = "Search & memory is not configured on this install: it needs an embedding model. An admin sets it up on the Topics page.";

/// The `code-index` tag's routes.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("code-index"),
    };
    vec![
        (
            r("POST", "/api/code-index/cocoindex/{side}/embeddings"),
            post(embeddings),
        ),
        (r("GET", "/api/code-index/cocoindex"), get(status)),
        (r("DELETE", "/api/code-index/cocoindex"), delete(remove)),
        (
            r("POST", "/api/code-index/cocoindex/install"),
            post(install),
        ),
    ]
}

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn embedding_refused() -> Reply {
    Reply::status(
        StatusCode::CONFLICT,
        json!({
            "error": EMBEDDING_OFF,
            "code": "capability_not_configured",
            "capability": "embedding",
            "setupHref": "/topics",
        }),
    )
}

async fn embedding_on(state: &AppState) -> bool {
    match state.db() {
        Ok(db) => super::knowledge::embedding_on(db).await.unwrap_or(false),
        Err(_) => false,
    }
}

/// 401 / 403 of the admin routes.
fn admin(p: &Principal) -> Option<Reply> {
    match &p.user {
        None => Some(error(StatusCode::UNAUTHORIZED, "Not authenticated")),
        Some(u) if !u.is_admin => Some(error(StatusCode::FORBIDDEN, "Admin access required")),
        Some(_) => None,
    }
}

async fn setting(state: &AppState, key: &str) -> Option<Value> {
    let snap = state.native.as_ref()?.settings().current().await?;
    snap.service.get(key).cloned()
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

// ── processes ────────────────────────────────────────────────────────────

/// `ProcessRunError`: the message and Node's `code` (`ENOENT`, `ETIMEDOUT`,
/// `ABORT_ERR` or the exit code).
#[derive(Debug)]
struct RunError {
    message: String,
    code: Option<String>,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

struct RunOpts<'a> {
    cwd: Option<&'a str>,
    env: &'a [(String, String)],
    timeout: Duration,
    cancel: Option<watch::Receiver<bool>>,
}

impl Default for RunOpts<'_> {
    fn default() -> Self {
        Self {
            cwd: None,
            env: &[],
            timeout: COMMAND_TIMEOUT,
            cancel: None,
        }
    }
}

fn tail(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let cut = s.len().saturating_sub(MAX_OUTPUT_BYTES);
    let cut = (cut..=s.len())
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(0);
    s[cut..].to_owned()
}

/// `killProcessTree`: `ccc` starts a daemon of its own, so the whole group goes.
// ponytail: `kill -TERM -<pgid>` through the binary; rustix's `process`
// feature would avoid the spawn if octipus-api ever enables it.
fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", "--", &format!("-{pid}")])
            .status();
    }
}

/// `runProcess`: `stdout` on exit 0, else the failure Node builds.
async fn run(command: &str, args: &[&str], o: RunOpts<'_>) -> Result<String, RunError> {
    use tokio::io::AsyncReadExt;
    let mut cancel = o.cancel;
    if cancel.as_ref().is_some_and(|c| *c.borrow()) {
        return Err(RunError {
            message: format!("{command} was cancelled"),
            code: Some("ABORT_ERR".into()),
        });
    }
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .env_clear()
        .envs(octipus_tools::git::child_env())
        .envs(o.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    if let Some(cwd) = o.cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().map_err(|e| RunError {
        message: e.to_string(),
        code: Some(
            if e.kind() == std::io::ErrorKind::NotFound {
                "ENOENT"
            } else {
                "EIO"
            }
            .into(),
        ),
    })?;
    let pid = child.id();
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let read = async {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let ra = async {
            if let Some(o) = out.as_mut() {
                let _ = o.read_to_end(&mut a).await;
            }
        };
        let rb = async {
            if let Some(e) = err.as_mut() {
                let _ = e.read_to_end(&mut b).await;
            }
        };
        tokio::join!(ra, rb);
        let status = child.wait().await;
        (a, b, status)
    };
    let cancelled = async {
        match cancel.as_mut() {
            Some(c) => {
                while !*c.borrow() {
                    if c.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        (a, b, status) = read => {
            let (stdout, stderr) = (tail(&a), tail(&b));
            match status {
                Ok(s) if s.success() => Ok(stdout),
                Ok(s) => {
                    let detail = [stderr.trim(), stdout.trim()]
                        .into_iter()
                        .find(|t| !t.is_empty())
                        .map_or_else(|| format!("exit code {}", s.code().map_or("unknown".into(), |c| c.to_string())), str::to_owned);
                    Err(RunError { message: format!("{command} failed: {detail}"), code: s.code().map(|c| c.to_string()) })
                }
                Err(e) => Err(RunError { message: e.to_string(), code: None }),
            }
        }
        () = tokio::time::sleep(o.timeout) => {
            kill_group(pid);
            Err(RunError { message: format!("{command} timed out after {}ms", o.timeout.as_millis()), code: Some("ETIMEDOUT".into()) })
        }
        () = cancelled => {
            kill_group(pid);
            Err(RunError { message: format!("{command} was cancelled"), code: Some("ABORT_ERR".into()) })
        }
    }
}

// ── the service ──────────────────────────────────────────────────────────

#[derive(Default)]
struct Svc {
    /// The last status (`this.state`).
    state: Map<String, Value>,
    /// `installedCommand` was looked up (`undefined` in Node until then).
    discovered: bool,
    /// `installedCommand`.
    command: Option<String>,
    job: Option<tokio::task::JoinHandle<()>>,
    removing: bool,
    generation: u64,
    cancel: Option<watch::Sender<bool>>,
    setup_error: Option<String>,
    installer_candidate: Option<String>,
}

static SVC: LazyLock<Mutex<Svc>> = LazyLock::new(Mutex::default);
static REMOVE: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(tokio::sync::Mutex::default);

fn svc() -> MutexGuard<'static, Svc> {
    SVC.lock().unwrap_or_else(PoisonError::into_inner)
}

fn job_running(s: &Svc) -> bool {
    s.job.as_ref().is_some_and(|j| !j.is_finished())
}

fn env_of(server: &Value, key: &str) -> Option<String> {
    server
        .get("env")
        .and_then(|e| e.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn is_managed(server: &Value) -> bool {
    env_of(server, MANAGED_ENV).as_deref() == Some(MANAGED_MARKER)
}

fn is_ours(server: &Value) -> bool {
    server.get("id").and_then(Value::as_str) == Some(SERVER_ID)
}

fn managed_server() -> Option<Value> {
    bridge()
        .server_configs()
        .into_iter()
        .find(|s| is_ours(s) && is_managed(s))
}

fn embedding(provider_octipus: bool, model: &str) -> Value {
    json!({
        "provider": if provider_octipus { "octipus" } else { "sentence-transformers" },
        "model": model,
        "local": !provider_octipus,
    })
}

/// `baseStatus()`.
fn base_status() -> Map<String, Value> {
    let server = managed_server();
    let conn = server.as_ref().and_then(|_| bridge().connection(SERVER_ID));
    let catalog = conn.map(|c| c.catalog());
    let configured = server.is_some();
    let status = match &catalog {
        Some(c) if c.status.name() == "connected" => "connected".to_owned(),
        Some(c) if configured => c.status.name().to_owned(),
        None if configured => "disconnected".to_owned(),
        _ => "not_installed".to_owned(),
    };
    let octipus = server
        .as_ref()
        .and_then(|s| env_of(s, "OCTIPUS_COCOINDEX_EMBEDDING_SOURCE"))
        .as_deref()
        == Some("octipus");
    let model = server
        .as_ref()
        .and_then(|s| env_of(s, "OCTIPUS_COCOINDEX_EMBEDDING_MODEL"))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.into());
    let mut m = Map::new();
    m.insert("id".into(), SERVER_ID.into());
    m.insert("installed".into(), configured.into());
    m.insert("configured".into(), configured.into());
    m.insert(
        "workspacePath".into(),
        server
            .as_ref()
            .and_then(|s| s.get("cwd").cloned())
            .unwrap_or(Value::Null),
    );
    m.insert("status".into(), status.into());
    if let Some(e) = catalog.and_then(|c| c.error).filter(|e| !e.is_empty()) {
        m.insert("error".into(), e.into());
    }
    m.insert("embedding".into(), embedding(octipus, &model));
    m
}

fn config_dir() -> PathBuf {
    home().join(".octipus").join("cocoindex-code")
}

/// Where the code index of the folder `workspace` is.
pub(crate) fn index_dir(workspace: &str) -> PathBuf {
    let digest = hex(&Sha256::digest(workspace.as_bytes()));
    config_dir().join("indexes").join(&digest[..24])
}

/// The code indexes of the folders at and below `folders`: the path of each
/// folder with where its index is.
pub(crate) fn indexes_below(folders: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    below(&config_dir().join("indexes"), folders)
}

fn below(indexes: &FsPath, folders: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let Ok(indexes) = std::fs::read_dir(indexes) else {
        return Vec::new();
    };
    indexes
        .flatten()
        .filter_map(|index| {
            let text = std::fs::read_to_string(index.path().join(INDEX_METADATA_FILE)).ok()?;
            let meta: Value = serde_json::from_str(&text).ok()?;
            let of = PathBuf::from(meta["workspacePath"].as_str()?);
            let below = folders.iter().any(|f| of.starts_with(f));
            below.then(|| (of, index.path()))
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// `managedEnvironment(workspacePath)`.
fn managed_env(workspace: &str) -> Vec<(String, String)> {
    let cfg = config_dir().to_string_lossy().into_owned();
    let idx = index_dir(workspace).to_string_lossy().into_owned();
    [
        ("COCOINDEX_CODE_DIR", cfg),
        (
            "COCOINDEX_CODE_DB_PATH_MAPPING",
            format!("{workspace}={idx}"),
        ),
        ("COCOINDEX_CODE_HOST_CWD", String::new()),
        ("COCOINDEX_CODE_HOST_PATH_MAPPING", String::new()),
        ("COCOINDEX_CODE_DAEMON_SUPERVISED", String::new()),
        ("OMP_NUM_THREADS", "2".into()),
        ("MKL_NUM_THREADS", "2".into()),
        ("TOKENIZERS_PARALLELISM", "false".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

async fn stop_daemon(command: Option<&str>, workspace: &str) {
    if let Some(cmd) = command {
        let env = managed_env(workspace);
        let _ = run(
            cmd,
            &["daemon", "stop"],
            RunOpts {
                cwd: Some(workspace),
                env: &env,
                ..RunOpts::default()
            },
        )
        .await;
    }
}

fn can_execute(path: &FsPath) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `findInstalledCommand(preferred)`.
async fn find_command(preferred: Option<String>) -> Option<String> {
    let candidate = svc().installer_candidate.clone();
    let mut all: Vec<String> = Vec::new();
    let path_dirs: Vec<String> = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .filter(|d| !d.as_os_str().is_empty())
                .map(|d| d.join(CCC).to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    for c in [
        preferred,
        candidate,
        std::env::var("UV_TOOL_BIN_DIR")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|d| format!("{d}/{CCC}")),
        std::env::var("PIPX_BIN_DIR")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|d| format!("{d}/{CCC}")),
        Some(
            home()
                .join(".local/bin")
                .join(CCC)
                .to_string_lossy()
                .into_owned(),
        ),
    ]
    .into_iter()
    .flatten()
    .chain(path_dirs)
    {
        if !c.is_empty() && !all.contains(&c) {
            all.push(c);
        }
    }
    for c in all {
        if !can_execute(FsPath::new(&c)) {
            continue;
        }
        if run(&c, &["version"], RunOpts::default()).await.is_ok() {
            return Some(c);
        }
    }
    None
}

/// `hasLocalEmbeddingSupport`: the launcher's shebang interpreter has
/// `sentence_transformers`.
async fn has_local_embeddings(command: &str, cancel: &watch::Receiver<bool>) -> bool {
    let Ok(text) = tokio::fs::read_to_string(command).await else {
        return false;
    };
    let first = text.lines().next().unwrap_or_default();
    let Some(python) = first
        .strip_prefix("#!")
        .map(str::trim_start)
        .and_then(|r| r.split_whitespace().next())
        .filter(|p| p.starts_with('/') && !p.ends_with("/env"))
    else {
        return false;
    };
    run(
        python,
        &[
            "-c",
            "import importlib.util,sys;sys.exit(0 if importlib.util.find_spec(\"sentence_transformers\") else 1)",
        ],
        RunOpts {
            cancel: Some(cancel.clone()),
            ..RunOpts::default()
        },
    )
    .await
    .is_ok()
}

fn missing(e: &RunError) -> bool {
    e.code.as_deref() == Some("ENOENT")
}

/// `installPackage`: uv, else pipx.
async fn install_package(cancel: &watch::Receiver<bool>, shared: bool) -> Result<(), String> {
    let pkg = if shared {
        "cocoindex-code"
    } else {
        INSTALL_PACKAGE
    };
    let o = |timeout| RunOpts {
        timeout,
        cancel: Some(cancel.clone()),
        ..RunOpts::default()
    };
    match run("uv", &["--version"], o(COMMAND_TIMEOUT)).await {
        Ok(_) => {
            run(
                "uv",
                &["tool", "install", "--upgrade", pkg],
                o(INSTALL_TIMEOUT),
            )
            .await
            .map_err(|e| e.to_string())?;
            if let Ok(out) = run("uv", &["tool", "dir", "--bin"], o(COMMAND_TIMEOUT)).await
                && let Some(bin) = out
                    .trim()
                    .lines()
                    .last()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
            {
                svc().installer_candidate = Some(format!("{bin}/{CCC}"));
            }
            return Ok(());
        }
        Err(e) if !missing(&e) => return Err(e.to_string()),
        Err(_) => {}
    }
    let pipx = async {
        run("pipx", &["--version"], o(COMMAND_TIMEOUT)).await?;
        run("pipx", &["install", "--force", pkg], o(INSTALL_TIMEOUT)).await
    };
    match pipx.await {
        Ok(_) => Ok(()),
        Err(e) if !missing(&e) => Err(e.to_string()),
        Err(_) => Err("CocoIndex Code requires Python 3.11+ and either uv or pipx. Install uv or pipx, then try again.".into()),
    }
}

/// `assertEmbeddingModel`.
fn assert_model(model: &str) -> Result<String, String> {
    let m = model.trim();
    let part = |p: &str| {
        let mut c = p.chars();
        c.next().is_some_and(|f| f.is_ascii_alphanumeric())
            && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    };
    let ok = m
        .split_once('/')
        .is_some_and(|(a, b)| part(a) && part(b) && !b.contains('/'));
    if !ok {
        return Err(
            "Embedding model must be a Hugging Face model ID such as org/model-name".into(),
        );
    }
    if m.len() > 200 {
        return Err("Embedding model must be 200 characters or fewer".into());
    }
    Ok(m.to_owned())
}

fn clean_error(e: &str) -> String {
    let joined = e.split_whitespace().collect::<Vec<_>>().join(" ");
    joined.chars().take(1_000).collect()
}

fn write_owner_only(path: &FsPath, text: &str) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, text).map_err(|e| e.to_string())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())
}

/// Shared embedding: `cocoIndexEmbeddingSettings()`.
struct Shared {
    identity: String,
    label: String,
    settings: Value,
}

/// `boundModel()`: the `embedding` row and its index identity.
async fn bound_model(
    state: &AppState,
) -> Result<(InstallHost, octipus_models::image_lane::ModelRow, String), String> {
    let host = InstallHost::load(state).await?;
    let row = EmbedHost::topic_row(&host, "embedding")
        .await
        .ok_or("Assign an embedding model on Topics before configuring CocoIndex.")?;
    let key = json!([
        row.name,
        row.provider,
        row.model_id,
        row.endpoint,
        row.metadata
            .get("embedPrefixes")
            .cloned()
            .unwrap_or(Value::Null),
    ]);
    let identity = format!(
        "octipus-{}",
        &hex(&Sha256::digest(key.to_string().as_bytes()))[..24]
    );
    Ok((host, row, identity))
}

async fn shared_settings(state: &AppState) -> Result<Shared, String> {
    let (_, row, identity) = bound_model(state).await?;
    let token = std::fs::read_to_string(home().join(".octipus").join("mcp-token"))
        .map(|t| t.trim().to_owned())
        .unwrap_or_default();
    if token.is_empty() {
        return Err(
            "Octipus API token unavailable. Restart Octipus before setting up CocoIndex.".into(),
        );
    }
    let port = setting(state, "api.port")
        .await
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .or_else(|| std::env::var("API_PORT").ok()?.parse().ok())
        .unwrap_or(3000);
    let base = format!("http://127.0.0.1:{port}{EMBEDDING_PATH}");
    Ok(Shared {
        settings: json!({
            "embedding": { "provider": "litellm", "model": format!("openai/{identity}"), "min_interval_ms": 500,
                "indexing_params": { "input_type": "document" }, "query_params": { "input_type": "query" } },
            "envs": { "OPENAI_API_BASE": format!("{base}/document"), "OPENAI_API_KEY": token },
            "daemon": { "idle_timeout_minutes": 10, "keep_alive_with_mcp": false },
        }),
        identity,
        label: row.name,
    })
}

fn progress(phase: &str, message: &str) -> Value {
    json!({ "phase": phase, "message": message })
}

fn set_state(generation: u64, f: impl FnOnce(&mut Map<String, Value>)) {
    let mut s = svc();
    if s.generation == generation {
        f(&mut s.state);
    }
}

/// `runInstall`.
#[allow(clippy::too_many_lines)]
async fn run_install(
    state: Arc<AppState>,
    generation: u64,
    workspace: String,
    model: String,
    cancel: watch::Receiver<bool>,
    shared: Option<Value>,
    embedding: Value,
) -> Result<(), String> {
    let preferred =
        managed_server().and_then(|s| s.get("command").and_then(Value::as_str).map(str::to_owned));
    let mut command = find_command(preferred).await;
    let needs = match &command {
        None => true,
        Some(c) => shared.is_none() && !has_local_embeddings(c, &cancel).await,
    };
    if needs {
        set_state(generation, |st| {
            st.insert(
                "progress".into(),
                progress(
                    "install",
                    if shared.is_some() {
                        "Installing CocoIndex Code"
                    } else {
                        "Installing CocoIndex Code and local embeddings"
                    },
                ),
            );
        });
        install_package(&cancel, shared.is_some()).await?;
        command = find_command(None).await;
        let Some(c) = &command else {
            return Err("Installation finished but the ccc executable could not be found".into());
        };
        if shared.is_none() && !has_local_embeddings(c, &cancel).await {
            return Err("CocoIndex Code was installed without the sentence-transformers local embedding backend".into());
        }
    }
    let command = command.unwrap_or_default();
    {
        let mut s = svc();
        s.discovered = true;
        s.command = Some(command.clone());
        s.state.insert("installed".into(), true.into());
        if s.generation != generation {
            return Ok(());
        }
        s.state.insert("status".into(), "configuring".into());
        s.state.insert(
            "progress".into(),
            progress("initialize", "Initializing the selected workspace"),
        );
    }
    if workspace.contains(',') || workspace.contains('=') {
        return Err("CocoIndex Code workspace paths cannot contain commas or equals signs".into());
    }
    let metadata_path = index_dir(&workspace).join(INDEX_METADATA_FILE);
    let previous = std::fs::read_to_string(&metadata_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v.get("embeddingModel")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    // ponytail: JSON is valid YAML; ccc's PyYAML reads it, so no YAML emitter.
    let settings = shared.clone().unwrap_or_else(|| {
        json!({
            "embedding": { "provider": "sentence-transformers", "model": model, "min_interval_ms": 500 },
            "daemon": { "idle_timeout_minutes": 10, "keep_alive_with_mcp": false },
        })
    });
    write_owner_only(
        &config_dir().join("global_settings.yml"),
        &format!("{settings:#}\n"),
    )?;
    let env = managed_env(&workspace);
    let o = |timeout| RunOpts {
        cwd: Some(&workspace),
        env: &env,
        timeout,
        cancel: Some(cancel.clone()),
    };
    let s = |e: RunError| e.to_string();
    run(&command, &["init", "--force"], o(COMMAND_TIMEOUT))
        .await
        .map_err(s)?;
    run(&command, &["daemon", "stop"], o(COMMAND_TIMEOUT))
        .await
        .map_err(s)?;
    if previous.as_deref().is_some_and(|p| p != model) {
        run(&command, &["reset", "--force"], o(COMMAND_TIMEOUT))
            .await
            .map_err(s)?;
    }
    let meta = json!({
        "workspacePath": workspace,
        "embeddingProvider": embedding["provider"],
        "embeddingModel": model,
    });
    write_owner_only(
        &metadata_path,
        &serde_json::to_string_pretty(&meta).unwrap_or_default(),
    )?;
    set_state(generation, |st| {
        st.insert(
            "progress".into(),
            progress(
                "initialize",
                if shared.is_some() {
                    "Building the code index with the Octipus embedding model"
                } else {
                    "Downloading the local model and building the initial code index"
                },
            ),
        );
    });
    run(&command, &["index"], o(INDEX_TIMEOUT))
        .await
        .map_err(s)?;
    if svc().generation != generation {
        return Ok(());
    }
    set_state(generation, |st| {
        st.insert("status".into(), "connecting".into());
        st.insert(
            "progress".into(),
            progress("connect", "Connecting the CocoIndex Code MCP server"),
        );
    });
    let mut server_env: Map<String, Value> = env
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
        .collect();
    server_env.insert(MANAGED_ENV.into(), MANAGED_MARKER.into());
    server_env.insert(
        "OCTIPUS_COCOINDEX_EMBEDDING_MODEL".into(),
        embedding["model"].clone(),
    );
    server_env.insert(
        "OCTIPUS_COCOINDEX_EMBEDDING_SOURCE".into(),
        if shared.is_some() { "octipus" } else { "local" }.into(),
    );
    let server = json!({
        "id": SERVER_ID,
        "name": "CocoIndex Code",
        "command": command,
        "args": ["mcp"],
        "cwd": workspace,
        "env": server_env,
        "isEnabled": true,
        "transport": "stdio",
        "requestTimeoutMs": FIRST_INDEX_TIMEOUT_MS,
        "stderrAsError": false,
    });
    let b = bridge();
    let store = Store(Arc::clone(&state));
    b.disconnect(SERVER_ID).await;
    if svc().generation != generation {
        return Ok(());
    }
    b.add_server(&store, server.clone())
        .await
        .map_err(|e| e.message().to_owned())?;
    if svc().generation != generation {
        let _ = b.remove_server(&store, SERVER_ID).await;
        return Ok(());
    }
    let connected = b
        .connect(server.as_object().cloned().unwrap_or_default())
        .await;
    if svc().generation != generation {
        b.disconnect(SERVER_ID).await;
        if managed_server().is_some() {
            let _ = b.remove_server(&store, SERVER_ID).await;
        }
        return Ok(());
    }
    let conn = connected?;
    let catalog = conn.catalog();
    if catalog.status.name() != "connected" {
        return Err(catalog
            .error
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "CocoIndex Code MCP server did not connect".into()));
    }
    if !catalog
        .tools
        .iter()
        .any(|t| t.get("name").and_then(Value::as_str) == Some("search"))
    {
        b.disconnect(SERVER_ID).await;
        return Err("CocoIndex Code connected without its required search tool".into());
    }
    let mut done = Map::new();
    done.insert("id".into(), SERVER_ID.into());
    done.insert("installed".into(), true.into());
    done.insert("configured".into(), true.into());
    done.insert("workspacePath".into(), workspace.into());
    done.insert("status".into(), "connected".into());
    done.insert("embedding".into(), embedding);
    set_state(generation, |st| *st = done);
    Ok(())
}

/// `getStatus()`.
async fn get_status() -> Map<String, Value> {
    let (generation, known) = {
        let s = svc();
        if job_running(&s) {
            return s.state.clone();
        }
        (s.generation, s.discovered.then(|| s.command.clone()))
    };
    let mut current = base_status();
    let installed = if let Some(c) = known {
        c
    } else {
        {
            let configured = current["configured"] == true;
            let preferred = if configured {
                managed_server()
                    .and_then(|s| s.get("command").and_then(Value::as_str).map(str::to_owned))
            } else {
                None
            };
            let found = find_command(preferred).await;
            let mut s = svc();
            if job_running(&s) || s.removing || s.generation != generation {
                return s.state.clone();
            }
            s.discovered = true;
            s.command.clone_from(&found);
            found
        }
    };
    let configured = current["configured"] == true;
    current.insert("installed".into(), installed.is_some().into());
    if installed.is_none() && !configured {
        current.insert("status".into(), "not_installed".into());
    } else if installed.is_none() {
        current.insert("status".into(), "error".into());
        current.insert(
            "error".into(),
            "CocoIndex Code is configured but the ccc executable is unavailable".into(),
        );
    }
    let mut s = svc();
    if let Some(e) = &s.setup_error {
        current.insert("status".into(), "error".into());
        current.insert("error".into(), e.clone().into());
    }
    s.state.clone_from(&current);
    current
}

/// `install(workspacePath, embeddingModel, source)`.
async fn start_install(
    state: &Arc<AppState>,
    workspace: String,
    model: Option<String>,
    octipus: bool,
) -> Result<Map<String, Value>, String> {
    {
        let s = svc();
        if s.removing {
            return Err("CocoIndex Code removal is still in progress".into());
        }
        if job_running(&s) {
            return Ok(s.state.clone());
        }
    }
    if bridge()
        .server_configs()
        .iter()
        .any(|s| is_ours(s) && !is_managed(s))
    {
        return Err(format!(
            "An unmanaged MCP server already uses the ID {SERVER_ID}; rename or remove it first"
        ));
    }
    let shared = if octipus {
        Some(shared_settings(state).await?)
    } else {
        None
    };
    let model = match &shared {
        Some(s) => s.identity.clone(),
        None => assert_model(model.as_deref().unwrap_or(DEFAULT_MODEL))?,
    };
    let emb = embedding(
        shared.is_some(),
        shared.as_ref().map_or(model.as_str(), |s| s.label.as_str()),
    );
    let mut s = svc();
    if s.removing {
        return Err("CocoIndex Code removal is still in progress".into());
    }
    if job_running(&s) {
        return Ok(s.state.clone());
    }
    s.generation += 1;
    let generation = s.generation;
    let (tx, rx) = watch::channel(false);
    s.cancel = Some(tx);
    s.setup_error = None;
    let mut st = base_status();
    st.insert("status".into(), "installing".into());
    st.shift_remove("error");
    st.insert(
        "progress".into(),
        progress("install", "Checking CocoIndex Code installation"),
    );
    st.insert("workspacePath".into(), workspace.clone().into());
    st.insert("embedding".into(), emb.clone());
    s.state.clone_from(&st);
    let state = Arc::clone(state);
    let settings = shared.map(|s| s.settings);
    s.job = Some(tokio::spawn(async move {
        let result = run_install(
            state,
            generation,
            workspace.clone(),
            model,
            rx,
            settings,
            emb,
        )
        .await;
        if let Err(e) = result {
            let command = svc().command.clone();
            stop_daemon(command.as_deref(), &workspace).await;
            let mut s = svc();
            if s.generation == generation {
                let msg = clean_error(&e);
                tracing::error!(err = %e, "CocoIndex Code setup failed");
                s.state.insert("status".into(), "error".into());
                s.state.insert("error".into(), msg.clone().into());
                s.state.shift_remove("progress");
                s.setup_error = Some(msg);
            }
        }
        let mut s = svc();
        if s.generation == generation {
            s.cancel = None;
        }
    }));
    Ok(st)
}

/// `remove()`.
async fn run_remove(state: &Arc<AppState>) -> Map<String, Value> {
    let _one = REMOVE.lock().await;
    let (pending, workspace, command) = {
        let mut s = svc();
        s.removing = true;
        if let Some(c) = s.cancel.take() {
            let _ = c.send(true);
        }
        s.generation += 1;
        s.setup_error = None;
        (
            s.job.take(),
            s.state
                .get("workspacePath")
                .and_then(Value::as_str)
                .map(str::to_owned),
            s.command.clone(),
        )
    };
    if let Some(job) = pending {
        let _ = job.await;
    }
    if let Some(ws) = &workspace {
        stop_daemon(command.as_deref(), ws).await;
    }
    if managed_server().is_some() {
        let _ = bridge()
            .remove_server(&Store(Arc::clone(state)), SERVER_ID)
            .await;
    }
    let mut s = svc();
    let installed = s.command.clone().is_some();
    let mut st = Map::new();
    st.insert("id".into(), SERVER_ID.into());
    st.insert("installed".into(), installed.into());
    st.insert("configured".into(), false.into());
    st.insert("workspacePath".into(), Value::Null);
    st.insert(
        "status".into(),
        if installed {
            "disconnected"
        } else {
            "not_installed"
        }
        .into(),
    );
    st.insert("embedding".into(), embedding(false, DEFAULT_MODEL));
    s.state.clone_from(&st);
    s.removing = false;
    st
}

/// `redactCocoIndexStatus`.
fn redact(mut s: Map<String, Value>) -> Map<String, Value> {
    s.shift_remove("error");
    s.shift_remove("progress");
    s.insert("workspacePath".into(), Value::Null);
    s
}

/// `resolveCocoIndexWorkspacePath(input, principal)`.
async fn resolve_workspace(state: &AppState, input: &str, p: &Principal) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Workspace path is required".into());
    }
    if trimmed.contains('\0') {
        return Err("Workspace path contains a null byte".into());
    }
    let root_cfg = setting(state, "workspace.rootPath")
        .await
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "./workspace".into());
    let abs = |p: &str| std::path::absolute(p).unwrap_or_else(|_| PathBuf::from(p));
    let root = abs(&root_cfg);
    let lexical = if FsPath::new(trimmed).is_absolute() {
        abs(trimmed)
    } else {
        abs(&root.join(trimmed).to_string_lossy())
    };
    let not_dir = || {
        format!(
            "Workspace path does not exist or is not a directory: {}",
            lexical.display()
        )
    };
    let candidate = std::fs::canonicalize(&lexical).map_err(|_| not_dir())?;
    if !candidate.is_dir() {
        return Err(not_dir());
    }
    let user_root = match (&p.user, &p.workspace) {
        (_, Some(Workspace::Shared { id, .. })) => root.join("spaces").join(id).join("files"),
        (Some(u), ws) => {
            let id = match ws {
                Some(Workspace::Personal { id }) => Some(id.clone()),
                _ => None,
            };
            let seg = match (state.db().ok(), id) {
                (Some(db), Some(id)) => sqlx::query_scalar::<_, String>(
                    "SELECT files_dir FROM workspaces WHERE id::text = $1 AND user_id::text = $2 AND kind = 'personal'",
                )
                .bind(&id)
                .bind(&u.id)
                .fetch_optional(db)
                .await
                .ok()
                .flatten(),
                _ => None,
            };
            root.join("users")
                .join(&u.id)
                .join("workspaces")
                .join(seg.as_deref().unwrap_or("default"))
                .join("files")
        }
        (None, _) => root.clone(),
    };
    let extra: Vec<PathBuf> = setting(state, "workspace.additionalPaths")
        .await
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(abs)
        .collect();
    let under = [root, user_root]
        .into_iter()
        .chain(extra)
        .map(|r| std::fs::canonicalize(&r).unwrap_or(r))
        .any(|r| candidate.starts_with(&r));
    if !under {
        return Err("Workspace path must be under a configured workspace root".into());
    }
    Ok(candidate.to_string_lossy().into_owned())
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/code-index/cocoindex`.
pub(crate) async fn status(Extension(p): Extension<Principal>) -> Result<Reply, Failure> {
    let Some(u) = &p.user else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    let s = get_status().await;
    Ok(Reply::ok(Value::Object(if u.is_admin {
        s
    } else {
        redact(s)
    })))
}

fn str_len_ok(v: &Value, min: usize, max: usize) -> bool {
    v.as_str()
        .is_some_and(|s| (min..=max).contains(&js::utf16_len(s)))
}

/// `POST /api/code-index/cocoindex/install`.
pub(crate) async fn install(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let path = b
        .get("workspacePath")
        .filter(|v| str_len_ok(v, 1, 4096))
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let model = match b.get("embeddingModel") {
        None => None,
        Some(v) if str_len_ok(v, 1, 200) => v.as_str().map(str::to_owned),
        Some(_) => return Err(invalid()),
    };
    let octipus = match b.get("embeddingSource").map(Value::as_str) {
        None | Some(Some("local")) => false,
        Some(Some("octipus")) => true,
        Some(_) => return Err(invalid()),
    };
    if let Some(r) = admin(&p) {
        return Ok(r);
    }
    if octipus && !embedding_on(&state).await {
        return Ok(embedding_refused());
    }
    let out = async {
        let ws = resolve_workspace(&state, path, &p).await?;
        start_install(&state, ws, model, octipus).await
    }
    .await;
    Ok(match out {
        Ok(s) => Reply::status(StatusCode::ACCEPTED, Value::Object(s)),
        Err(e) => {
            tracing::warn!(err = %e, "CocoIndex setup rejected");
            error(StatusCode::BAD_REQUEST, &e)
        }
    })
}

/// `DELETE /api/code-index/cocoindex`.
pub(crate) async fn remove(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = admin(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(Value::Object(run_remove(&state).await)))
}

static EMBEDDING_ACTIVE: AtomicBool = AtomicBool::new(false);

/// `embedCocoIndex`: `Ok(None)` while another request embeds.
async fn embed_cocoindex(
    state: &AppState,
    input: Vec<String>,
    identity: &str,
    side: &str,
    user: &str,
) -> Result<Option<Value>, String> {
    let (host, row, current) = bound_model(state).await?;
    if identity != current {
        return Err(
            "Embedding configuration changed. Apply CocoIndex settings again to rebuild its index."
                .into(),
        );
    }
    if EMBEDDING_ACTIVE.swap(true, Ordering::AcqRel) {
        return Ok(None);
    }
    let out = async {
        let prefix = row.metadata.get("embedPrefixes").and_then(|p| p.get(side)).and_then(Value::as_str).unwrap_or_default();
        let ctx = EmbedContext {
            model_config_name: Some(row.name.clone()),
            user_id: Some(user.to_owned()),
            ..EmbedContext::default()
        };
        let mut vectors: Vec<Vec<f64>> = Vec::new();
        for chunk in input.chunks(8) {
            let batch: Vec<String> = chunk.iter().map(|t| format!("{prefix}{t}")).collect();
            let result = embed(&host, &batch, Some(&row.model_id), &ctx).await?;
            if result.len() != batch.len() {
                return Err("Embedding provider returned an incomplete batch".to_owned());
            }
            let dims = vectors.first().or(result.first()).map_or(0, Vec::len);
            if dims == 0 || result.iter().any(|v| v.len() != dims || v.iter().any(|x| !x.is_finite())) {
                return Err("Embedding provider returned invalid vectors".to_owned());
            }
            vectors.extend(result);
        }
        Ok(Some(json!({
            "object": "list",
            "model": identity,
            "data": vectors.into_iter().enumerate().map(|(index, embedding)| json!({ "object": "embedding", "index": index, "embedding": embedding })).collect::<Vec<_>>(),
        })))
    }
    .await;
    EMBEDDING_ACTIVE.store(false, Ordering::Release);
    out
}

/// `POST /api/code-index/cocoindex/{side}/embeddings`.
pub(crate) async fn embeddings(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(side): Path<String>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if side != "document" && side != "query" {
        return Err(Failure::Validation("params".into()));
    }
    let b = body_object(&body)?;
    let model = b
        .get("model")
        .filter(|v| str_len_ok(v, 1, 200))
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let big = |v: &Value| str_len_ok(v, 0, EMBED_BATCH_MAX);
    let raw: Vec<String> = match b.get("input") {
        Some(v @ Value::String(s)) if big(v) => vec![s.clone()],
        Some(Value::Array(a)) if (1..=64).contains(&a.len()) && a.iter().all(big) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => return Err(invalid()),
    };
    if b.get("encoding_format").is_some_and(|v| !v.is_string()) {
        return Err(invalid());
    }
    let input_type = match b.get("input_type").map(Value::as_str) {
        None => None,
        Some(Some(t @ ("document" | "query"))) => Some(t.to_owned()),
        Some(_) => return Err(invalid()),
    };
    let Some(user) = p.user.as_ref() else {
        return Ok(error(StatusCode::UNAUTHORIZED, "Not authenticated"));
    };
    if !user.is_admin {
        return Ok(error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    if !embedding_on(&state).await {
        return Ok(embedding_refused());
    }
    if raw.iter().map(|t| js::utf16_len(t)).sum::<usize>() > EMBED_BATCH_MAX {
        return Ok(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Embedding batch too large",
        ));
    }
    let inputs: Vec<String> = raw
        .iter()
        .map(|t| utf16_slice(t, EMBED_MAX_CHARS))
        .collect();
    let side = input_type.unwrap_or(side);
    Ok(
        match embed_cocoindex(&state, inputs, model, &side, &user.id).await {
            Ok(Some(v)) => Reply::ok(v),
            Ok(None) => error(
                StatusCode::TOO_MANY_REQUESTS,
                "Embedding request already active; retry shortly",
            ),
            Err(e) => error(StatusCode::SERVICE_UNAVAILABLE, &e),
        },
    )
}

/// `text.slice(0, n)` in UTF-16 units (a split surrogate pair is dropped).
fn utf16_slice(s: &str, n: usize) -> String {
    let mut used = 0;
    s.chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= n
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_ids_follow_node() {
        assert!(assert_model(" org/model-1.2_x ").is_ok());
        assert!(assert_model("model").is_err());
        assert!(assert_model("a/b/c").is_err());
        assert!(assert_model("-a/b").is_err());
        assert!(assert_model(&format!("a/{}", "b".repeat(200))).is_err());
    }

    #[test]
    fn the_indexes_below_a_folder_are_found_by_what_they_index() {
        let dir = tempfile::tempdir().unwrap();
        for (name, of) in [
            ("a", "/w/one"),
            ("b", "/w/one/files/repo"),
            ("c", "/w/one-more"),
        ] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::write(
                dir.path().join(name).join(INDEX_METADATA_FILE),
                json!({ "workspacePath": of }).to_string(),
            )
            .unwrap();
        }
        std::fs::create_dir(dir.path().join("broken")).unwrap();
        let mut found = below(dir.path(), &["/w/one".into()]);
        found.sort();
        assert_eq!(
            found,
            [("/w/one", "a"), ("/w/one/files/repo", "b")]
                .map(|(of, at)| (PathBuf::from(of), dir.path().join(at)))
        );
    }

    #[test]
    fn index_dir_and_env_use_the_workspace_hash() {
        let env = managed_env("/w");
        let mapping = &env
            .iter()
            .find(|(k, _)| k == "COCOINDEX_CODE_DB_PATH_MAPPING")
            .unwrap()
            .1;
        // sha256("/w")[..24]
        let expected = hex(&Sha256::digest(b"/w"));
        assert!(mapping.starts_with("/w="));
        assert!(mapping.ends_with(&expected[..24]));
        assert_eq!(utf16_slice("a😀b", 2), "a");
        assert_eq!(utf16_slice("a😀b", 3), "a😀");
        assert_eq!(clean_error("  a \n b  "), "a b");
    }

    #[test]
    fn redaction_hides_error_progress_and_path() {
        let mut s = Map::new();
        s.insert("id".into(), SERVER_ID.into());
        s.insert("workspacePath".into(), "/x".into());
        s.insert("error".into(), "e".into());
        s.insert("progress".into(), json!({}));
        assert_eq!(
            Value::Object(redact(s)),
            json!({ "id": SERVER_ID, "workspacePath": null })
        );
    }

    #[tokio::test]
    async fn run_reports_node_errors() {
        let e = run("/nonexistent/ccc", &[], RunOpts::default())
            .await
            .unwrap_err();
        assert_eq!(e.code.as_deref(), Some("ENOENT"));
        let e = run("sh", &["-c", "echo boom >&2; exit 3"], RunOpts::default())
            .await
            .unwrap_err();
        assert_eq!(e.message, "sh failed: boom");
        assert_eq!(e.code.as_deref(), Some("3"));
        let e = run(
            "sleep",
            &["5"],
            RunOpts {
                timeout: Duration::from_millis(100),
                ..RunOpts::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code.as_deref(), Some("ETIMEDOUT"));
        let (tx, rx) = watch::channel(false);
        let h = tokio::spawn(async move {
            run(
                "sleep",
                &["5"],
                RunOpts {
                    cancel: Some(rx),
                    ..RunOpts::default()
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(true).unwrap();
        assert_eq!(
            h.await.unwrap().unwrap_err().code.as_deref(),
            Some("ABORT_ERR")
        );
        assert_eq!(
            run("echo", &["hi"], RunOpts::default()).await.unwrap(),
            "hi\n"
        );
    }
}
