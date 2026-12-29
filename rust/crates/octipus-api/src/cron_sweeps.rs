//! The retention sweeps of Node's `processCronTick` (src/core/cron-runner.ts)
//! that the cron owner runs from [`super::state_tick`]: the weekly knowledge
//! cleanup (`maybeCleanupKnowledge`) and agent history cleanup
//! (`maybeCleanupAgents`), the daily trajectory gzip
//! (`maybeCompressTrajectories`) with the sweep of the full traces
//! ([`crate::trace_store::sweep`]), and the daily log and media cache prune
//! (`maybePruneLogs`). Each keeps Node's interval and its in-memory marker:
//! `lastX = 0`, so the first tick after start runs every sweep, and the next
//! run waits a full interval from that tick.
//!
//! Also Node's boot prune of finished `background_jobs` (`pruneFinished` in
//! `recoverBackgroundJobs`, src/core/jobs/recover.ts), once per process on
//! the first tick: Node runs it once at boot when its workers are on.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

const DAY_MS: i64 = 24 * 3_600_000;
/// `KNOWLEDGE_CLEANUP_INTERVAL_MS`, `AGENT_CLEANUP_INTERVAL_MS`: weekly.
const WEEK_MS: i64 = 7 * DAY_MS;

static LAST_KNOWLEDGE_CLEANUP: AtomicI64 = AtomicI64::new(0);
static LAST_AGENT_CLEANUP: AtomicI64 = AtomicI64::new(0);
static LAST_LEVEL_CLEANUP: AtomicI64 = AtomicI64::new(0);
static LAST_TRAJECTORY_COMPRESS: AtomicI64 = AtomicI64::new(0);
static LAST_LOG_PRUNE: AtomicI64 = AtomicI64::new(0);
static LOG_PRUNE_RUNNING: AtomicBool = AtomicBool::new(false);
static JOBS_PRUNED: AtomicBool = AtomicBool::new(false);

