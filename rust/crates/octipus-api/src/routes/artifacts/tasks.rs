//! The artifacts module's `tasks:queue` handlers (Node:
//! src/core/artifacts/cleanup.ts, scheduler.ts and the schedule half of
//! agent-refresh.ts): `artifact:cleanup` (hourly maintenance, one chain per
//! boot), `artifact:refresh` (a data source's recurring refresh behind the
//! wake-gate) and `artifact:agent-refresh` (one scheduled agent refresh of
//! a chain). [`crate::task_queue::native_handlers`] registers them.

use std::sync::Arc;

use octipus_db::kv;
use octipus_tools::egress_policy::{EgressPolicy, PolicyJudge};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::agent_refresh::{self, Start};
use super::{AGENT_REFRESH_TASK, Sp, bundles_root, revoke_viewers};
use crate::AppState;
use crate::task_queue::{ScheduleOptions, schedule};

pub const CLEANUP_TASK: &str = "artifact:cleanup";
pub const REFRESH_TASK: &str = "artifact:refresh";
pub const AGENT_TASK: &str = AGENT_REFRESH_TASK;

const HOUR_MS: i64 = 3_600_000;
const SNAPSHOT_RETENTION: i64 = 50;
/// `EXPIRE_BATCH`: most artifacts one pass expires.
const EXPIRE_BATCH: i64 = 500;
/// `KEEP_VERSION_BUNDLES`.
const KEEP_VERSION_BUNDLES: i64 = 5;
const DEFAULT_TRASH_DAYS: i64 = 30;
/// `CLEANUP_CHAIN_KEY`: the chain the current boot armed.
pub const CLEANUP_CHAIN_KEY: &str = "artifact:cleanup:chain";
const MAX_SCHEDULE_FAILURES: i32 = 5;
const MAX_SCHEDULE_BACKOFF_MS: i64 = 24 * HOUR_MS;
const CAPACITY_RETRY_MS: i64 = 5 * 60_000;
const DEFAULT_IDLE_DAYS: i64 = 30;
const BOOT_JITTER_MS: i64 = 5 * 60_000;

type Res<T> = Result<T, String>;

fn e(err: impl std::fmt::Display) -> String {
    err.to_string()
}

fn db(state: &AppState) -> Res<PgPool> {
    state.db().cloned().map_err(e)
}

/// `isJobOn('artifacts-cleanup' | 'artifacts-refresh')`: the owner module
/// `artifacts` is on (no settings snapshot: on, as Node's default).
async fn module_on(state: &AppState) -> bool {
    match &state.native {
        Some(n) => n
            .settings()
            .current()
            .await
            .is_none_or(|s| s.modules_enabled.iter().any(|m| m == "artifacts")),
        None => true,
    }
}

/// `resolveArtifactRetention`: whole days in `min..=36500`, else the fallback.
fn retention_setting(raw: Option<&Value>, min: i64, fallback: i64, key: &str) -> i64 {
    let parsed = match raw {
        None | Some(Value::Null) => return fallback,
        Some(Value::String(s)) if s.trim().is_empty() => return fallback,
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => None,
    };
    match parsed {
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        // small whole days, bounds just checked
        Some(v) if v.fract() == 0.0 && v >= min as f64 && v <= 36_500.0 => v as i64,
        _ => {
            tracing::error!(key, value = ?raw, "artifact.settings.invalid_retention — {key} must be a whole number of days >= {min}; using {fallback}");
            fallback
        }
    }
}

/// `(retentionDays, trashDays)`.
fn retention(sp: &Sp<'_>) -> (i64, i64) {
    (
        retention_setting(
            sp.setting("artifacts.retentionDays"),
            0,
            0,
            "artifacts.retentionDays",
        ),
        retention_setting(
            sp.setting("artifacts.trashDays"),
            1,
            DEFAULT_TRASH_DAYS,
            "artifacts.trashDays",
        ),
    )
}

