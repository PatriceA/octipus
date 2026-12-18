//! The boot background workers of Node's `src/index.ts` that run only in
//! the process owning the background topics (`OCTIPUS_BACKGROUND_WORKERS` on
//! in Node, `OCTIPUS_CRON_OWNER=rust` here):
//!
//! - `recoverBackgroundJobs` (src/core/jobs/recover.ts) as
//!   [`recover_background_jobs`], awaited before the document worker and the
//!   channels start. Its `pruneFinished` half runs on the cron sweeps' first
//!   tick.
//! - `clearStaleRoleTurnLeases` as
//!   [`crate::cron::heartbeat::clear_stale_role_turn_leases`], awaited before
//!   the cron loop can claim.
//! - `startIndexBacklogCatchUp` (src/core/rag/index-backlog.ts) over
//!   [`run_index_backlog`].
//! - `startLearningMaintenance` (src/core/learning/consolidation.ts) with
//!   `runSkillCurator` (src/skills/curator.ts) over
//!   [`run_daily_learning_maintenance`].
//! - `startDeferredPipelineWakeups` (src/core/agent/pipeline-deferred.ts)
//!   over [`wake_deferred_pipelines`].

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use crate::AppState;
use crate::routes::{knowledge, notes, notes_write, pipelines, skill_proposals, workspace};

/// `INTERRUPTED_ERROR`.
pub const INTERRUPTED_ERROR: &str = "Interrupted by a restart";

/// `recoverBackgroundJobs` without the prune: every `running` job is
/// `interrupted`, and a document whose job died mid-flight goes from
/// `processing`/`queued` to `failed` with the reason. A failed repair is
/// logged and the others go on. Returns the number interrupted.
///
/// # Errors
///
/// The sweep update itself failed.
pub async fn recover_background_jobs(db: &PgPool) -> Result<usize, sqlx::Error> {
    let interrupted: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "UPDATE background_jobs SET status = 'interrupted', error = $1, finished_at = now(), updated_at = now()
          WHERE status = 'running'
         RETURNING id::text, kind,
           CASE WHEN jsonb_typeof(payload -> 'documentId') = 'string' THEN payload ->> 'documentId' END",
    )
    .bind(INTERRUPTED_ERROR)
    .fetch_all(db)
    .await?;
    for (id, kind, document) in &interrupted {
        let Some(document) = document.as_deref().filter(|_| kind == "document") else {
            continue;
        };
        // `updateStatus(id, 'failed', error)`: metadata becomes `{error}`.
        let repaired = sqlx::query(
            "UPDATE documents SET status = 'failed', metadata = jsonb_build_object('error', $2::text)
              WHERE id::text = $1 AND status IN ('processing', 'queued')",
        )
        .bind(document)
        .bind(INTERRUPTED_ERROR)
        .execute(db)
        .await;
        if let Err(err) = repaired {
            tracing::warn!(job_id = id, kind, err = %err, "background jobs: repair after interrupt failed");
        }
    }
    Ok(interrupted.len())
}

// ── index backlog ──────────────────────────────────────────────────────────

/// `MAX_BACKLOG_ATTEMPTS`.
pub const MAX_BACKLOG_ATTEMPTS: i32 = 5;

/// What one catch-up run did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BacklogTotals {
    pub indexed: usize,
    pub dropped: usize,
    pub failed: usize,
}

struct BacklogRow {
    kind: String,
    source_id: String,
    owner: String,
    workspace: Option<String>,
    purpose: Option<String>,
    metadata: Value,
}

/// `indexers.document`.
async fn index_document(db: &PgPool, row: &BacklogRow) -> Result<bool, String> {
    let doc: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id::text, status::text, ocr_text, original_name FROM documents WHERE id::text = $1",
    )
    .bind(&row.source_id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((id, status, text, original_name)) = doc else {
        return Ok(false);
    };
    if status == "failed" {
        return Ok(false);
    }
    let text = text.unwrap_or_default();
    let blank = octipus_models::js::trim(&text).is_empty();
    if status != "completed" && blank {
        return Err("document not processed yet".into());
    }
    if blank {
        return Ok(false);
    }
    let owner = octipus_rag::KnowledgeOwner::User {
        owner_user_id: row.owner.clone(),
        workspace_id: row.workspace.clone(),
    };
    let purpose = row.purpose.as_deref().unwrap_or("document");
    let source = format!("doc:{id}");
    octipus_rag::delete_by_source(db, &owner, purpose, &source)
        .await
        .map_err(|e| e.to_string())?;
    let file_path = row.metadata["filePath"]
        .as_str()
        .map_or(original_name, str::to_owned);
    let mut metadata = Map::new();
    metadata.insert("filePath".into(), Value::String(file_path));
    crate::note_embed::index_source(db, &owner, purpose, &source, &text, &metadata, Some(&id))
        .await?;
    Ok(true)
}

