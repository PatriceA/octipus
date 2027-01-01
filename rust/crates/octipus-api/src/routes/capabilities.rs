//! `/api/capabilities` (src/api/routes/capabilities.ts) over the capability
//! service (src/capabilities/service.ts): the `capabilities` table, the
//! probes (every registered tool's availability plus the static `mcp` and
//! `ollama` probes) and the installers.
//!
//! Chromium is provisioned by the system or an existing browser cache.
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{MethodRouter, get, post};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::tool_registry::{
    all, availability, chromium_executable, chromium_install_hint, get as tool, websearch_provider,
};
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Native, Principal, Reply};
use crate::{AppState, NativeRoute};

/// `INSTALLERS` keys, in Node's order.
const INSTALLERS: [&str; 5] = ["browser", "browser-ext", "docker", "mcp", "ollama"];
const STATIC: [&str; 2] = ["mcp", "ollama"];
// This capability describes the local service. Model routing and onboarding
// can point at a separate configured endpoint.
const LOCAL_OLLAMA: &str = "http://localhost:11434";

fn kind(id: &str) -> &'static str {
    if id != "browser" && INSTALLERS.contains(&id) {
        "node-exec"
    } else {
        "manual"
    }
}

#[derive(Clone, Default)]
struct Probe {
    available: bool,
    degraded: bool,
    reason: Option<String>,
    path: Option<String>,
}

/// `httpReachable(url, 2000)`: `Err(detail)` when down.
pub(crate) async fn http_reachable(url: &str, timeout: Duration) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    match client.get(url).send().await {
        Ok(r) if r.status().as_u16() >= 500 => Err(format!("HTTP {}", r.status().as_u16())),
        Ok(r) => Ok(format!("HTTP {}", r.status().as_u16())),
        Err(e) if e.is_timeout() => Err("This operation was aborted".into()),
        Err(_) => Err("fetch failed".into()),
    }
}

/// The `mcp` capability's executable: the native `octipus-mcp` next to this
/// binary, else on `PATH`. Its real path is recorded, which differs from
/// Node's `mcp-server/dist/index.js` (accepted deviation, known issue #79).
fn native_mcp() -> Option<PathBuf> {
    mcp_executable(
        std::env::current_exe().ok().as_deref(),
        &std::env::var("PATH").unwrap_or_default(),
    )
}

fn mcp_executable(exe: Option<&std::path::Path>, path: &str) -> Option<PathBuf> {
    let sibling = exe.and_then(|exe| {
        let exe = exe
            .parent()?
            .join(format!("octipus-mcp{}", std::env::consts::EXE_SUFFIX));
        super::health_checker::resolve_executable(exe.to_str()?, path)
    });
    sibling.or_else(|| super::health_checker::resolve_executable("octipus-mcp", path))
}

/// The `mcp` capability row for the executable [`native_mcp`] found.
fn mcp_probe(found: Option<PathBuf>) -> Probe {
    match found {
        Some(path) => Probe {
            available: true,
            path: Some(path.to_string_lossy().into_owned()),
            ..Probe::default()
        },
        None => Probe {
            reason: Some(
                "The native octipus-mcp executable is missing from this installation.".into(),
            ),
            ..Probe::default()
        },
    }
}

/// `STATIC_PROBES[id]`.
async fn static_probe(id: &str) -> Probe {
    if id == "mcp" {
        return mcp_probe(native_mcp());
    }
    let endpoint = format!("{LOCAL_OLLAMA}/api/tags");
    match http_reachable(&endpoint, Duration::from_secs(2)).await {
        Ok(_) => Probe {
            available: true,
            path: Some(LOCAL_OLLAMA.to_owned()),
            ..Probe::default()
        },
        Err(detail) => Probe {
            reason: Some(detail),
            ..Probe::default()
        },
    }
}

async fn probe_browser() -> Probe {
    if crate::policy::current().browser_off {
        return Probe {
            reason: Some("Disabled by local policy".into()),
            ..Probe::default()
        };
    }
    let path = match chromium_executable() {
        Ok(path) => path,
        Err(reason) => {
            return Probe {
                reason: Some(reason),
                ..Probe::default()
            };
        }
    };
    let health = octipus_tools::browser::probe_chromium(&path).await;
    Probe {
        available: health.is_ok(),
        reason: health
            .err()
            .map(|err| format!("Sandboxed Chromium failed to launch: {err}")),
        path: Some(path.to_string_lossy().into_owned()),
        ..Probe::default()
    }
}