/// Node's `if (now - lastX < INTERVAL) return; lastX = now;`, claimed with a
/// compare-and-set so two overlapping ticks never both run it.
pub(crate) fn due(last: &AtomicI64, now_ms: i64, every_ms: i64) -> bool {
    let prev = last.load(Ordering::SeqCst);
    now_ms - prev >= every_ms
        && last
            .compare_exchange(prev, now_ms, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
}

/// The sweeps due at `now`, in Node's order. The knowledge, agent and
/// trajectory sweeps are awaited, as Node; the log and media cache prunes
/// are not (their handles are returned for tests), and a log prune still
/// running makes the next one a no-op. Every failure is logged.
pub async fn tick(state: &crate::AppState, now: DateTime<Utc>) -> Vec<tokio::task::JoinHandle<()>> {
    let Ok(db) = state.db() else {
        return Vec::new();
    };
    let ms = now.timestamp_millis();
    if !JOBS_PRUNED.swap(true, Ordering::SeqCst) {
        match prune_finished_jobs(db, now).await {
            Ok(0) => {}
            Ok(pruned) => tracing::info!(
                pruned,
                "Background jobs: pruned finished jobs past retention"
            ),
            Err(err) => tracing::error!(%err, "Background job prune failed"),
        }
    }
    if due(&LAST_KNOWLEDGE_CLEANUP, ms, WEEK_MS) {
        match cleanup_knowledge(db).await {
            Ok(r) if r.get("total").and_then(Value::as_i64).unwrap_or(0) > 0 => {
                tracing::info!(result = %r, "Knowledge cleanup: removed stale entries");
            }
            Ok(_) => {}
            Err(err) => tracing::error!(%err, "Knowledge cleanup failed"),
        }
    }
    if due(&LAST_AGENT_CLEANUP, ms, WEEK_MS) {
        match cleanup_agents(db, now).await {
            Ok((0, _)) => {}
            Ok((removed, days)) => tracing::info!(
                removed,
                days,
                "Agent cleanup: removed stale agent history + events"
            ),
            Err(err) => tracing::error!(%err, "Agent cleanup failed"),
        }
    }
    let root = workspace_root(state).await;
    if due(&LAST_LEVEL_CLEANUP, ms, DAY_MS)
        && let Err(err) = cleanup_deleted_levels(db).await
    {
        tracing::error!(%err, "Cleanup of the levels of deleted conversations failed");
    }
    if due(&LAST_TRAJECTORY_COMPRESS, ms, DAY_MS) {
        let (yesterday, dir) = (now - chrono::Duration::days(1), root.clone());
        match tokio::task::spawn_blocking(move || compress_trajectory_for_date(yesterday, &dir))
            .await
        {
            Ok(Ok(Compressed::Compressed)) => {
                tracing::info!("Trajectory compress: gzipped yesterday's JSONL");
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!(%err, "Trajectory compress failed — continuing"),
            Err(err) => tracing::warn!(%err, "Trajectory compress failed — continuing"),
        }
        if let Err(err) = crate::trace_store::sweep(state, now).await {
            tracing::warn!(%err, "Full trace sweep failed — continuing");
        }
    }
    let mut handles = Vec::new();
    if LOG_PRUNE_RUNNING.load(Ordering::SeqCst) || !due(&LAST_LOG_PRUNE, ms, DAY_MS) {
        return handles;
    }
    LOG_PRUNE_RUNNING.store(true, Ordering::SeqCst);
    let pool = db.clone();
    handles.push(tokio::spawn(async move {
        match prune_log_tables(&pool, now, LOG_PRUNE_BATCH, LOG_PRUNE_MAX_BATCHES).await {
            Ok(Some(removed)) if removed.iter().any(|(_, n)| *n > 0) => {
                tracing::info!(?removed, "Log retention: pruned old rows");
            }
            Ok(_) => {}
            Err(err) => tracing::error!(%err, "Log retention prune failed"),
        }
        LOG_PRUNE_RUNNING.store(false, Ordering::SeqCst);
    }));
    handles.push(tokio::spawn(async move {
        match tokio::task::spawn_blocking(move || {
            prune_media_caches(&root, now, MEDIA_CACHE_MAX_AGE_DAYS)
        })
        .await
        {
            Ok(0) => {}
            Ok(removed) => {
                tracing::info!(removed, "Media cache: removed copies unused for 30 days");
            }
            Err(err) => tracing::error!(%err, "Media cache prune failed"),
        }
    }));
    handles
}

/// `workspace.rootPath` (`./workspace` when unset), absolute.
async fn workspace_root(state: &crate::AppState) -> PathBuf {
    let root = crate::routes::sessions::setting(state, "workspace.rootPath")
        .await
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "./workspace".into());
    std::path::absolute(&root).unwrap_or_else(|_| PathBuf::from(root))
}

/// `getEmbeddingService().cleanup({kind: 'install'}, {maxAgeDays: 30,
/// minContentLength: 50, triggeredBy: 'scheduled'})`: the install-wide
/// `runCleanup`, audited as `scheduled`. Returns its result.
///
/// # Errors
/// The database error.
pub async fn cleanup_knowledge(db: &PgPool) -> Result<Value, sqlx::Error> {
    // The install scope ignores the user; the nil id only satisfies the cast.
    let install = (
        "00000000-0000-0000-0000-000000000000".to_owned(),
        None,
        true,
    );
    crate::routes::knowledge::cleanup_rows(db, install, false, 30.0, 50.0, false, "scheduled").await
}

/// `AGENT_HISTORY_RETENTION_DAYS_DEFAULT`.
const AGENT_HISTORY_DAYS: i64 = 14;
/// `deleteCompletedBefore`'s batch.
const AGENT_DELETE_BATCH: i64 = 1000;

/// `maybeCleanupAgents`' body: the window is the `retention_policies` row of
/// purpose `agent_history` when its `max_age_days` is above 0, else 14 days;
/// `deleteCompletedBefore` then drops agents completed before it with their
/// `agent_events`, 1000 at a time. Returns `(removed, days)`.
///
/// # Errors
/// The database error.
pub async fn cleanup_agents(db: &PgPool, now: DateTime<Utc>) -> Result<(u64, i64), sqlx::Error> {
    let policy: Option<Option<i32>> = sqlx::query_scalar(
        "SELECT max_age_days FROM retention_policies WHERE purpose = 'agent_history' LIMIT 1",
    )
    .fetch_optional(db)
    .await?;
    let days = policy
        .flatten()
        .filter(|d| *d > 0)
        .map_or(AGENT_HISTORY_DAYS, i64::from);
    let cutoff = (now - chrono::Duration::milliseconds(days * DAY_MS)).to_rfc3339();
    let mut total = 0;
    loop {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM agents WHERE completed_at < $1::timestamptz LIMIT $2",
        )
        .bind(&cutoff)
        .bind(AGENT_DELETE_BATCH)
        .fetch_all(db)
        .await?;
        if ids.is_empty() {
            return Ok((total, days));
        }
        sqlx::query("DELETE FROM agent_events WHERE agent_id = ANY($1)")
            .bind(&ids)
            .execute(db)
            .await?;
        let removed = sqlx::query("DELETE FROM agents WHERE id = ANY($1)")
            .bind(&ids)
            .execute(db)
            .await?
            .rows_affected();
        total += removed;
        // A batch that removed nothing would be selected again: stop, not spin.
        if i64::try_from(ids.len()).unwrap_or(i64::MAX) < AGENT_DELETE_BATCH || removed == 0 {
            return Ok((total, days));
        }
    }
}

