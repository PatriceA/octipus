//! Node's tool registry as the dark `/api/tools*` and `/api/roles` routes
//! read it (src/tools/registry.ts): the manifests `registerBuiltinTools`
//! registers, recorded from Node into `tool_registry.json` by
//! `tests/tool-registry-peer.ts`, the module that owns each tool
//! (`isToolOn`, src/core/modules/registry.ts) and the availability checks
//! the manifests override (`checkAvailability`); and the dark `/api/tools*`
//! routes over it (mounted when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `tools`).
//! The execute route stays [`super::tools`] (filesystem and shell native,
//! every other tool id Node's until its group's executor is ported).
//!
//! ponytail: the snapshot holds the built-in tools only. Tools a plugin
//! package or an extension registers in Node are not listed here until the
//! plugin runtime is Rust's (P3–P8).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::notes::body_object;
use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Native, Principal, Reply};

/// One registered tool.
#[derive(Deserialize)]
pub(crate) struct Registered {
    /// `getManifest()`, as Node serializes it.
    pub manifest: Value,
    /// `isInitialized`.
    pub initialized: bool,
    /// `getToolHandlers()`: name, description, parameters.
    pub handlers: Vec<Value>,
    /// The manifest overrides `checkAvailability` (else: available).
    #[serde(rename = "checksAvailability")]
    checks_availability: bool,
}

impl Registered {
    pub(crate) fn id(&self) -> &str {
        self.manifest
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Module {
    id: String,
    depends_on: Vec<String>,
    tools: Vec<String>,
}

#[derive(Deserialize)]
struct Snapshot {
    modules: Vec<Module>,
    manifests: Vec<Registered>,
}

static SNAPSHOT: LazyLock<Snapshot> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tool_registry.json")).unwrap_or_else(|err| {
        tracing::error!(%err, "tool_registry.json does not parse; the registry is empty");
        Snapshot {
            modules: vec![],
            manifests: vec![],
        }
    })
});

/// Every registered tool, in registration order (`getAll`).
pub(crate) fn all() -> &'static [Registered] {
    &SNAPSHOT.manifests
}

/// `registry.get(id)`.
pub(crate) fn get(id: &str) -> Option<&'static Registered> {
    all().iter().find(|t| t.id() == id)
}

/// The modules that are on (`enabledModules`): listed in `modules.enabled`
/// and every module they depend on on too.
pub(crate) fn modules_on(listed: &[String]) -> HashSet<&'static str> {
    fn visit(
        id: &str,
        listed: &[String],
        on: &mut HashSet<&'static str>,
        seen: &mut HashSet<String>,
    ) -> bool {
        let Some(m) = SNAPSHOT.modules.iter().find(|m| m.id == id) else {
            return false;
        };
        if on.contains(m.id.as_str()) {
            return true;
        }
        if !listed.contains(&m.id) || !seen.insert(m.id.clone()) {
            return false;
        }
        let ok = m.depends_on.iter().all(|d| visit(d, listed, on, seen));
        if ok {
            on.insert(m.id.as_str());
        }
        ok
    }
    let mut on = HashSet::new();
    for id in listed {
        visit(id, listed, &mut on, &mut HashSet::new());
    }
    on
}

/// `isToolOn`: a core tool, or one whose module is on.
pub(crate) fn is_tool_on(tool: &str, on: &HashSet<&str>) -> bool {
    if matches!(tool, "browser" | "browser-ext" | "visual") && crate::policy::current().browser_off
    {
        return false;
    }
    SNAPSHOT
        .modules
        .iter()
        .find(|m| m.tools.iter().any(|t| t == tool))
        .is_none_or(|m| on.contains(m.id.as_str()))
}

/// The modules that are on under the current settings.
pub(crate) async fn enabled_modules(native: &Native) -> HashSet<&'static str> {
    let listed = native
        .settings()
        .current()
        .await
        .map(|s| s.modules_enabled.clone())
        .unwrap_or_default();
    modules_on(&listed)
}