/// `stopAgentRefreshSchedule` / `disableSchedule`: off with a reason, only
/// while `chain` (any chain when `None`) owns the schedule.
async fn disable_schedule(
    db: &PgPool,
    artifact: &str,
    reason: &str,
    chain: Option<&str>,
) -> Res<bool> {
    let n = sqlx::query(
        "UPDATE artifact_agent_refresh SET interval_minutes = NULL, schedule_chain = NULL, next_run_at = NULL,
           schedule_disabled_reason = $2, updated_at = now()
         WHERE artifact_id = $1::uuid AND schedule_chain IS NOT NULL AND ($3::text IS NULL OR schedule_chain = $3)",
    )
    .bind(artifact)
    .bind(reason)
    .bind(chain)
    .execute(db)
    .await
    .map_err(e)?;
    Ok(n.rows_affected() > 0)
}

/// `CleanupReport`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub expired_artifacts: u64,
    pub pruned_snapshots: u64,
    pub purged_artifacts: u64,
    pub expired_share_links: u64,
    pub pruned_bundles: u64,
}

/// `runArtifactCleanup`.
///
/// # Errors
/// A database failure (the task is then retried, as Node's thrown error).
#[allow(clippy::too_many_lines)] // Node's five passes in order
pub async fn run_cleanup(state: &Arc<AppState>) -> Res<CleanupReport> {
    let sp = Sp::new(state).await.map_err(|_| "no settings snapshot")?;
    let db = sp.db.clone();
    let (retention_days, trash_days) = retention(&sp);
    let mut report = CleanupReport::default();

    if retention_days > 0 {
        let inactive: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT a.id::text, a.workspace_id::text, a.slug, a.updated_at::text FROM artifacts a
              WHERE a.deleted_at IS NULL AND a.updated_at < now() - make_interval(days => $1::int)
                AND (a.last_viewed_at IS NULL OR a.last_viewed_at < now() - make_interval(days => $1::int))
                AND NOT EXISTS (SELECT 1 FROM artifact_data_snapshots sn
                                  JOIN artifact_data_sources so ON so.id = sn.source_id
                                 WHERE so.artifact_id = a.id AND sn.captured_at >= now() - make_interval(days => $1::int))
              ORDER BY a.updated_at ASC LIMIT $2",
        )
        .bind(i32::try_from(retention_days).unwrap_or(i32::MAX))
        .bind(EXPIRE_BATCH)
        .fetch_all(&db)
        .await
        .map_err(e)?;
        for (id, workspace_id, slug, last_activity) in inactive {
            sqlx::query("UPDATE artifacts SET deleted_at = now() WHERE id = $1::uuid")
                .bind(&id)
                .execute(&db)
                .await
                .map_err(e)?;
            revoke_viewers(state, &id, "Artifact deleted");
            disable_schedule(
                &db,
                &id,
                &format!("The artifact expired after {retention_days} days without activity"),
                None,
            )
            .await?;
            report.expired_artifacts += 1;
            tracing::info!(
                artifact_id = id,
                workspace_id,
                slug,
                last_activity,
                retention_days,
                "artifact.cleanup.expired — moved to trash"
            );
        }
    }

    let sources: Vec<String> = sqlx::query_scalar("SELECT id::text FROM artifact_data_sources")
        .fetch_all(&db)
        .await
        .map_err(e)?;
    for source in sources {
        report.pruned_snapshots += sqlx::query(
            "DELETE FROM artifact_data_snapshots WHERE id IN (
               SELECT id FROM artifact_data_snapshots WHERE source_id = $1::uuid
                ORDER BY captured_at DESC OFFSET $2)",
        )
        .bind(&source)
        .bind(SNAPSHOT_RETENTION)
        .execute(&db)
        .await
        .map_err(e)?
        .rows_affected();
    }

    let root = bundles_root(&sp);
    let purged: Vec<String> = sqlx::query_scalar(
        "DELETE FROM artifacts WHERE deleted_at < now() - make_interval(days => $1::int) RETURNING id::text",
    )
    .bind(i32::try_from(trash_days).unwrap_or(i32::MAX))
    .fetch_all(&db)
    .await
    .map_err(e)?;
    for id in &purged {
        // `deleteArtifactBundles`: `rm -rf`, force (a missing dir is fine).
        if let Err(err) = tokio::fs::remove_dir_all(root.join(id)).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err.to_string());
        }
        tracing::info!(artifact_id = id, trash_days, "artifact.cleanup.purged");
    }
    report.purged_artifacts = purged.len() as u64;
    report.expired_share_links =
        sqlx::query("DELETE FROM artifact_share_links WHERE expires_at < now()")
            .execute(&db)
            .await
            .map_err(e)?
            .rows_affected();

    // `pruneArtifactBundles`: keep the newest versions (by created_at) and the current one.
    let live: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT id::text, current_version_id::text FROM artifacts")
            .fetch_all(&db)
            .await
            .map_err(e)?;
    for (id, current) in live {
        let mut keep: Vec<String> = sqlx::query_scalar(
            "SELECT id::text FROM artifact_versions WHERE artifact_id = $1::uuid ORDER BY created_at DESC LIMIT $2",
        )
        .bind(&id)
        .bind(KEEP_VERSION_BUNDLES)
        .fetch_all(&db)
        .await
        .map_err(e)?;
        keep.extend(current);
        let Ok(mut dir) = tokio::fs::read_dir(root.join(&id)).await else {
            continue; // no bundles for this artifact
        };
        while let Some(entry) = dir.next_entry().await.map_err(e)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type().await.map_err(e)?.is_dir() || keep.contains(&name) {
                continue;
            }
            tokio::fs::remove_dir_all(entry.path()).await.map_err(e)?;
            report.pruned_bundles += 1;
        }
    }
    tracing::info!(?report, "artifact.cleanup.done");
    Ok(report)
}