async fn probe_websearch(native: &Native) -> Probe {
    let provider = websearch_provider();
    let Some(settings) = native.settings().current().await else {
        return Probe {
            available: true,
            reason: Some(format!(
                "{provider}. Live check skipped because egress settings are unavailable."
            )),
            ..Probe::default()
        };
    };
    if settings
        .service
        .get("security.egressPolicy")
        .is_some_and(super::settings_host::egress_policy_active)
    {
        return Probe {
            available: true,
            reason: Some(format!(
                "{provider}. Live check skipped because an egress policy is active."
            )),
            ..Probe::default()
        };
    }
    match octipus_tools::websearch::probe().await {
        Ok(()) => Probe {
            available: true,
            reason: Some(provider.into()),
            ..Probe::default()
        },
        Err(err) => Probe {
            available: false,
            reason: Some(format!("{provider} web search failed: {err}")),
            ..Probe::default()
        },
    }
}

/// A registered tool's `checkAvailability`, or a static probe.
async fn probe(native: &Native, id: &str) -> Probe {
    if STATIC.contains(&id) {
        return static_probe(id).await;
    }
    match tool(id) {
        Some(t) => {
            let a = availability(native, t).await;
            Probe {
                available: a.available,
                degraded: a.degraded,
                reason: a.reason,
                path: None,
            }
        }
        None => Probe {
            reason: Some(format!("Tool not found: {id}")),
            ..Probe::default()
        },
    }
}

async fn upsert(db: &PgPool, id: &str, p: &Probe) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO capabilities (tool_id, available, degraded, reason, version, path, installer_kind, checked_at)
         VALUES ($1, $2, $3, $4, NULL, $5, $6, date_trunc('milliseconds', clock_timestamp()))
         ON CONFLICT (tool_id) DO UPDATE SET available = excluded.available, degraded = excluded.degraded,
           reason = excluded.reason, version = excluded.version, path = excluded.path, installer_kind = excluded.installer_kind,
           checked_at = excluded.checked_at, updated_at = date_trunc('milliseconds', clock_timestamp())",
    )
    .bind(id)
    .bind(p.available)
    .bind(p.degraded)
    .bind(&p.reason)
    .bind(&p.path)
    .bind(kind(id))
    .execute(db)
    .await?;
    Ok(())
}

async fn probe_voice(state: &Arc<AppState>) -> Probe {
    // Reuse the voice route's carrier resolution and health check, including
    // its vault-backed provider selection.
    match super::voice::telephony_status(state).await {
        Ok(health) if health["configured"] == false => Probe {
            reason: Some("No telephony provider configured (voice.telephonyProvider)".into()),
            ..Probe::default()
        },
        Ok(health) => {
            let available = health["healthy"] == true;
            Probe {
                available,
                degraded: !available,
                reason: health["error"].as_str().map(str::to_owned),
                ..Probe::default()
            }
        }
        Err(err) => Probe {
            reason: Some(format!("Telephony is not available: {err}")),
            ..Probe::default()
        },
    }
}

async fn probe_visual(state: &AppState, native: &Native, browser: &Probe) -> Probe {
    if let Some(reason) = super::topics::see_none(&native.db).await {
        return Probe {
            reason: Some(reason),
            ..Probe::default()
        };
    }
    if browser.available {
        return browser.clone();
    }
    if !crate::policy::current().browser_off
        && chromium_executable().is_err()
        && state.tool_bridge().status().connected
        && native.settings().current().await.is_some_and(|settings| {
            settings
                .service
                .get("security.egressPolicy")
                .and_then(|policy| policy.get("requireEnforcement"))
                .and_then(Value::as_bool)
                != Some(true)
        })
    {
        return Probe {
            available: true,
            ..Probe::default()
        };
    }
    Probe {
        reason: browser
            .reason
            .as_ref()
            .map(|reason| format!("No capture backend available. {reason}")),
        ..Probe::default()
    }
}

/// `probeAll()`: `(rows, available)`. Also run once at boot
/// ([`crate::boot_workers`]).
pub(crate) async fn probe_all(state: &Arc<AppState>) -> Result<(usize, usize), Failure> {
    probe_all_inner(state, false).await
}

async fn probe_all_inner(state: &Arc<AppState>, explicit: bool) -> Result<(usize, usize), Failure> {
    let native = native(state)?;
    let mut ids: Vec<&str> = all()
        .iter()
        .map(super::tool_registry::Registered::id)
        .collect();
    ids.extend(STATIC);
    let browser = probe_browser().await;
    let mut up = 0;
    for id in &ids {
        let p = match *id {
            "browser" => browser.clone(),
            "visual" => probe_visual(state, native, &browser).await,
            "websearch" if explicit => probe_websearch(native).await,
            "voice" => probe_voice(state).await,
            _ => probe(native, id).await,
        };
        up += usize::from(p.available);
        upsert(&native.db, id, &p).await?;
    }
    tracing::info!(count = ids.len(), available = up, "capabilities probed");
    Ok((ids.len(), up))
}

fn result(ok: bool, detail: impl Into<String>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("ok".into(), json!(ok));
    m.insert("detail".into(), json!(detail.into()));
    m
}