/// Removes the levels of deleted conversations that no note, proposed skill or
/// trajectory names any more. Those deleted in the last day stay: a turn that
/// was still running may yet store what it learned.
///
/// # Errors
/// The database error.
pub async fn cleanup_deleted_levels(db: &PgPool) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "WITH texts AS (
           SELECT concat_ws(' ', frontmatter->>'sessions', frontmatter->>'sessionId') AS t FROM notes
           UNION ALL SELECT concat_ws(' ', source_ref, source_refs::text) FROM skill_proposals
         ), named AS (
           SELECT unnest(written_in) AS id FROM notes
           UNION SELECT unnest(written_in) FROM skill_proposals
           UNION SELECT root_session_id FROM trajectory_runs
           UNION SELECT (regexp_matches(t,
             '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}', 'gi'))[1]::uuid FROM texts
         )
         DELETE FROM deleted_session_levels d
          WHERE d.deleted_at < now() - interval '1 day'
            AND NOT EXISTS (SELECT 1 FROM named WHERE named.id = d.session_id)",
    )
    .execute(db)
    .await
    .map(|done| done.rows_affected())
}

/// `CompressResult`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compressed {
    Compressed,
    AlreadyCompressed,
    NoFile,
}

/// `compressTrajectoryForDate`: gzip `<root>/trajectories/YYYY-MM-DD.jsonl`
/// (UTC date) to `.jsonl.gz` and remove the source; with the `.gz` already
/// there only the leftover source goes; no source is a no-op.
///
/// # Errors
/// The file system error.
pub fn compress_trajectory_for_date(
    date: DateTime<Utc>,
    root: &Path,
) -> std::io::Result<Compressed> {
    octipus_agent::trajectories::while_closed(|| compress(date, root))
}

fn compress(date: DateTime<Utc>, root: &Path) -> std::io::Result<Compressed> {
    use std::io::Write as _;
    let path = octipus_agent::trajectories::file_path_for(date, root);
    let mut gz_name = path.clone().into_os_string();
    gz_name.push(".gz");
    let gz = PathBuf::from(gz_name);
    if !path.exists() {
        return Ok(Compressed::NoFile);
    }
    if gz.exists() {
        std::fs::remove_file(&path)?;
        return Ok(Compressed::AlreadyCompressed);
    }
    let jsonl = std::fs::read(&path)?;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(&jsonl)?;
    std::fs::write(&gz, enc.finish()?)?;
    std::fs::remove_file(&path)?;
    Ok(Compressed::Compressed)
}

/// `LOG_RETENTION_DAYS_DEFAULT`.
const LOG_RETENTION_DAYS: i64 = 90;
const LOG_PRUNE_BATCH: i64 = 5000;
const LOG_PRUNE_MAX_BATCHES: u32 = 200;

/// `TARGETS` of src/core/log-retention.ts: name, table, rows it may delete
/// (older than `$1`).
const LOG_TARGETS: &[(&str, &str, &str)] = &[
    (
        "audit_log.api_request",
        "audit_log",
        "action = 'api_request' AND created_at < $1::timestamptz",
    ),
    (
        "hook_executions",
        "hook_executions",
        "created_at < $1::timestamptz",
    ),
    (
        "notifications.read",
        "notifications",
        "read = true AND created_at < $1::timestamptz",
    ),
    (
        "permission_requests.settled",
        "permission_requests",
        "status <> 'pending' AND created_at < $1::timestamptz",
    ),
    (
        "context_turns",
        "context_turns",
        "created_at < $1::timestamptz",
    ),
];

/// `pruneLogTables`: the window is 90 days, or the `retention_policies` row
/// of purpose `log_history` (`max_age_days` above 0; NULL or 0 turns pruning
/// off, `None`). Deletes in id batches of `batch`, at most `max_batches` per
/// target. Returns rows removed per target.
///
/// # Errors
/// The database error.
pub async fn prune_log_tables(
    db: &PgPool,
    now: DateTime<Utc>,
    batch: i64,
    max_batches: u32,
) -> Result<Option<Vec<(&'static str, u64)>>, sqlx::Error> {
    let policy: Option<Option<i32>> = sqlx::query_scalar(
        "SELECT max_age_days FROM retention_policies WHERE purpose = 'log_history' LIMIT 1",
    )
    .fetch_optional(db)
    .await?;
    let days = match policy {
        None => LOG_RETENTION_DAYS,
        Some(Some(d)) if d > 0 => i64::from(d),
        Some(_) => return Ok(None),
    };
    let cutoff = (now - chrono::Duration::milliseconds(days * DAY_MS)).to_rfc3339();
    let mut removed = Vec::new();
    for (name, table, filter) in LOG_TARGETS {
        let sql = format!(
            "DELETE FROM {table} WHERE id IN (SELECT id FROM {table} WHERE {filter} LIMIT $2)"
        );
        let mut total = 0;
        for _ in 0..max_batches {
            let n = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(&cutoff)
                .bind(batch)
                .execute(db)
                .await?
                .rows_affected();
            total += n;
            if i64::try_from(n).unwrap_or(i64::MAX) < batch {
                break;
            }
        }
        removed.push((*name, total));
    }
    Ok(Some(removed))
}