async fn schedule_cleanup(db: &PgPool, chain: Option<&str>) -> Res<()> {
    let payload = chain.map_or_else(|| json!({}), |c| json!({ "chain": c }));
    schedule(
        db,
        CLEANUP_TASK,
        CLEANUP_TASK,
        payload,
        &ScheduleOptions {
            delay_ms: HOUR_MS,
            ..ScheduleOptions::default()
        },
    )
    .await
    .map(|_| ())
}

/// `handleArtifactCleanupTask`: clean up (while the module is on), then
/// re-arm the chain unless a later boot superseded it.
///
/// # Errors
/// A database failure.
pub async fn handle_cleanup(state: &Arc<AppState>, task: &Value) -> Res<()> {
    let chain = task["payload"]["chain"].as_str();
    if module_on(state).await {
        run_cleanup(state).await?;
    }
    let db = db(state)?;
    let current = kv::get(&db, CLEANUP_CHAIN_KEY).await.map_err(e)?;
    if let Some(current) = current.filter(|c| Some(c.as_str()) != chain) {
        tracing::info!(
            chain,
            current,
            "artifact.cleanup.superseded_chain — not requeueing"
        );
        return Ok(());
    }
    schedule_cleanup(&db, chain).await
}

/// `handleArtifactRefreshTask`: refresh the source when someone watched
/// it recently and the module is on, then queue the next one.
///
/// # Errors
/// A database failure.
pub async fn handle_refresh(state: &Arc<AppState>, task: &Value) -> Res<()> {
    let source_id = task["payload"]["sourceId"].as_str().unwrap_or_default();
    let db = db(state)?;
    let row: Option<(String, i32)> = sqlx::query_as(
        "SELECT artifact_id::text, refresh_seconds FROM artifact_data_sources WHERE id::text = $1",
    )
    .bind(source_id)
    .fetch_optional(&db)
    .await
    .map_err(e)?;
    let Some((artifact_id, refresh_seconds)) = row else {
        tracing::info!(source_id, "artifact.scheduler.source_gone — not requeueing");
        return Ok(());
    };
    let every_ms = i64::from(refresh_seconds) * 1000;
    let idle_ms = (2 * every_ms).max(HOUR_MS);
    let last_view = crate::routes::artifact_pages::last_view_ms(&artifact_id);
    let now = chrono::Utc::now().timestamp_millis();
    if !module_on(state).await {
        tracing::debug!(source_id, "artifact.scheduler.skip_module_off");
    } else if last_view.is_none_or(|v| now - v > idle_ms) {
        tracing::debug!(source_id, artifact_id, "artifact.scheduler.skip_idle");
    } else {
        Box::pin(refresh_source_now(state, source_id)).await?;
    }
    schedule_refresh(&db, &artifact_id, source_id, every_ms).await
}