/// `ToolAvailability`.
pub(crate) struct Availability {
    pub available: bool,
    pub degraded: bool,
    pub reason: Option<String>,
}

impl Availability {
    const fn yes() -> Self {
        Self {
            available: true,
            degraded: false,
            reason: None,
        }
    }

    fn no(reason: &str) -> Self {
        Self {
            available: false,
            degraded: false,
            reason: Some(reason.to_owned()),
        }
    }
}

const CHROMIUM_OVERRIDE: &str = "OCTIPUS_CHROMIUM_PATH";

pub(super) fn chromium_install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Install Google Chrome or Chromium, or set OCTIPUS_CHROMIUM_PATH to an absolute browser executable path. Then probe again."
    } else {
        "Install your distribution’s Chromium package or Google Chrome, or set OCTIPUS_CHROMIUM_PATH to an absolute browser executable path. Then probe again."
    }
}

fn executable(path: &FsPath) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Find the newest complete Chromium revision rather than pinning a specific
/// Playwright version. Headless shell packages cannot replace full Chromium.
fn cached_chromium(cache: &FsPath) -> Option<PathBuf> {
    const LAYOUTS: &[&str] = if cfg!(target_os = "macos") {
        &[
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        ]
    } else {
        &["chrome-linux64/chrome", "chrome-linux/chrome"]
    };
    std::fs::read_dir(cache)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let revision = name
                .to_str()?
                .strip_prefix("chromium-")?
                .parse::<u64>()
                .ok()?;
            let path = LAYOUTS
                .iter()
                .map(|layout| entry.path().join(layout))
                .find(|path| executable(path))?;
            Some((revision, path))
        })
        .max_by_key(|(revision, _)| *revision)
        .map(|(_, path)| path)
}

fn discover_chromium(
    explicit: Option<&OsStr>,
    path: &OsStr,
    system: &[&str],
    cache: Option<&FsPath>,
) -> Result<PathBuf, String> {
    if let Some(explicit) = explicit {
        let path = FsPath::new(explicit);
        return (path.is_absolute() && executable(path))
            .then(|| path.to_path_buf())
            .ok_or_else(|| {
                format!(
                    "{CHROMIUM_OVERRIDE} must point to an absolute executable file ({})",
                    path.display()
                )
            });
    }
    const NAMES: &[&str] = &[
        "chromium",
        "chromium-browser",
        "google-chrome-stable",
        "google-chrome",
    ];
    NAMES
        .iter()
        .flat_map(|name| {
            std::env::split_paths(path)
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(move |dir| dir.join(name))
        })
        .chain(system.iter().map(PathBuf::from))
        .find(|path| executable(path))
        .or_else(|| cache.and_then(cached_chromium))
        .and_then(|path| std::path::absolute(path).ok())
        .ok_or_else(|| {
            format!(
                "Chromium or Google Chrome was not found. {}",
                chromium_install_hint()
            )
        })
}

pub(crate) fn chromium_executable() -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let explicit = std::env::var_os(CHROMIUM_OVERRIDE).filter(|p| !p.is_empty());
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let system = if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ][..]
    } else {
        &[
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome",
            "/snap/bin/chromium",
        ][..]
    };
    let cache = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(target_os = "macos") {
                home.map(|home| home.join("Library/Caches/ms-playwright"))
            } else {
                std::env::var_os("XDG_CACHE_HOME")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| home.map(|home| home.join(".cache")))
                    .map(|base| base.join("ms-playwright"))
            }
        });
    discover_chromium(explicit.as_deref(), &path, system, cache.as_deref())
}

/// A program that must exit 0 within 5 s (`promisify(exec)(cmd, {timeout: 5000})`).
async fn runs(program: &str, args: &[&str]) -> bool {
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(
        tokio::time::timeout(Duration::from_secs(5), child).await,
        Ok(Ok(s)) if s.success()
    )
}