/// `indexers.note` (`reindexById`): the owner's own note, else the note of
/// the space it was saved in; chunks replaced (`indexChunks`).
async fn index_note(db: &PgPool, row: &BacklogRow) -> Result<bool, String> {
    let e = |e: crate::pipeline::Failure| e.to_string();
    let mut note = notes_write::note_in(db, notes::PERSONAL, (&row.owner, None), &row.source_id)
        .await
        .map_err(e)?;
    if note.is_none()
        && let Some(ws) = row.workspace.as_deref()
    {
        note = notes_write::note_in(
            db,
            "n.workspace_id = $2::uuid",
            (&row.owner, Some(ws)),
            &row.source_id,
        )
        .await
        .map_err(e)?;
    }
    let Some(note) = note else {
        return Ok(false);
    };
    notes_write::delete_chunks(db, &note)
        .await
        .map_err(|e| e.to_string())?;
    if octipus_models::js::trim(notes_write::text(&note, "body")).is_empty() {
        return Ok(true);
    }
    let kind = note
        .get("noteKind")
        .and_then(Value::as_str)
        .unwrap_or("note");
    crate::note_embed::index_note(db, &note, notes_write::purpose(kind)).await?;
    Ok(true)
}

/// `indexers.repo`: the owner's registered repository, re-indexed.
async fn index_repo(db: &PgPool, row: &BacklogRow) -> Result<bool, String> {
    let repo: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT name, root_path, coalesce(repo_map, ''), workspace_id::text FROM workspace_repos
          WHERE user_id = $1::uuid AND id::text = $2 LIMIT 1",
    )
    .bind(&row.owner)
    .bind(&row.source_id)
    .fetch_optional(db)
    .await
    .map_err(|e| e.to_string())?;
    let Some((name, root_path, repo_map, ws)) = repo else {
        return Ok(false);
    };
    // Only name, root and map are read by the indexer.
    let scan = octipus_tools::repos::RepoScan {
        name,
        root_path,
        remote_url: None,
        default_branch: None,
        kind: "unknown",
        languages: Vec::new(),
        package_name: None,
        dependencies: Vec::new(),
        repo_map,
        has_agents_md: false,
    };
    workspace::index_repo_knowledge(db, &row.source_id, &row.owner, ws.as_deref(), &scan).await?;
    Ok(true)
}

/// `index_backlog` as read: kind, source, owner, workspace, purpose, metadata.
type RawBacklogRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