/// `refreshSource(id)` for the artifacts tool's `ArtifactsHost::refresh_source`,
/// under the install's egress policy as the scheduled refresh runs.
///
/// # Errors
/// The refusal or failure message.
pub async fn refresh_source_now(state: &Arc<AppState>, source_id: &str) -> Res<Value> {
    let db = db(state)?;
    let sp = Sp::new(state).await.map_err(|_| "no settings snapshot")?;
    let policy = sp
        .setting("security.egressPolicy")
        .cloned()
        .map(serde_json::from_value::<EgressPolicy>)
        .transpose()
        .map_err(e)?
        .unwrap_or_default();
    let judge = PolicyJudge::active(policy, "artifacts", "fetch", Some(db.clone()));
    super::refresh_source(state, &db, judge.as_ref(), source_id)
        .await
        .map_err(|r| match r {
            super::Refusal::Space(_, m) => m,
            super::Refusal::Reply(_) => "refresh refused".into(),
            super::Refusal::Fail(f) => f.to_string(),
        })
}

/// `scheduleArtifactRefresh(sourceId)`: the first refresh of a new source,
/// one interval out (no-op for an unknown source). For the artifacts
/// tool's `ArtifactsHost::schedule_refresh`.
///
/// # Errors
/// A database failure.
pub async fn schedule_source_refresh(db: &PgPool, source_id: &str) -> Res<()> {
    let row: Option<(String, i32)> = sqlx::query_as(
        "SELECT artifact_id::text, refresh_seconds FROM artifact_data_sources WHERE id::text = $1",
    )
    .bind(source_id)
    .fetch_optional(db)
    .await
    .map_err(e)?;
    match row {
        Some((artifact, secs)) => {
            schedule_refresh(db, &artifact, source_id, i64::from(secs) * 1000).await
        }
        None => Ok(()),
    }
}

async fn schedule_refresh(
    db: &PgPool,
    artifact_id: &str,
    source_id: &str,
    delay_ms: i64,
) -> Res<()> {
    schedule(
        db,
        &format!("artifact:{artifact_id}"),
        REFRESH_TASK,
        json!({ "sourceId": source_id }),
        &ScheduleOptions {
            delay_ms,
            ..ScheduleOptions::default()
        },
    )
    .await
    .map(|_| ())
}

async fn queue_agent(db: &PgPool, artifact: &str, chain: &str, delay_ms: i64) -> Res<()> {
    schedule(
        db,
        &format!("artifact:{artifact}"),
        AGENT_TASK,
        json!({ "artifactId": artifact, "chain": chain }),
        &ScheduleOptions {
            max_attempts: Some(1),
            delay_ms: delay_ms.max(1),
            ..ScheduleOptions::default()
        },
    )
    .await
    .map(|_| ())
}

#[allow(clippy::cast_precision_loss)] // milliseconds, far below 2^53
fn ms_f64(ms: i64) -> f64 {
    ms as f64
}

/// `nextScheduleDelayMs`.
#[must_use]
pub fn next_schedule_delay_ms(interval_minutes: i32, failures: i32) -> i64 {
    let base = i64::from(interval_minutes) * 60_000;
    if failures <= 0 {
        return base;
    }
    let grown = base.saturating_mul(
        1_i64
            .checked_shl(failures.unsigned_abs())
            .unwrap_or(i64::MAX),
    );
    base.max(grown.min(MAX_SCHEDULE_BACKOFF_MS))
}

/// `Math.floor(Math.random() * ms)`.
fn jitter(ms: i64) -> i64 {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    let r = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    i64::try_from(r % ms.max(1).unsigned_abs()).unwrap_or(0)
}

/// `notificationService.notify` of the owner (the row; the live push
/// reaches them on their next read).
async fn notify(db: &PgPool, user: &str, kind: &str, title: &str, body: &str, artifact: &str) {
    if let Err(err) = sqlx::query(
        "INSERT INTO notifications (user_id, type, title, body, metadata) VALUES ($1::uuid, $2, $3, $4, $5::jsonb)",
    )
    .bind(user)
    .bind(kind)
    .bind(title)
    .bind(body)
    .bind(json!({ "artifactId": artifact }).to_string())
    .execute(db)
    .await
    {
        tracing::error!(%err, artifact_id = artifact, "artifact.agent_refresh.notify_failed");
    }
}