/// `vault.getByName('system', name)` is set (Node's OAuth checks read it,
/// with the access counted).
async fn system_secret_set(native: &Native, name: &str) -> bool {
    let Ok(keys) = native.vault_keys().await else {
        return false;
    };
    matches!(
        super::vault::get_by_name(&native.db, &keys, "system", name).await,
        Ok(Some(v)) if !v.is_empty()
    )
}

pub(super) fn websearch_provider() -> &'static str {
    if octipus_tools::websearch::WebSearchConfig::from_env()
        .searxng_url
        .is_empty()
    {
        if octipus_tools::websearch::brave_enabled() {
            "Configured Brave Search"
        } else {
            "Built-in Mwmbl"
        }
    } else {
        "Configured SearXNG"
    }
}

/// `registry.checkAvailability(id)` (uncached: each request probes).
pub(crate) async fn availability(native: &Native, tool: &Registered) -> Availability {
    if tool.id() == "websearch" {
        return Availability {
            reason: Some(format!(
                "{}. Run capability checks to test a live query.",
                websearch_provider()
            )),
            ..Availability::yes()
        };
    }
    if !tool.checks_availability {
        return Availability::yes();
    }
    match tool.id() {
        "browser" => match chromium_executable() {
            Ok(_) => Availability::yes(),
            Err(reason) => Availability::no(&reason),
        },
        "docker" => {
            if runs("docker", &["info"]).await {
                Availability::yes()
            } else {
                Availability::no("Docker not installed or not running")
            }
        }
        "github" => {
            if runs("gh", &["auth", "status"]).await {
                Availability::yes()
            } else {
                Availability::no("GitHub CLI (gh) not installed or not authenticated")
            }
        }
        "google-workspace" => {
            if system_secret_set(native, "google_oauth_client_id").await {
                Availability::yes()
            } else {
                Availability::no("Google OAuth credentials not configured")
            }
        }
        "microsoft365" => {
            if system_secret_set(native, "microsoft_oauth_client_id").await {
                Availability::yes()
            } else {
                Availability::no("Microsoft OAuth credentials not configured")
            }
        }
        "email-processor" => {
            if system_secret_set(native, "google_oauth_client_id").await
                || system_secret_set(native, "microsoft_oauth_client_id").await
            {
                Availability::yes()
            } else {
                Availability::no(
                    "No email provider configured (Google or Microsoft OAuth required)",
                )
            }
        }
        "visual" => match super::topics::see_none(&native.db).await {
            Some(reason) => Availability::no(&reason),
            None if chromium_executable().is_ok() => Availability::yes(),
            None => Availability::no(&format!(
                "No capture backend available. {} You can also connect the Browser Extension.",
                chromium_install_hint()
            )),
        },
        "voice" => {
            let provider = native
                .settings()
                .current()
                .await
                .and_then(|s| s.service.get("voice.telephonyProvider").cloned())
                .and_then(|v| v.as_str().map(str::to_owned))
                .filter(|v| !v.is_empty());
            // ponytail: a configured provider counts as healthy; Node asks
            // the provider (`checkHealth`), owned by the voice dark items.
            if provider.is_some() {
                Availability::yes()
            } else {
                Availability::no("No telephony provider configured (voice.telephonyProvider)")
            }
        }
        _ => Availability::yes(),
    }
}

// ── the dark `/api/tools*` routes (src/api/routes/tools.ts) ──────────────

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Authentication required" }),
    )
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("no native database"))
}

/// `mayRunDirectly`: one of `general`'s own tools, MCP excluded.
fn may_run_directly(id: &str, general: &[String]) -> bool {
    !id.starts_with("mcp") && general.iter().any(|g| g == id)
}

/// A manifest member, absent when Node's object has none.
fn put(o: &mut Map<String, Value>, m: &Value, key: &str) {
    if let Some(v) = m.get(key) {
        o.insert(key.into(), v.clone());
    }
}