async fn run_installer(id: &str) -> Map<String, Value> {
    let os = std::env::consts::OS;
    match id {
        "docker" => {
            let hint = match os {
                "macos" => {
                    "macOS: install Docker Desktop from https://www.docker.com/products/docker-desktop"
                }
                "windows" => {
                    "Windows: install Docker Desktop from https://www.docker.com/products/docker-desktop"
                }
                _ => {
                    "Linux: follow https://docs.docker.com/engine/install/ — then add your user to the `docker` group and re-login."
                }
            };
            result(false, format!("Docker requires manual install. {hint}"))
        }
        "browser-ext" => {
            let src = std::env::current_dir()
                .unwrap_or_default()
                .join("browser-extension");
            if !src.exists() {
                return result(false, format!("Source not found: {}", src.display()));
            }
            let dest = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".octipus/browser-extension");
            match copy_dir(&src, &dest) {
                Ok(()) => result(
                    true,
                    format!(
                        "Extension copied to {}. Load it from chrome://extensions (Developer Mode → Load unpacked).",
                        dest.display()
                    ),
                ),
                Err(e) => result(false, e.to_string()),
            }
        }
        "ollama" => install_ollama(os).await,
        "browser" => result(false, chromium_install_hint()),
        "mcp" => match native_mcp() {
            Some(path) => result(
                true,
                format!("Native MCP server installed at {}.", path.display()),
            ),
            None => result(
                false,
                "Install the native octipus-mcp executable from this Octipus release.",
            ),
        },
        _ => result(
            false,
            format!("No installer registered for \"{id}\". See docs."),
        ),
    }
}

fn copy_dir(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

async fn install_ollama(os: &str) -> Map<String, Value> {
    let auto = std::env::var("OCTIPUS_OLLAMA_AUTO_INSTALL").as_deref() == Ok("1");
    if !auto || os != "linux" {
        let hint = match os {
            "macos" => "macOS: brew install ollama  (or download from https://ollama.com/download)",
            "windows" => "Windows: install from https://ollama.com/download",
            _ => {
                "Linux: curl -fsSL https://ollama.com/install.sh | sh  (or set OCTIPUS_OLLAMA_AUTO_INSTALL=1 to let this command run it)"
            }
        };
        return result(
            false,
            format!("Ollama install is manual by default. {hint}"),
        );
    }
    let out = tokio::process::Command::new("sh")
        .args(["-c", "curl -fsSL https://ollama.com/install.sh | sh"])
        .kill_on_drop(true)
        .output()
        .await;
    match out {
        Err(e) => result(false, e.to_string()),
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
            if o.status.success() {
                let mut m = result(
                    true,
                    "Ollama installed. Start it with `ollama serve` (or your distro service manager).",
                );
                m.insert("output".into(), json!(stdout));
                m
            } else {
                let tail = &stderr[stderr.len().saturating_sub(500)..];
                let code = o
                    .status
                    .code()
                    .map_or_else(|| "null".to_owned(), |c| c.to_string());
                let mut m = result(false, format!("ollama install exited {code}: {tail}"));
                m.insert("output".into(), json!(stdout + &stderr));
                m
            }
        }
    }
}

/// `install(capId)`: run, re-probe, write the row (an UPDATE: no row, no write).
async fn install_one(native: &Native, id: &str) -> Result<Map<String, Value>, Failure> {
    if !INSTALLERS.contains(&id) {
        return Ok(result(
            false,
            format!("No installer registered for \"{id}\". See docs."),
        ));
    }
    tracing::info!(id, "capability install: starting");
    let (r, p) = if id == "browser" {
        let p = probe_browser().await;
        let r = match (&p.path, &p.reason) {
            (Some(path), None) => {
                result(true, format!("Sandboxed Chromium is available at {path}."))
            }
            (_, Some(reason)) => result(false, reason),
            _ => run_installer(id).await,
        };
        (r, p)
    } else {
        (run_installer(id).await, probe(native, id).await)
    };
    sqlx::query(
        "UPDATE capabilities SET available = $2, degraded = $3, reason = $4, version = NULL, path = $5,
           installer_kind = $6, checked_at = date_trunc('milliseconds', clock_timestamp()),
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE tool_id = $1",
    )
    .bind(id)
    .bind(p.available)
    .bind(p.degraded)
    .bind(&p.reason)
    .bind(&p.path)
    .bind(kind(id))
    .execute(&native.db)
    .await?;
    Ok(r)
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(s, b)| Reply::status(s, b))
}

/// The `capabilities` tag.
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let r = |method, path| NativeRoute {
        method,
        path,
        group: Some("capabilities"),
    };
    vec![
        (r("GET", "/api/capabilities"), get(list)),
        (r("POST", "/api/capabilities/probe"), post(probe_route)),
        (
            r("POST", "/api/capabilities/install-all-missing"),
            post(install_all_missing),
        ),
        (r("POST", "/api/capabilities/{id}/install"), post(install)),
    ]
}