static BACKLOG_RUNNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `runIndexBacklog`: index everything recorded while no embedding model was
/// configured, oldest first, in batches; each finished row is deleted, a
/// failing one gets `attempts + 1` and its error and is skipped for the rest
/// of the run. Nothing while the `embedding` capability is off. One run at a
/// time: a second call waits for the first and finds nothing left.
///
/// # Errors
///
/// Reading the backlog or recording a failure failed.
pub async fn run_index_backlog(db: &PgPool, batch: i64) -> Result<BacklogTotals, sqlx::Error> {
    let _running = BACKLOG_RUNNING.lock().await;
    let mut totals = BacklogTotals::default();
    let mut failed_this_run: HashSet<String> = HashSet::new();
    loop {
        if !knowledge::embedding_on(db).await? {
            break;
        }
        #[allow(clippy::cast_possible_wrap)] // a run's failures, far below i64::MAX
        let rows: Vec<RawBacklogRow> = sqlx::query_as(
            "SELECT kind, source_id, owner_user_id::text, workspace_id::text, purpose, metadata::text
               FROM index_backlog WHERE attempts < $1 ORDER BY created_at LIMIT $2",
        )
        .bind(MAX_BACKLOG_ATTEMPTS)
        .bind(batch + failed_this_run.len() as i64)
        .fetch_all(db)
        .await?;
        let todo: Vec<BacklogRow> = rows
            .into_iter()
            .filter(|r| !failed_this_run.contains(&format!("{}:{}", r.0, r.1)))
            .take(usize::try_from(batch).unwrap_or(usize::MAX))
            .map(
                |(kind, source_id, owner, workspace, purpose, metadata)| BacklogRow {
                    kind,
                    source_id,
                    owner,
                    workspace,
                    purpose,
                    metadata: serde_json::from_str(&metadata).unwrap_or(Value::Null),
                },
            )
            .collect();
        if todo.is_empty() {
            break;
        }
        for row in todo {
            let outcome = match row.kind.as_str() {
                "document" => index_document(db, &row).await,
                "note" => index_note(db, &row).await,
                "repo" => index_repo(db, &row).await,
                other => Err(format!("unknown backlog kind {other}")),
            };
            let done = match outcome {
                Ok(exists) => {
                    sqlx::query("DELETE FROM index_backlog WHERE kind = $1 AND source_id = $2")
                        .bind(&row.kind)
                        .bind(&row.source_id)
                        .execute(db)
                        .await
                        .map(|_| exists)
                        .map_err(|e| e.to_string())
                }
                Err(err) => Err(err),
            };
            match done {
                Ok(true) => totals.indexed += 1,
                Ok(false) => totals.dropped += 1,
                Err(err) => {
                    totals.failed += 1;
                    failed_this_run.insert(format!("{}:{}", row.kind, row.source_id));
                    let message: String = err.chars().take(1000).collect();
                    sqlx::query(
                        "UPDATE index_backlog SET attempts = attempts + 1, last_error = $3
                          WHERE kind = $1 AND source_id = $2",
                    )
                    .bind(&row.kind)
                    .bind(&row.source_id)
                    .bind(message)
                    .execute(db)
                    .await?;
                    tracing::warn!(%err, kind = row.kind, source_id = row.source_id, "Catch-up indexing failed for one item; will retry on the next run");
                }
            }
        }
    }
    if totals.indexed + totals.dropped + totals.failed > 0 {
        tracing::info!(
            ?totals,
            "Catch-up indexing finished (content saved while no embedding model was configured)"
        );
    }
    Ok(totals)
}

/// `startIndexBacklogCatchUp`: a run at boot when an embedding model is
/// configured, one as soon as one becomes configured, and every 5 minutes
/// while one is. Node hears the capability change as an event; here a
/// minute's poll notices it.
async fn index_backlog_loop(db: PgPool) {
    let mut every = tokio::time::interval(Duration::from_mins(1));
    let mut was_on = false;
    let mut last_run: Option<tokio::time::Instant> = None;
    loop {
        every.tick().await;
        let on = match knowledge::embedding_on(&db).await {
            Ok(on) => on,
            Err(err) => {
                tracing::error!(%err, "Catch-up indexing run failed");
                continue;
            }
        };
        let due =
            on && (!was_on || last_run.is_none_or(|at| at.elapsed() >= Duration::from_mins(5)));
        was_on = on;
        if due {
            last_run = Some(tokio::time::Instant::now());
            if let Err(err) = run_index_backlog(&db, 25).await {
                tracing::error!(%err, "Catch-up indexing run failed");
            }
        }
    }
}

// ── daily learning maintenance ─────────────────────────────────────────────

/// `MAINTENANCE_KEY`.
pub const MAINTENANCE_KEY: &str = "learning:maintenance:last-run";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// `MAINTENANCE_LEASE_MS`.
pub const MAINTENANCE_LEASE_MS: i64 = 2 * 60 * 60 * 1000;

/// What a daily run did (`MaintenanceResult` when it ran).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Maintenance {
    pub users: usize,
    pub failed: usize,
    pub merged: usize,
    /// `None` when the curator failed.
    pub curator: Option<(usize, usize)>,
}

/// `claimDailyRun`: a lease of `now - 24 h + 2 h` unless the stored last run
/// is under 24 h old; a value that is not a number counts as never run.
async fn claim_daily_run(db: &PgPool, now_ms: i64) -> Result<bool, sqlx::Error> {
    let leased = (now_ms - DAY_MS + MAINTENANCE_LEASE_MS).to_string();
    let won: Option<String> = sqlx::query_scalar(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, NULL)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = NULL
           WHERE CASE WHEN kv_store.value ~ '^[0-9]+$' THEN kv_store.value::bigint <= $3 ELSE true END
         RETURNING key",
    )
    .bind(MAINTENANCE_KEY)
    .bind(leased)
    .bind(now_ms - DAY_MS)
    .fetch_optional(db)
    .await?;
    Ok(won.is_some())
}