/// An enabled environment profile of `user` exists
/// (`configuredExecutionEnvironments`).
async fn has_environment(native: &Native, user: &str) -> bool {
    let Some(snap) = native.settings().current().await else {
        return false;
    };
    snap.service
        .get("security.executionEnvironments")
        .and_then(Value::as_array)
        .is_some_and(|all| {
            all.iter().any(|e| {
                e.get("userId").and_then(Value::as_str) == Some(user)
                    && e.get("enabled").and_then(Value::as_bool) != Some(false)
            })
        })
}

/// `status` and `statusReason` of one manifest for `user`.
async fn status_of(native: &Native, tool: &Registered, envs: bool) -> (String, Option<Value>) {
    let avail = availability(native, tool).await;
    let env_check = envs
        && tool
            .manifest
            .pointer("/execution/kind")
            .and_then(Value::as_str)
            == Some("environment");
    let status = if !avail.available {
        if env_check { "degraded" } else { "inactive" }
    } else if avail.degraded {
        "degraded"
    } else {
        "active"
    };
    let reason = if !avail.available && env_check {
        Some(json!(
            "Availability depends on the selected environment. Test it in Settings → Environments & Access."
        ))
    } else if status == "active" && tool.id() != "websearch" {
        None
    } else {
        avail.reason.map(Value::from)
    };
    (status.to_owned(), reason)
}

/// `GET /api/tools`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let on = enabled_modules(native).await;
    let enabled = all().iter().filter(|t| is_tool_on(t.id(), &on));
    if !user.is_admin {
        let general = super::roles::general_tool_ids(&native.db).await?;
        let tools: Vec<Value> = enabled
            .filter(|t| may_run_directly(t.id(), &general) && t.initialized)
            .map(|t| {
                let m = &t.manifest;
                let mut o = Map::new();
                for k in ["id", "name", "version", "description", "execution"] {
                    put(&mut o, m, k);
                }
                let subs: Vec<Value> = m
                    .get("tools")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|s| {
                        let mut o = Map::new();
                        for k in ["name", "description", "parameters"] {
                            put(&mut o, s, k);
                        }
                        Value::Object(o)
                    })
                    .collect();
                o.insert("tools".into(), json!(subs));
                Value::Object(o)
            })
            .collect();
        return Ok(Reply::ok(json!({ "tools": tools })));
    }
    let envs = has_environment(native, &user.id).await;
    let mut tools = vec![];
    for t in enabled {
        let (status, reason) = status_of(native, t, envs).await;
        let m = &t.manifest;
        let mut o = Map::new();
        for k in [
            "id",
            "name",
            "version",
            "description",
            "author",
            "execution",
        ] {
            put(&mut o, m, k);
        }
        o.insert("isInitialized".into(), json!(t.initialized));
        o.insert("status".into(), json!(status));
        if let Some(r) = reason {
            o.insert("statusReason".into(), r);
        }
        put(&mut o, m, "permissions");
        let subs: Vec<Value> = m
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|s| {
                let mut o = Map::new();
                for k in ["name", "description", "parameters", "returns"] {
                    put(&mut o, s, k);
                }
                Value::Object(o)
            })
            .collect();
        o.insert("tools".into(), json!(subs));
        tools.push(Value::Object(o));
    }
    Ok(Reply::ok(json!({ "tools": tools })))
}

/// One handler as `/api/tools/all` lists it.
fn handler_json(h: &Value, tool: &str) -> Value {
    let mut o = Map::new();
    for k in ["name", "description", "parameters"] {
        put(&mut o, h, k);
    }
    o.insert("source".into(), json!("tool"));
    o.insert("toolId".into(), json!(tool));
    Value::Object(o)
}