/// The schedule columns `rearm` and the attempt read.
#[derive(sqlx::FromRow)]
struct ScheduleRow {
    owner: String,
    chain: Option<String>,
    interval: Option<i32>,
    failures: i32,
    last_error: Option<String>,
}

async fn schedule_row(db: &PgPool, artifact: &str) -> Res<Option<ScheduleRow>> {
    sqlx::query_as(
        "SELECT owner_user_id::text AS owner, schedule_chain AS chain, interval_minutes AS interval,
                consecutive_failures AS failures, last_error
           FROM artifact_agent_refresh WHERE artifact_id = $1::uuid",
    )
    .bind(artifact)
    .fetch_optional(db)
    .await
    .map_err(e)
}

/// `rearm`: queue the chain's next attempt, or switch the schedule off
/// after too many failures in a row. Never fails: a queueing failure is
/// recorded as the reason the schedule stopped.
async fn rearm(db: &PgPool, artifact: &str, chain: &str, title: &str, delay_override: Option<i64>) {
    let run = async {
        let Some(after) = schedule_row(db, artifact).await? else {
            return Ok(());
        };
        let Some(interval) = after
            .interval
            .filter(|_| after.chain.as_deref() == Some(chain))
        else {
            return Ok(());
        };
        if after.failures >= MAX_SCHEDULE_FAILURES {
            let reason: String = format!(
                "Stopped after {} scheduled refreshes in a row did not succeed. Last error: {}",
                after.failures,
                after.last_error.as_deref().unwrap_or("unknown")
            )
            .chars()
            .take(1000)
            .collect();
            if disable_schedule(db, artifact, &reason, Some(chain)).await? {
                tracing::warn!(
                    artifact_id = artifact,
                    failures = after.failures,
                    "artifact.agent_refresh.schedule_disabled"
                );
                let body: String = reason.chars().take(280).collect();
                notify(
                    db,
                    &after.owner,
                    "artifact_refresh_disabled",
                    &format!("Scheduled refresh of \"{title}\" was turned off"),
                    &body,
                    artifact,
                )
                .await;
            }
            return Ok(());
        }
        let delay =
            delay_override.unwrap_or_else(|| next_schedule_delay_ms(interval, after.failures));
        let set = sqlx::query(
            "UPDATE artifact_agent_refresh SET next_run_at = now() + make_interval(secs => $3::float8 / 1000), updated_at = now()
              WHERE artifact_id = $1::uuid AND schedule_chain = $2",
        )
        .bind(artifact)
        .bind(chain)
        .bind(ms_f64(delay))
        .execute(db)
        .await
        .map_err(e)?;
        if set.rows_affected() > 0 {
            queue_agent(db, artifact, chain, delay).await?;
        }
        Ok::<(), String>(())
    };
    if let Err(err) = run.await {
        tracing::error!(%err, artifact_id = artifact, chain, "artifact.agent_refresh.rearm_failed");
        let reason: String = format!("The next scheduled refresh could not be queued: {err}")
            .chars()
            .take(1000)
            .collect();
        if let Err(err) = disable_schedule(db, artifact, &reason, Some(chain)).await {
            tracing::error!(%err, artifact_id = artifact, "artifact.agent_refresh.rearm_record_failed");
        }
    }
}