/// `runSkillCurator` with its defaults (flag after 30 days unused, archive
/// after 90, at most 100 inspected): `(archived, flagged)`.
///
/// # Errors
///
/// Reading the stale skills failed.
pub async fn run_skill_curator(db: &PgPool) -> Result<(usize, usize), sqlx::Error> {
    const ARCHIVE_DAYS: i64 = 90;
    const REVIEW_DAYS: i64 = 30;
    let stale: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT id, last_used_at IS NOT NULL,
                to_char(coalesce(last_used_at, created_at) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')
           FROM skills
          WHERE archived_at IS NULL AND NOT is_system AND owner_edited_at IS NULL
            AND coalesce(last_used_at, created_at) < now() - make_interval(days => $1::int)
          ORDER BY coalesce(last_used_at, created_at), created_at LIMIT 100",
    )
    .bind(i32::try_from(REVIEW_DAYS).unwrap_or(30))
    .fetch_all(db)
    .await?;
    let cutoff = chrono::Utc::now() - chrono::Duration::days(ARCHIVE_DAYS);
    let (mut archived, mut flagged) = (0, 0);
    for (id, used, seen) in &stale {
        let old = chrono::DateTime::parse_from_rfc3339(seen).is_ok_and(|t| t < cutoff);
        if !old {
            flagged += 1;
            continue;
        }
        let reason = if *used {
            format!("unused for >{ARCHIVE_DAYS} days (last_used_at={seen})")
        } else {
            format!("never used and older than {ARCHIVE_DAYS} days")
        };
        let done = sqlx::query(
            "UPDATE skills SET archived_at = now(), curation_notes = $2, updated_at = now() WHERE id = $1",
        )
        .bind(id)
        .bind(format!("auto-curator: {reason}"))
        .execute(db)
        .await;
        match done {
            Ok(_) => archived += 1,
            Err(err) => {
                tracing::warn!(skill_id = id, %err, "[skill-curator] archive failed");
                flagged += 1;
            }
        }
    }
    tracing::info!(
        inspected = stale.len(),
        archived,
        flagged,
        "[skill-curator] pass complete"
    );
    Ok((archived, flagged))
}

/// `runDailyLearningMaintenance`: at most once per 24 h across processes
/// (a `kv_store` lease), consolidate every user with open non-patch
/// proposals or live lesson notes, then run the skill curator, then record
/// the run. A failing user or curator is logged and the rest goes on.
/// `None` when another run holds the day.
///
/// # Errors
///
/// The claim or the listing of users failed (the lease bounds the retry).
pub async fn run_daily_learning_maintenance(
    state: &Arc<AppState>,
    now_ms: i64,
) -> Result<Option<Maintenance>, sqlx::Error> {
    let db = state
        .db()
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
    if !claim_daily_run(db, now_ms).await? {
        return Ok(None);
    }
    let owners: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT user_id::text FROM (
           SELECT user_id FROM skill_proposals WHERE status IN ('pending', 'candidate') AND kind <> 'patch'
           UNION SELECT user_id FROM notes WHERE note_kind = 'lesson' AND archived_at IS NULL) o",
    )
    .fetch_all(db)
    .await?;
    let mut out = Maintenance {
        users: owners.len(),
        ..Maintenance::default()
    };
    for user in &owners {
        match skill_proposals::consolidate(state, user).await {
            Ok(r) => out.merged += r.merged,
            Err(err) => {
                out.failed += 1;
                tracing::error!(%err, user_id = user, "Daily learning maintenance: consolidating this user's skill proposals and lesson notes failed");
            }
        }
    }
    match run_skill_curator(db).await {
        Ok(c) => out.curator = Some(c),
        Err(err) => tracing::error!(%err, "Daily learning maintenance: the skill curator failed"),
    }
    let recorded = sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, NULL)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = NULL",
    )
    .bind(MAINTENANCE_KEY)
    .bind(chrono::Utc::now().timestamp_millis().to_string())
    .execute(db)
    .await;
    if let Err(err) = recorded {
        tracing::error!(%err, "Daily learning maintenance: could not record the finished run; it runs again once the lease ends");
    }
    tracing::info!(?out, "Daily learning maintenance done");
    Ok(Some(out))
}