/// `GET /api/tools/all`.
// ponytail: the MCP bridge's tools (`getMCPBridge().getAllTools()`) are
// Node's connected servers; none are listed here until the bridge is Rust's.
pub(crate) async fn list_all(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let on = enabled_modules(native).await;
    let tools: Vec<Value> = if user.is_admin {
        all()
            .iter()
            .filter(|t| t.initialized && is_tool_on(t.id(), &on))
            .flat_map(|t| t.handlers.iter().map(|h| handler_json(h, t.id())))
            .collect()
    } else {
        // `getToolHandlersForTools(general's tools)`: in the role's order,
        // skipping unknown and off tools.
        let general = super::roles::general_tool_ids(&native.db).await?;
        let mut out = vec![];
        for id in general.iter().filter(|id| *id != "mcp") {
            let Some(t) = get(id) else { continue };
            if !is_tool_on(id, &on) || !t.initialized {
                continue;
            }
            // ponytail: Node skips a tool its availability cache marks down
            // (fresh within 60 s); this lists it, as Node does on a cold cache.
            out.extend(
                t.handlers
                    .iter()
                    .filter(|h| {
                        h["name"]
                            .as_str()
                            .is_none_or(|name| !super::tools::browser_script_admin_only(id, name))
                    })
                    .map(|h| handler_json(h, id)),
            );
        }
        out
    };
    Ok(Reply::ok(json!({ "tools": tools })))
}

/// `GET /api/tools/role-map`.
pub(crate) async fn role_map(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((code, body)) = admin_denied(&p) {
        return Ok(Reply::status(code, body));
    }
    let native = native(&state)?;
    let on = enabled_modules(native).await;
    let mut by_tool: Map<String, Value> = Map::new();
    let mut roles = vec![];
    for e in super::roles::registry(&native.db)
        .await?
        .into_iter()
        .filter(super::roles::Entry::loaded)
    {
        let tools: Vec<&String> = e.tool_ids.iter().filter(|t| is_tool_on(t, &on)).collect();
        for t in &tools {
            if let Value::Array(list) = by_tool.entry((*t).clone()).or_insert_with(|| json!([])) {
                list.push(json!(e.role));
            }
        }
        roles.push(json!({ "role": e.role, "defaultTopic": e.default_topic, "toolIds": tools }));
    }
    for list in by_tool.values_mut() {
        if let Value::Array(l) = list {
            // JS default sort: UTF-16 code units (the ids are ASCII).
            l.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        }
    }
    Ok(Reply::ok(json!({ "roles": roles, "byTool": by_tool })))
}

/// `expiresAt` as `toISOString`.
const EXPIRES: &str = "to_char(expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')";

/// `GET /api/tools/permissions`.
pub(crate) async fn permissions(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let db = state.db()?;
    let rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('toolId', skill_id, 'action', action, 'level', level, 'reason', reason,
           'expiresAt', {EXPIRES}, 'conditions', conditions)::text
         FROM skill_permissions WHERE user_id = $1::uuid"
    )))
    .bind(&user.id)
    .fetch_all(db)
    .await?;
    let permissions: Vec<Value> = rows
        .into_iter()
        .filter_map(|(t,)| serde_json::from_str(&t).ok())
        .collect();
    Ok(Reply::ok(json!({ "permissions": permissions })))
}

/// `new Date(text)` for the ISO forms a client sends; `None` when invalid.
fn parse_date(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    // ponytail: RFC 3339 and a bare date (UTC midnight); V8 also takes
    // looser forms, which a scoped grant does not need.
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|d| d.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc())
        })
}