/// `runScheduledAttempt`: one scheduled attempt. Returns once it started
/// (or was skipped); the returned handle resolves when the next attempt
/// is queued or the schedule stopped. The handler does not wait for it.
pub async fn run_scheduled_attempt(
    state: &Arc<AppState>,
    task: &Value,
) -> Option<tokio::task::JoinHandle<()>> {
    let artifact_id = task["payload"]["artifactId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let chain = task["payload"]["chain"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let Ok(db) = db(state) else {
        tracing::error!(
            artifact_id,
            "artifact.agent_refresh.schedule_attempt_failed — no database"
        );
        return None;
    };
    let mut title = artifact_id.clone();
    let attempt = attempt(state, &db, &artifact_id, &chain, &mut title).await;
    match attempt {
        Ok(Attempt::Done) => None,
        Ok(Attempt::Rearm(delay)) => {
            rearm(&db, &artifact_id, &chain, &title, delay).await;
            None
        }
        Ok(Attempt::Running(done)) => Some(tokio::spawn(async move {
            let _ = done.await;
            rearm(&db, &artifact_id, &chain, &title, None).await;
        })),
        Err(err) => {
            let error: String = format!("The scheduled refresh could not run: {err}")
                .chars()
                .take(1000)
                .collect();
            tracing::error!(%err, artifact_id, chain, "artifact.agent_refresh.schedule_attempt_failed");
            let recorded = sqlx::query(
                "UPDATE artifact_agent_refresh SET last_outcome = 'failed', last_error = $3, last_attempt_at = now(),
                   consecutive_failures = consecutive_failures + 1, updated_at = now()
                 WHERE artifact_id = $1::uuid AND schedule_chain = $2",
            )
            .bind(&artifact_id)
            .bind(&chain)
            .bind(&error)
            .execute(&db)
            .await;
            if let Err(err) = recorded {
                tracing::error!(%err, artifact_id, "artifact.agent_refresh.record_failed");
            }
            rearm(&db, &artifact_id, &chain, &title, None).await;
            None
        }
    }
}

enum Attempt {
    Done,
    Rearm(Option<i64>),
    Running(tokio::task::JoinHandle<()>),
}

async fn attempt(
    state: &Arc<AppState>,
    db: &PgPool,
    artifact_id: &str,
    chain: &str,
    title: &mut String,
) -> Res<Attempt> {
    let row = schedule_row(db, artifact_id).await?;
    let Some(row) = row.filter(|r| r.chain.as_deref() == Some(chain) && r.interval.is_some())
    else {
        tracing::debug!(
            artifact_id,
            chain,
            "artifact.agent_refresh.schedule_superseded"
        );
        return Ok(Attempt::Done);
    };
    let Some(artifact) = octipus_artifacts::repository::get_by_id(db, artifact_id)
        .await
        .map_err(e)?
    else {
        disable_schedule(db, artifact_id, "The artifact was deleted", Some(chain)).await?;
        tracing::info!(
            artifact_id,
            "artifact.agent_refresh.schedule_stopped — artifact deleted"
        );
        return Ok(Attempt::Done);
    };
    title.clone_from(&artifact.title);
    let active: Option<bool> =
        sqlx::query_scalar("SELECT is_active FROM users WHERE id::text = $1")
            .bind(&row.owner)
            .fetch_optional(db)
            .await
            .map_err(e)?;
    if active != Some(true) {
        disable_schedule(
            db,
            artifact_id,
            "The owner's account is disabled",
            Some(chain),
        )
        .await?;
        tracing::info!(
            artifact_id,
            owner_user_id = row.owner,
            "artifact.agent_refresh.schedule_stopped — owner disabled"
        );
        return Ok(Attempt::Done);
    }
    // `idleReason`: nobody opened it within the retention (else 30) days.
    let sp = Sp::new(state).await.map_err(|_| "no settings snapshot")?;
    let (retention_days, _) = retention(&sp);
    let idle_days = if retention_days > 0 {
        retention_days
    } else {
        DEFAULT_IDLE_DAYS
    };
    let idle: bool = sqlx::query_scalar(
        "SELECT GREATEST(COALESCE(a.last_viewed_at, 'epoch'::timestamptz), COALESCE(r.schedule_set_at, a.created_at))
                < now() - make_interval(days => $2::int)
           FROM artifacts a JOIN artifact_agent_refresh r ON r.artifact_id = a.id WHERE a.id = $1::uuid",
    )
    .bind(artifact_id)
    .bind(i32::try_from(idle_days).unwrap_or(i32::MAX))
    .fetch_optional(db)
    .await
    .map_err(e)?
    .unwrap_or(false);
    if idle {
        let reason = format!(
            "Paused: nobody has opened this artifact in {idle_days} days. Open it and set the schedule again to resume."
        );
        if disable_schedule(db, artifact_id, &reason, Some(chain)).await? {
            tracing::info!(
                artifact_id,
                "artifact.agent_refresh.schedule_paused_unviewed"
            );
            notify(
                db,
                &row.owner,
                "artifact_refresh_paused",
                &format!("Scheduled refresh of \"{}\" was paused", artifact.title),
                &reason,
                artifact_id,
            )
            .await;
        }
        return Ok(Attempt::Done);
    }
    // Module off: no attempt, nothing recorded; the chain goes on.
    if !module_on(state).await {
        tracing::debug!(artifact_id, "artifact.agent_refresh.skip_module_off");
        return Ok(Attempt::Rearm(None));
    }
    Ok(
        match agent_refresh::start(state, &artifact, true)
            .await
            .map_err(e)?
        {
            Start::Started(done) => Attempt::Running(done),
            Start::Capacity => Attempt::Rearm(Some(CAPACITY_RETRY_MS + jitter(CAPACITY_RETRY_MS))),
            Start::Busy | Start::Refused(_) | Start::Unavailable(_) => Attempt::Rearm(None),
        },
    )
}