/// `startLearningMaintenance`: hourly, the first time a minute after boot.
async fn learning_maintenance_loop(state: Arc<AppState>) {
    tokio::time::sleep(Duration::from_mins(1)).await;
    let mut every = tokio::time::interval(Duration::from_hours(1));
    loop {
        every.tick().await;
        let now = chrono::Utc::now().timestamp_millis();
        if let Err(err) = run_daily_learning_maintenance(&state, now).await {
            tracing::error!(%err, "Daily learning maintenance could not start");
        }
    }
}

// ── deferred pipeline wake-ups ─────────────────────────────────────────────

static WAKING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// `wakeDeferredPipelines`: every paused run whose `resumeAfter` has passed
/// (and no earlier wake failed) is resumed in the background, once at a
/// time per run. A failed resume of a run still paused at the same
/// `resumeAfter` records `deferredWakeError`, so it is not retried blindly.
/// Returns the resumes started.
///
/// # Errors
///
/// Reading the due runs failed.
pub async fn wake_deferred_pipelines(
    state: &Arc<AppState>,
) -> Result<Vec<JoinHandle<()>>, sqlx::Error> {
    let db = state
        .db()
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
        .clone();
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let due: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, metadata->>'resumeAfter' FROM pipelines
          WHERE status = 'paused' AND metadata->>'resumeAfter' IS NOT NULL
            AND metadata->>'resumeAfter' <= $1 AND NOT (metadata ? 'deferredWakeError')
          LIMIT 50",
    )
    .bind(now)
    .fetch_all(&db)
    .await?;
    let mut started = Vec::new();
    for (id, after) in due {
        if !WAKING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone())
        {
            continue;
        }
        let state = Arc::clone(state);
        let db = db.clone();
        started.push(tokio::spawn(async move {
            if let Err(err) = pipelines::resume_stored(&state, &id).await {
                let saved = sqlx::query(
                    "UPDATE pipelines SET metadata = metadata || jsonb_build_object('deferredWakeError', $2::text),
                            updated_at = now()
                      WHERE id = $1::uuid AND status = 'paused' AND metadata->>'resumeAfter' = $3",
                )
                .bind(&id)
                .bind(format!("Error: {err}"))
                .bind(&after)
                .execute(&db)
                .await;
                if let Err(e) = saved {
                    tracing::error!(error = %e, pipeline_id = id, "Could not persist deferred wake failure");
                }
                tracing::error!(error = %err, pipeline_id = id, "Deferred pipeline wake failed; inspect before resuming");
            }
            WAKING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
        }));
    }
    Ok(started)
}

/// `startDeferredPipelineWakeups`: every 30 s, the first at once.
async fn deferred_wakeups_loop(state: Arc<AppState>) {
    let mut every = tokio::time::interval(Duration::from_secs(30));
    loop {
        every.tick().await;
        if let Err(err) = wake_deferred_pipelines(&state).await {
            tracing::error!(%err, "Deferred pipeline sweep failed");
        }
    }
}

// ── boot ───────────────────────────────────────────────────────────────────

/// The steps Node awaits before its channels and the cron loop: the job
/// recovery and the stale role-turn leases. `all_leases` is Node's
/// `storageMode() === 'embedded' || OCTIPUS_SINGLE_PROCESS === '1'`.
/// Failures are logged, as in Node.
pub async fn recover(db: &PgPool, all_leases: bool) {
    match recover_background_jobs(db).await {
        Ok(0) => {}
        Ok(interrupted) => {
            tracing::info!(interrupted, "Background jobs reconciled after restart");
        }
        Err(err) => tracing::error!(%err, "Background job recovery failed"),
    }
    if let Err(err) = crate::cron::heartbeat::clear_stale_role_turn_leases(db, all_leases).await {
        tracing::warn!(%err, "Clearing stale role heartbeat leases failed (they lapse on their own)");
    }
}

/// The periodic workers of the background-topic owner: index catch-up,
/// learning maintenance and deferred pipeline wake-ups. Abort the handles at
/// shutdown.
#[must_use]
pub fn start(state: &Arc<AppState>) -> Vec<JoinHandle<()>> {
    let Ok(db) = state.db().cloned() else {
        return Vec::new();
    };
    vec![
        tokio::spawn(index_backlog_loop(db)),
        tokio::spawn(learning_maintenance_loop(Arc::clone(state))),
        tokio::spawn(deferred_wakeups_loop(Arc::clone(state))),
    ]
}