const ROW_JSON: &str = r#"json_build_object('toolId', tool_id, 'available', available,
    'degraded', degraded, 'reason', reason, 'version', version, 'path', path,
    'installerKind', installer_kind,
    'checkedAt', to_char(checked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))"#;

/// `GET /api/capabilities`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_JSON}::text FROM capabilities ORDER BY tool_id"
    )))
    .fetch_all(state.db()?)
    .await?;
    let rows = rows
        .iter()
        .map(|r| serde_json::from_str(r))
        .collect::<Result<Vec<Value>, _>>()
        .map_err(|e| Failure::internal(e.to_string()))?;
    Ok(Reply::ok(Value::Array(rows)))
}

/// `POST /api/capabilities/probe`.
pub(crate) async fn probe_route(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let (count, available) = probe_all_inner(&state, true).await?;
    Ok(Reply::ok(json!({ "count": count, "available": available })))
}

/// `POST /api/capabilities/install-all-missing`.
pub(crate) async fn install_all_missing(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let native = native(&state)?;
    let run = async {
        let missing: Vec<String> = sqlx::query_scalar(
            "SELECT tool_id FROM capabilities WHERE NOT available ORDER BY tool_id",
        )
        .fetch_all(&native.db)
        .await?;
        let mut out = Map::new();
        for id in missing
            .iter()
            .filter(|id| INSTALLERS.contains(&id.as_str()))
        {
            out.insert(id.clone(), Value::Object(install_one(native, id).await?));
        }
        Ok::<_, Failure>(out)
    };
    Ok(match run.await {
        Ok(out) => Reply::ok(Value::Object(out)),
        Err(err) => {
            tracing::error!(%err, "capabilities install-all-missing failed");
            Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            )
        }
    })
}

/// `POST /api/capabilities/{id}/install`.
pub(crate) async fn install(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(match install_one(native(&state)?, &id).await {
        Ok(r) if r["ok"] == json!(true) => Reply::ok(Value::Object(r)),
        Ok(r) => Reply::status(StatusCode::CONFLICT, Value::Object(r)),
        Err(err) => {
            tracing::error!(%err, id, "capability install failed");
            Reply::status(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "ok": false, "detail": err.to_string() }),
            )
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn installers_without_npm_answer_manually() {
        assert_eq!(kind("ollama"), "node-exec");
        assert_eq!(kind("github"), "manual");
        assert_eq!(kind("browser"), "manual");
        let docker = run_installer("docker").await;
        assert_eq!(docker["ok"], json!(false));
        assert!(
            docker["detail"]
                .as_str()
                .unwrap()
                .starts_with("Docker requires manual install.")
        );
        assert_eq!(run_installer("browser").await["ok"], json!(false));
    }

    #[test]
    fn mcp_capability_records_the_native_executable_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let install = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let place = |dir: &std::path::Path| {
            let p = dir.join("octipus-mcp");
            std::fs::write(&p, b"").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let exe = install.path().join("octipus");
        let path = on_path.path().to_str().unwrap();
        assert_eq!(mcp_executable(Some(&exe), path), None);
        let fallback = place(on_path.path());
        assert_eq!(mcp_executable(Some(&exe), path), Some(fallback));
        // The sibling of the running binary wins over `PATH`.
        let sibling = place(install.path());
        assert_eq!(mcp_executable(Some(&exe), path), Some(sibling.clone()));
        // The row records that path, not Node's `mcp-server/dist/index.js`.
        let row = mcp_probe(mcp_executable(Some(&exe), path));
        assert!(row.available && !row.degraded && row.reason.is_none());
        assert_eq!(row.path.as_deref(), sibling.to_str());
        let missing = mcp_probe(None);
        assert!(!missing.available && missing.path.is_none());
        assert_eq!(
            missing.reason.as_deref(),
            Some("The native octipus-mcp executable is missing from this installation.")
        );
    }

    #[test]
    fn mcp_capability_skips_non_executable_files_and_directories() {
        use std::os::unix::fs::PermissionsExt as _;

        let install = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        let path = path.to_str().unwrap();
        let exe = install.path().join("octipus");
        let sibling = install.path().join("octipus-mcp");
        std::fs::write(&sibling, b"").unwrap();
        std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::create_dir(first.path().join("octipus-mcp")).unwrap();
        assert_eq!(mcp_executable(Some(&exe), path), None);

        let executable = second.path().join("octipus-mcp");
        std::fs::write(&executable, b"").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mcp_executable(Some(&exe), path), Some(executable.clone()));
        assert_eq!(mcp_executable(None, path), Some(executable));
    }
}
