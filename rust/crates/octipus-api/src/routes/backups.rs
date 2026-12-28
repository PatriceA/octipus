//! `/api/backups` (src/api/routes/backups.ts): install-wide backups, admins
//! only, over the backup service the `octipus backup` command already runs
//! in Rust (`octipus_cli::backup`, same files: `<backup.path>/<id>/manifest.json`,
//! `last-run.json`). Listing reads the manifests as stored, as Node does.

use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Local, SecondsFormat, TimeZone, Utc};
use octipus_cli::backup::{self as service, Settings};
use octipus_core::config::{Env, Secret};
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
/// The application database boot resolved: `DATABASE_URL`, or in embedded
/// mode the bundled cluster's application URL (`getConfig().database.url`
/// after `storageMode()`, src/core/backup/service.ts:142).
static APP_DSN: OnceLock<Secret> = OnceLock::new();
/// `SCHEDULED`: when the last scheduled run started.
const SCHEDULED: &str = "last-scheduled.json";

/// Hand the backup service the database boot connected the pool to; call
/// once at start, before the first backup. Later calls are ignored.
pub fn set_application_dsn(dsn: Secret) {
    let _ = APP_DSN.set(dsn);
}

/// The DSN `pg_dump` reads: the one boot resolved. Without it (a test, or a
/// boot that has not handed it over) only an external install's
/// `DATABASE_URL` is that database; an embedded install refuses rather than
/// dump whatever `DATABASE_URL` happens to name.
fn database_url(env: &Env, resolved: Option<&Secret>) -> Result<String, Failure> {
    if let Some(dsn) = resolved {
        return Ok(dsn.expose().to_owned());
    }
    let embedded = env.get("STORAGE_MODE").is_some_and(|m| m == "embedded");
    match env.get("DATABASE_URL").filter(|u| !u.is_empty()) {
        Some(url) if !embedded => Ok(url.clone()),
        _ => Err(Failure::internal(
            "the backup service was not given the application database",
        )),
    }
}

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

/// Whether there are backups or will be: they keep what is deleted elsewhere.
pub(crate) async fn kept(state: &AppState) -> Result<bool, Failure> {
    let (shown, settings) = config(state, native(state)?).await?;
    Ok(crate::cron::truthy(Some(&shown["enabled"])) || !list(&settings.root).is_empty())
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
    if !start(native, settings, "manual").await? {
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "A backup is already running" }),
        ));
    }
    Ok(Reply::status(
        StatusCode::ACCEPTED,
        json!({ "started": true }),
    ))
}

/// `runBackup(reason)`, not awaited: `false` when one already runs here.
async fn start(native: &Native, settings: Settings, reason: &'static str) -> Result<bool, Failure> {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Ok(false);
    }
    let prepared = async {
        let url = database_url(native.settings().env(), APP_DSN.get())?;
        Ok::<_, Failure>((url, native.vault_keys().await?))
    }
    .await;
    let (url, keys) = match prepared {
        Ok(p) => p,
        Err(e) => {
            RUNNING.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    let db = native.db.clone();
    tokio::spawn(async move {
        // `runBackup` never throws: the outcome goes to `last-run.json`.
        service::run_backup_as(&db, &url, &keys, &settings, Utc::now(), reason).await;
        RUNNING.store(false, Ordering::SeqCst);
    });
    Ok(true)
}

/// `scheduledSlot`: today's `hour`:00 in `now`'s zone, or yesterday's when
/// today's is still ahead. `None` for an hour no day has.
fn scheduled_slot<Tz: TimeZone>(now: &DateTime<Tz>, hour: u32) -> Option<DateTime<Tz>> {
    let at = |d: chrono::NaiveDate| {
        // ponytail: a slot inside a DST gap is skipped that day (JS moves it
        // an hour on); the next day's slot runs as usual.
        now.timezone()
            .from_local_datetime(&d.and_hms_opt(hour, 0, 0)?)
            .earliest()
    };
    let today = at(now.date_naive())?;
    if today > *now {
        at(now.date_naive().pred_opt()?)
    } else {
        Some(today)
    }
}

/// `maybeRunScheduledBackup` (src/core/backup/service.ts:416), the cron
/// tick's daily backup in its configured hour (server local time). `true`
/// when it started one. The slot is marked in `last-scheduled.json` before
/// the run, so a failing backup is not retried every minute.
///
/// # Errors
/// The settings read, the marker write, or the run's own refusal.
pub(crate) async fn maybe_run_scheduled(
    state: &AppState,
    now: DateTime<Utc>,
) -> Result<bool, Failure> {
    let native = native(state)?;
    let (shown, settings) = config(state, native).await?;
    if !crate::cron::truthy(Some(&shown["enabled"])) || RUNNING.load(Ordering::SeqCst) {
        return Ok(false);
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let Some(slot) = shown["hour"]
        .as_f64()
        .filter(|h| h.fract() == 0.0 && (0.0..24.0).contains(h))
        .and_then(|h| scheduled_slot(&now.with_timezone(&Local), h as u32))
    else {
        return Ok(false);
    };
    let marker = settings.root.join(SCHEDULED);
    let last = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| {
            v["at"]
                .as_str()
                .and_then(|a| DateTime::parse_from_rfc3339(a).ok())
        });
    if last.is_some_and(|at| at >= slot) {
        return Ok(false);
    }
    let at = json!({ "at": now.to_rfc3339_opts(SecondsFormat::Millis, true) }).to_string();
    service::mkdir_private(&settings.root)
        .and_then(|()| service::write_private(&marker, at.as_bytes()))
        .map_err(|e| Failure::internal(e.to_string()))?;
    start(native, settings, "scheduled").await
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

    #[test]
    fn backup_dumps_the_database_boot_resolved() {
        let env = |pairs: &[(&str, &str)]| -> Env {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let app = Secret::new("postgres://app@127.0.0.1:5433/octipus");
        let other = env(&[
            ("STORAGE_MODE", "embedded"),
            ("DATABASE_URL", "postgres://other/db"),
        ]);
        // Embedded: the resolved application DSN, never `DATABASE_URL`.
        assert_eq!(database_url(&other, Some(&app)).unwrap(), app.expose());
        assert!(database_url(&other, None).is_err());
        assert!(database_url(&env(&[("STORAGE_MODE", "embedded")]), None).is_err());
        // External without a hand-over: `DATABASE_URL` is that database.
        let external = env(&[("DATABASE_URL", "postgres://ext/db")]);
        assert_eq!(database_url(&external, None).unwrap(), "postgres://ext/db");
        assert!(database_url(&env(&[]), None).is_err());
    }

    #[test]
    fn scheduled_slot_follows_node() {
        let tz = chrono::FixedOffset::east_opt(3600).unwrap();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&tz);
        // Today's slot once it has passed, yesterday's while it is ahead.
        assert_eq!(
            scheduled_slot(&at("2026-12-17T03:30:00+01:00"), 3),
            Some(at("2026-12-17T03:00:00+01:00"))
        );
        assert_eq!(
            scheduled_slot(&at("2026-12-17T03:00:00+01:00"), 3),
            Some(at("2026-12-17T03:00:00+01:00"))
        );
        assert_eq!(
            scheduled_slot(&at("2026-12-17T02:59:59+01:00"), 3),
            Some(at("2026-12-16T03:00:00+01:00"))
        );
        assert_eq!(scheduled_slot(&at("2026-12-17T02:00:00+01:00"), 24), None);
    }
}