/// `bootstrapArtifactCleanup` + `bootstrapAgentRefreshSchedules`: once at
/// boot, by the process that consumes `tasks:queue`. A new cleanup chain
/// (older chains end the next time they fire); every agent schedule moved
/// to a new chain and queued at its stored next run plus up to 5 min of
/// jitter. Returns the agent schedules armed.
///
/// # Errors
/// A database failure.
pub async fn bootstrap(db: &PgPool) -> Res<usize> {
    let chain = uuid::Uuid::new_v4().to_string();
    kv::set(db, CLEANUP_CHAIN_KEY, &chain, 0).await.map_err(e)?;
    schedule_cleanup(db, Some(&chain)).await?;
    let rows: Vec<(String, String, i32, Option<f64>)> = sqlx::query_as(
        "SELECT artifact_id::text, schedule_chain, interval_minutes,
                (extract(epoch FROM next_run_at - now()) * 1000)::float8
           FROM artifact_agent_refresh WHERE schedule_chain IS NOT NULL AND interval_minutes IS NOT NULL",
    )
    .fetch_all(db)
    .await
    .map_err(e)?;
    let mut armed = 0;
    for (artifact, from, interval, due) in rows {
        let to = uuid::Uuid::new_v4().to_string();
        let moved = sqlx::query(
            "UPDATE artifact_agent_refresh SET schedule_chain = $3, updated_at = now()
              WHERE artifact_id = $1::uuid AND schedule_chain = $2",
        )
        .bind(&artifact)
        .bind(&from)
        .bind(&to)
        .execute(db)
        .await
        .map_err(e)?;
        if moved.rows_affected() == 0 {
            continue;
        }
        #[allow(clippy::cast_possible_truncation)] // milliseconds
        let due = due.map_or(i64::from(interval) * 60_000, |d| d as i64);
        queue_agent(db, &artifact, &to, due.max(0) + jitter(BOOT_JITTER_MS)).await?;
        armed += 1;
    }
    if armed > 0 {
        tracing::info!(armed, "artifact.agent_refresh.schedules_armed");
    }
    Ok(armed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_backoff_and_retention_follow_node() {
        assert_eq!(next_schedule_delay_ms(60, 0), 3_600_000);
        assert_eq!(next_schedule_delay_ms(60, 2), 4 * 3_600_000);
        assert_eq!(next_schedule_delay_ms(60, 40), MAX_SCHEDULE_BACKOFF_MS);
        assert_eq!(next_schedule_delay_ms(10_080, 1), 10_080 * 60_000);
        let r = |v: Value| retention_setting(Some(&v), 1, 30, "k");
        assert_eq!(r(json!(7)), 7);
        assert_eq!(r(json!(" 9 ")), 9);
        assert_eq!(r(json!("")), 30);
        assert_eq!(r(json!(0)), 30);
        assert_eq!(r(json!(1.5)), 30);
        assert_eq!(r(json!(true)), 30);
        assert_eq!(retention_setting(None, 0, 0, "k"), 0);
    }
}