/// `PUT /api/tools/permissions`.
#[allow(clippy::too_many_lines)] // body schema, scope rules and upsert, as in Node
pub(crate) async fn set_permission(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&body)?;
    let bad = || Failure::Validation("body".into());
    let text = |k: &str| match b.get(k) {
        Some(Value::String(s)) => Ok(Some(s.clone())),
        None => Ok(None),
        Some(_) => Err(bad()),
    };
    let (Some(tool), Some(action), Some(level)) =
        (text("toolId")?, text("action")?, text("level")?)
    else {
        return Err(bad());
    };
    if !matches!(level.as_str(), "ALLOW" | "ASK" | "DENY") {
        return Err(bad());
    }
    let reason = text("reason")?;
    let scope = match b.get("scope") {
        None => None,
        Some(Value::Object(s)) => {
            let field = |k: &str| match s.get(k) {
                Some(Value::String(v)) => Ok(Some(v.clone())),
                None => Ok(None),
                Some(_) => Err(bad()),
            };
            let Some(expires) = field("expiresAt")? else {
                return Err(bad());
            };
            Some((
                expires,
                field("sessionId")?,
                field("workspaceId")?,
                field("pathPattern")?,
                field("commandPattern")?,
            ))
        }
        Some(_) => return Err(bad()),
    };
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let db = state.db()?;
    let mut conditions = vec![];
    let mut expires_at = None;
    if let Some((expires, session, workspace, path, command)) = scope {
        let at = parse_date(&expires).filter(|d| *d > chrono::Utc::now());
        let scoped = [&session, &workspace, &path, &command]
            .iter()
            .any(|v| v.as_deref().is_some_and(|s| !s.is_empty()));
        let (Some(at), true) = (at, scoped) else {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "A scoped permission needs a future expiry and a session, workspace, path, or command scope." }),
            ));
        };
        for (kind, v) in [
            ("session", session),
            ("workspace", workspace),
            ("path_pattern", path),
            ("command_pattern", command),
        ] {
            if let Some(v) = v.filter(|v| !v.is_empty()) {
                conditions.push(json!({ "type": kind, "value": v }));
            }
        }
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT level::text FROM skill_permissions
             WHERE user_id = $1::uuid AND skill_id = $2 AND action = $3",
        )
        .bind(&user.id)
        .bind(&tool)
        .bind(&action)
        .fetch_optional(db)
        .await?;
        if existing.as_deref() == Some("DENY") && level == "ALLOW" {
            return Ok(Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": "This action is denied. Review and change the denial before granting unattended access." }),
            ));
        }
        expires_at = Some(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    let conditions = Value::Array(conditions).to_string();
    // `setPermission`: one row per (user, tool, action). An omitted reason
    // keeps the stored one.
    let (tool, action, level): (String, String, String) = sqlx::query_as(
        "INSERT INTO skill_permissions (user_id, skill_id, action, level, conditions,
           granted_by, reason, expires_at)
         VALUES ($1::uuid, $2, $3, $4::permission_level, $5::jsonb, $1::uuid, $6, $7::timestamptz)
         ON CONFLICT (user_id, skill_id, action) DO UPDATE SET level = excluded.level,
           conditions = excluded.conditions, granted_by = excluded.granted_by,
           reason = COALESCE(excluded.reason, skill_permissions.reason),
           expires_at = excluded.expires_at, updated_at = now()
         RETURNING skill_id, action, level::text",
    )
    .bind(&user.id)
    .bind(&tool)
    .bind(&action)
    .bind(&level)
    .bind(&conditions)
    .bind(&reason)
    .bind(&expires_at)
    .fetch_one(db)
    .await?;
    Ok(Reply::ok(json!({
        "permission": { "toolId": tool, "action": action, "level": level }
    })))
}

/// `DELETE /api/tools/permissions/{toolId}/{action}`.
pub(crate) async fn delete_permission(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path((tool, action)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    let Some(user) = p.user.as_ref() else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let deleted = sqlx::query(
        "DELETE FROM skill_permissions WHERE user_id = $1::uuid AND skill_id = $2 AND action = $3",
    )
    .bind(&user.id)
    .bind(&tool)
    .bind(&action)
    .execute(state.db()?)
    .await?
    .rows_affected()
        > 0;
    Ok(Reply::ok(json!({ "deleted": deleted })))
}

/// `discoverExtensions`: `~/.octipus/extensions/<name>.ts` and
/// `<name>/index.ts`, dot and underscore names skipped.
fn discovered_extensions() -> usize {
    let Some(home) = std::env::var_os("HOME") else {
        return 0;
    };
    let dir = PathBuf::from(home).join(".octipus/extensions");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.starts_with('_') {
                return false;
            }
            let path = e.path();
            (path.is_file() && path.extension().is_some_and(|x| x == "ts"))
                || (path.is_dir() && path.join("index.ts").exists())
        })
        .count()
}