/// `MEDIA_CACHE_MAX_AGE_DAYS`.
pub const MEDIA_CACHE_MAX_AGE_DAYS: i64 = 30;
const MEDIA_MAX_REMOVED_PER_RUN: usize = 5_000;

/// The subdirectories of `path`; none when it cannot be read.
fn dirs(path: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(path).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        },
    )
}

/// `<sha256>.png` / `.jpg`: the cache's own files.
fn cache_name(name: &str) -> bool {
    name.strip_suffix(".png")
        .or_else(|| name.strip_suffix(".jpg"))
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `pruneMediaCaches`: in every workspace's `files` root under `data_root`
/// (`users/*/workspaces/*/files`, `spaces/*/files`), remove the model-ready
/// image copies in `.octipus/media/cache` not modified for `max_age_days`.
/// A cache path with a symlink or non-directory step, or outside its
/// workspace, is skipped; at most 5000 per run. Returns how many.
#[must_use]
pub fn prune_media_caches(data_root: &Path, now: DateTime<Utc>, max_age_days: i64) -> usize {
    let cutoff = now.timestamp_millis() - max_age_days * DAY_MS;
    let mut roots = Vec::new();
    for user in dirs(&data_root.join("users")) {
        roots.extend(
            dirs(&user.join("workspaces"))
                .into_iter()
                .map(|w| w.join("files")),
        );
    }
    roots.extend(
        dirs(&data_root.join("spaces"))
            .into_iter()
            .map(|s| s.join("files")),
    );
    let mut removed = 0;
    for root in roots {
        let cache = root.join(octipus_models::media::MEDIA_CACHE_DIR);
        let safe = [
            root.join(".octipus"),
            root.join(".octipus/media"),
            cache.clone(),
        ]
        .iter()
        .all(|step| std::fs::symlink_metadata(step).is_ok_and(|m| m.is_dir()));
        if !safe {
            continue;
        }
        let (Ok(real_root), Ok(real_cache)) = (root.canonicalize(), cache.canonicalize()) else {
            continue;
        };
        if !real_cache.starts_with(&real_root) || real_cache == real_root {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&cache) else {
            continue;
        };
        for entry in entries.flatten() {
            if removed >= MEDIA_MAX_REMOVED_PER_RUN {
                return removed;
            }
            if !entry.file_name().to_str().is_some_and(cache_name) {
                continue;
            }
            let file = entry.path();
            let old = std::fs::symlink_metadata(&file).is_ok_and(|m| {
                m.is_file()
                    && m.modified()
                        .is_ok_and(|t| DateTime::<Utc>::from(t).timestamp_millis() < cutoff)
            });
            if old && std::fs::remove_file(&file).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// `FINISHED_RETENTION_MS`: 30 days.
const FINISHED_JOB_RETENTION_MS: i64 = 30 * DAY_MS;

/// `pruneFinished`: terminal `background_jobs` (`done`, `error`,
/// `interrupted`, `cancelled`) finished before the 30-day window. Returns
/// the count removed.
///
/// # Errors
/// The database error.
pub async fn prune_finished_jobs(db: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    let cutoff = (now - chrono::Duration::milliseconds(FINISHED_JOB_RETENTION_MS)).to_rfc3339();
    Ok(sqlx::query(
        "DELETE FROM background_jobs WHERE status IN ('done', 'error', 'interrupted', 'cancelled')
           AND finished_at < $1::timestamptz",
    )
    .bind(cutoff)
    .execute(db)
    .await?
    .rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_claims_once_per_interval() {
        let (last, t) = (AtomicI64::new(0), 1_800_000_000_000);
        assert!(due(&last, t, WEEK_MS), "the first tick runs");
        assert!(!due(&last, t, WEEK_MS));
        assert!(!due(&last, t + WEEK_MS - 1, WEEK_MS));
        assert!(due(&last, t + WEEK_MS, WEEK_MS));
        assert!(!due(&last, t + WEEK_MS, WEEK_MS));
    }

    #[test]
    fn cache_names_are_sha256_images() {
        let h = "a".repeat(64);
        assert!(cache_name(&format!("{h}.png")));
        assert!(cache_name(&format!("{h}.jpg")));
        assert!(!cache_name(&format!("{h}.jpeg")));
        assert!(!cache_name(&format!("{}.png", "A".repeat(64))));
        assert!(!cache_name(&format!("{}.png", "a".repeat(63))));
        assert!(!cache_name("notes.png"));
    }
}
