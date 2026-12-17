//! `/api/backups` (src/api/routes/backups.ts): install-wide backups, admins
//! only, over the backup service the `octipus backup` command already runs
//! in Rust (`octipus_cli::backup`, same files: `<backup.path>/<id>/manifest.json`,
//! `last-run.json`). Listing reads the manifests as stored, as Node does.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use octipus_cli::backup::{self as service, Settings};
use octipus_core::config::Env;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::settings::ctx;
use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Native, Principal, Reply};

/// `running`: a backup of this process is under way.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// `verifyLock`: one check at a time (each loads a whole dump back).
static VERIFY: Mutex<()> = Mutex::const_new(());

fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(status, body)| Reply::status(status, body))
}

/// `^\d{8}T\d{6}Z$`.
fn is_id(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit)
}

/// `getConfig().backup` and the service settings over it: the env the
/// command reads with the stored `backup.*` settings laid over.
async fn config(state: &AppState, native: &Native) -> Result<(Value, Settings), Failure> {
    let c = ctx(state).await?;
    let mut v = Vec::with_capacity(5);
    for k in ["enabled", "path", "hour", "keep", "includeFiles"] {
        v.push(c.get(&format!("backup.{k}")).await?);
    }
    let [enabled, path, hour, keep, files]: [Value; 5] = v
        .try_into()
        .map_err(|_| Failure::internal("backup settings"))?;
    let mut env: Env = native.settings().env().clone();
    if let Some(p) = path.as_str() {
        env.insert("BACKUP_PATH".into(), p.to_owned());
    }
    if let Some(k) = keep.as_f64() {
        env.insert(
            "BACKUP_KEEP".into(),
            octipus_models::js::number_to_string(k),
        );
    }
    if let Some(f) = files.as_bool() {
        env.insert("BACKUP_INCLUDE_FILES".into(), f.to_string());
    }
    let embedded = env.get("STORAGE_MODE").is_some_and(|m| m == "embedded");
    let settings = Settings::from_env(&env, embedded);
    let shown = json!({
        "enabled": enabled,
        "path": settings.root.to_string_lossy(),
        "hour": hour,
        "keep": keep,
        "includeFiles": files,
    });
    Ok((shown, settings))
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// `listBackups`: complete backups whose manifest names their directory, newest first.
fn list(root: &FsPath) -> Vec<Value> {
    let mut out: Vec<Value> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(is_id))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let text = std::fs::read_to_string(e.path().join(service::MANIFEST)).ok()?;
            let m: Value = serde_json::from_str(&text).ok()?;
            (m["id"].as_str() == e.file_name().to_str()).then_some(m)
        })
        .collect();
    out.sort_by(|a, b| b["id"].as_str().cmp(&a["id"].as_str()));
    out
}

/// `lastRun`.
fn last_run(root: &FsPath) -> Value {
    std::fs::read_to_string(root.join("last-run.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// `GET /api/backups`.
pub(crate) async fn overview(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let (shown, settings) = config(&state, native(&state)?).await?;
    Ok(Reply::ok(json!({
        "config": shown,
        "running": RUNNING.load(Ordering::SeqCst),
        "lastRun": last_run(&settings.root),
        "backups": list(&settings.root),
    })))
}

/// `POST /api/backups/run`: starts one; its outcome shows in `lastRun`.
pub(crate) async fn run(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let native = native(&state)?;
    let (_, settings) = config(&state, native).await?;
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "A backup is already running" }),
        ));
    }
    let keys = match native.vault_keys().await {
        Ok(k) => k,
        Err(e) => {
            RUNNING.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    let db = native.db.clone();
    let url = native
        .settings()
        .env()
        .get("DATABASE_URL")
        .cloned()
        .unwrap_or_default();
    tokio::spawn(async move {
        // `runBackup` never throws: the outcome goes to `last-run.json`.
        service::run_backup(&db, &url, &keys, &settings, chrono::Utc::now()).await;
        RUNNING.store(false, Ordering::SeqCst);
    });
    Ok(Reply::status(
        StatusCode::ACCEPTED,
        json!({ "started": true }),
    ))
}

/// `POST /api/backups/{id}/verify`: the check again (`rechecked`).
pub(crate) async fn verify(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    if !is_id(&id) {
        return Err(Failure::Validation("params".into()));
    }
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let (_, settings) = config(&state, native(&state)?).await?;
    if !list(&settings.root).iter().any(|b| b["id"] == id.as_str()) {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Backup not found" }),
        ));
    }
    let dir: PathBuf = settings.root.join(&id);
    let _one = VERIFY.lock().await;
    let check = service::verify(&dir, false)
        .await
        .map_err(|e| Failure::internal(e.to_string()))?;
    Ok(Reply::ok(
        json!({ "ok": check.ok, "problems": check.problems }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_listing_follow_node() {
        assert!(is_id("20261023T020000Z"));
        assert!(!is_id("20261023T020000Z.partial"));
        assert!(!is_id("2026102xT020000Z"));
        let root = tempfile::tempdir().unwrap();
        let mk = |dir: &str, id: &str| {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
            std::fs::write(
                root.path().join(dir).join(service::MANIFEST),
                json!({ "id": id, "extra": 1 }).to_string(),
            )
            .unwrap();
        };
        mk("20261023T020000Z", "20261023T020000Z");
        mk("20261024T020000Z", "20261024T020000Z");
        mk("20261025T020000Z", "20261001T020000Z");
        mk("20261026T020000Z.partial", "20261026T020000Z.partial");
        let ids: Vec<_> = list(root.path())
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ids, ["20261024T020000Z", "20261023T020000Z"]);
        assert_eq!(list(root.path())[0]["extra"], 1);
        assert_eq!(last_run(root.path()), Value::Null);
    }
}