/// `POST /api/tools/reload`.
// ponytail: extensions are TypeScript that only Node's runtime loads; this
// counts what Node would discover, as if every one loaded. The reload
// itself is Node's until the extension host is ported (plugins P3–P8).
pub(crate) async fn reload(Extension(p): Extension<Principal>) -> Reply {
    if let Some((code, body)) = admin_denied(&p) {
        return Reply::status(code, body);
    }
    let count = discovered_extensions();
    tracing::info!(count, "Extensions reloaded via WebUI");
    Reply::ok(json!({ "reloaded": true, "extensionCount": count }))
}

/// `GET /api/tools/{id}`.
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some((code, body)) = admin_denied(&p) {
        return Ok(Reply::status(code, body));
    }
    let Some(user) = p.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let on = enabled_modules(native).await;
    let Some(t) = get(&id).filter(|_| is_tool_on(&id, &on)) else {
        return Ok(Reply::ok(json!({ "error": "Tool not found" })));
    };
    let envs = has_environment(native, &user.id).await;
    let (status, reason) = status_of(native, t, envs).await;
    let m = &t.manifest;
    let mut o = Map::new();
    for k in [
        "id",
        "name",
        "version",
        "description",
        "author",
        "execution",
    ] {
        put(&mut o, m, k);
    }
    o.insert("isInitialized".into(), json!(t.initialized));
    o.insert("status".into(), json!(status));
    if let Some(r) = reason {
        o.insert("statusReason".into(), r);
    }
    put(&mut o, m, "permissions");
    put(&mut o, m, "tools");
    Ok(Reply::ok(Value::Object(o)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_chromium(path: &FsPath, mode: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn chromium_override_wins_and_rejects_bad_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let executable = tmp.path().join("custom chrome");
        let system = tmp.path().join("chromium");
        make_chromium(&executable, 0o755);
        make_chromium(&system, 0o755);
        let path = tmp.path().as_os_str();
        assert_eq!(
            discover_chromium(Some(executable.as_os_str()), path, &[], None),
            Ok(executable)
        );
        assert!(
            discover_chromium(Some(OsStr::new("chromium")), path, &[], None)
                .unwrap_err()
                .contains(CHROMIUM_OVERRIDE)
        );
        assert_eq!(discover_chromium(None, path, &[], None), Ok(system));
    }

    #[test]
    fn discovers_the_highest_executable_chromium_cache_revision() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let layout = if cfg!(target_os = "macos") {
            "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
        } else {
            "chrome-linux64/chrome"
        };
        let latest = cache.join("chromium-101").join(layout);
        for (dir, mode) in [
            ("chromium-95", 0o755),
            ("chromium-101", 0o755),
            ("chromium-102", 0o644),
            ("chromium_headless_shell-103", 0o755),
        ] {
            make_chromium(&cache.join(dir).join(layout), mode);
        }
        assert_eq!(
            discover_chromium(None, OsStr::new(""), &[], Some(cache)),
            Ok(latest)
        );
    }

    #[test]
    fn snapshot_parses_and_modules_gate_their_tools() {
        assert!(all().len() >= 40);
        assert!(get("filesystem").is_some_and(|t| t.initialized));
        let off = modules_on(&[]);
        assert!(is_tool_on("filesystem", &off));
        assert!(!is_tool_on("mail", &off));
        let on = modules_on(&["mail".into(), "nope".into()]);
        assert!(is_tool_on("mail", &on));
        assert!(!is_tool_on("cases", &on));
    }
}
