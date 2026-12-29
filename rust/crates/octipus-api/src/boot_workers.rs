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
//! - The settings one-shots before them, first in [`boot`] and in Node's
//!   order: `migrateEnvToDb` (src/config/migrate-env-to-db.ts) as
//!   [`migrate_env_to_db`], `bootstrapDefaultModel` (src/db/bootstrap-model.ts)
//!   as [`bootstrap_default_model`], `migrateVoiceSettingsToLanes`
//!   (src/voice/migrate-to-lanes.ts) and `bootstrapArtifactSettings`
//!   (src/core/artifacts/settings.ts) as [`bootstrap_artifact_settings`].

use std::collections::HashSet;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use octipus_models::content::Content;
use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use crate::AppState;
use crate::routes::{knowledge, notes, notes_write, pipelines, skill_proposals, workspace};

/// `migrateEnvToDb`: once per install (sentinel `_system.envMigrated`),
/// every registry setting with a non-blank environment variable goes to the
/// database: a secret to the system vault when it has none of that name, any
/// other setting to `settings` while its value is still the default. A failed
/// key is logged and the others go on.
pub(crate) async fn migrate_env_to_db(state: &AppState) {
    const SENTINEL: &str = "_system.envMigrated";
    let Ok(ctx) = crate::routes::settings::ctx(state).await else {
        tracing::error!("Env-to-DB migration skipped: no settings snapshot");
        return;
    };
    match ctx.get(SENTINEL).await {
        Ok(v) if octipus_models::js::truthy(&v) => return,
        Ok(_) => {}
        Err(err) => {
            tracing::error!(%err, "Env-to-DB migration failed");
            return;
        }
    }
    let Some(reg) = crate::settings_registry::registry() else {
        return;
    };
    let env = ctx.native.settings().env();
    let mut migrated = 0_u32;
    for def in &reg.registry {
        let Some(var) = def.env_var.as_deref() else {
            continue;
        };
        let Some(raw) = env.get(var).filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        let done = async {
            if let (true, Some(name)) = (def.is_secret, def.vault_name.as_deref()) {
                let keys = ctx.native.vault_keys().await?;
                if crate::routes::vault::get_by_name(ctx.db, &keys, "system", name)
                    .await?
                    .is_some()
                {
                    return Ok(false);
                }
                let description = format!("Auto-migrated from {var}");
                crate::routes::settings::set_system_secret(
                    ctx.db,
                    &keys,
                    name,
                    raw,
                    &description,
                    &["system", "auto-migrated"],
                )
                .await?
                .map_err(crate::pipeline::Failure::internal)?;
                return Ok(true);
            }
            let existing = ctx.stored(&def.key).await?;
            // ponytail: Node compares with `===`, so a stored array equal to
            // the default counts as changed there and as the default here.
            let is_default = existing == def.default_value(env)
                || existing.is_null()
                || existing.as_str() == Some("");
            if !is_default {
                return Ok(false);
            }
            let typed = match def.value_type.as_str() {
                // ponytail: Node stores `NaN` for a non-numeric value; refused here.
                "number" => match octipus_models::js::string_to_number(raw) {
                    Some(n) => octipus_models::js::number(n),
                    None => {
                        return Err(crate::pipeline::Failure::internal(format!(
                            "{var} is not a number"
                        )));
                    }
                },
                "boolean" => Value::Bool(raw == "true" || raw == "1"),
                "string_array" => Value::Array(
                    raw.split(',')
                        .filter(|s| !s.is_empty())
                        .map(Value::from)
                        .collect(),
                ),
                _ => Value::from(raw.as_str()),
            };
            ctx.set(&def.key, typed, "system")
                .await?
                .map_err(crate::pipeline::Failure::internal)?;
            Ok::<_, crate::pipeline::Failure>(true)
        }
        .await;
        match done {
            Ok(true) => migrated += 1,
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(%err, key = %def.key, env_var = var, "Failed to migrate setting");
            }
        }
    }
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    if let Err(err) = ctx.set(SENTINEL, Value::from(now), "system").await {
        tracing::error!(%err, "Env-to-DB migration could not store its sentinel");
        return;
    }
    tracing::info!(migrated, "Env-to-DB migration complete");
}

/// `bootstrapArtifactSettings`: a 32-byte hex `artifacts.tokenSecret` unless
/// one of at least 32 characters is stored or `ARTIFACT_TOKEN_SECRET` gives
/// one, then `artifacts.sdkSha256` kept equal to the built SDK's sidecar.
pub(crate) async fn bootstrap_artifact_settings(state: &AppState) {
    let Ok(ctx) = crate::routes::settings::ctx(state).await else {
        tracing::error!("artifact settings bootstrap skipped: no settings snapshot");
        return;
    };
    let text = |v: Value| v.as_str().map(str::to_owned).unwrap_or_default();
    let existing = ctx
        .get("artifacts.tokenSecret")
        .await
        .map(text)
        .unwrap_or_default();
    let env_secret = ctx
        .native
        .settings()
        .env()
        .get("ARTIFACT_TOKEN_SECRET")
        .is_some_and(|s| s.chars().count() >= 32);
    if existing.chars().count() < 32 && !env_secret {
        let mut bytes = [0_u8; 32];
        if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_err() {
            tracing::error!("artifact token secret: no system randomness");
        } else {
            let secret: String = bytes.iter().fold(String::new(), |mut acc, b| {
                let _ = std::fmt::Write::write_fmt(&mut acc, format_args!("{b:02x}"));
                acc
            });
            match ctx
                .set(
                    "artifacts.tokenSecret",
                    Value::from(secret),
                    "system:bootstrap",
                )
                .await
            {
                Ok(Ok(())) => tracing::info!(
                    "artifact.settings.token_secret.generated — persisted to settings (artifacts.tokenSecret)"
                ),
                Ok(Err(err)) => tracing::error!(%err, "artifact token secret not stored"),
                Err(err) => tracing::error!(%err, "artifact token secret not stored"),
            }
        }
    }
    let from_disk = crate::routes::artifact_pages::sdk_sha_from_disk();
    let stored = ctx
        .get("artifacts.sdkSha256")
        .await
        .map(text)
        .unwrap_or_default();
    if !from_disk.is_empty() && stored != from_disk {
        match ctx
            .set(
                "artifacts.sdkSha256",
                Value::from(from_disk.as_str()),
                "system:bootstrap",
            )
            .await
        {
            Ok(Ok(())) => {
                tracing::info!(sdk_sha256 = %from_disk, "artifact.settings.sdk_sha256.populated_from_disk");
            }
            Ok(Err(err)) => tracing::error!(%err, "artifact SDK sha256 not stored"),
            Err(err) => tracing::error!(%err, "artifact SDK sha256 not stored"),
        }
    }
}

/// `bootstrapDefaultModel`: on a fresh install (`model_config` empty) with
/// `BOOTSTRAP_PROVIDER` and `BOOTSTRAP_MODEL` set, the API key goes to the
/// system vault as `<provider>_api_key` and one enabled default row named
/// `<provider> <model>` is bound `primary` to every text topic. Every failure
/// is logged and the boot goes on, as Node's `try`.
pub(crate) async fn bootstrap_default_model(native: &crate::pipeline::Native) {
    let env = native.settings().env();
    let var = |k: &str| env.get(k).map_or("", |v| v.trim()).to_owned();
    let provider = var("BOOTSTRAP_PROVIDER");
    if provider.is_empty() {
        return;
    }
    let db = &native.db;
    match sqlx::query_scalar::<_, i64>("SELECT count(*) FROM model_config")
        .fetch_one(db)
        .await
    {
        Ok(0) => {}
        Ok(existing) => {
            tracing::debug!(
                existing,
                "bootstrap-model: model_config not empty, skipping seed"
            );
            return;
        }
        Err(err) => {
            tracing::error!(%err, "bootstrap-model failed — first-message UX may show the no-engine path");
            return;
        }
    }
    let (model_id, api_key, base_url) = (
        var("BOOTSTRAP_MODEL"),
        var("BOOTSTRAP_API_KEY"),
        var("BOOTSTRAP_BASE_URL"),
    );
    if model_id.is_empty() {
        tracing::warn!(%provider, "bootstrap-model: BOOTSTRAP_PROVIDER set but BOOTSTRAP_MODEL empty — skipping");
        return;
    }
    let mut api_key_ref = None;
    if !api_key.is_empty() && provider != "ollama" && provider != "cli" {
        let name = format!("{provider}_api_key");
        let description = format!("Bootstrap {provider} API key (auto-configured by setup)");
        let stored = match native.vault_keys().await {
            Ok(keys) => crate::routes::settings::set_system_secret(
                db,
                &keys,
                &name,
                &api_key,
                &description,
                &["bootstrap", &provider],
            )
            .await
            .map_err(|f| f.to_string())
            .and_then(|r| r),
            Err(f) => Err(f.to_string()),
        };
        if let Err(err) = stored {
            tracing::error!(%err, %provider, "bootstrap-model: vault write failed — aborting seed to avoid creating an unusable model row");
            return;
        }
        api_key_ref = Some(name);
    }
    let topics = crate::routes::topics::SINGLE_MODEL_CHAT_TOPICS;
    let roles: Map<String, Value> = topics
        .iter()
        .map(|t| ((*t).to_owned(), Value::from("primary")))
        .collect();
    let inserted = sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, api_key_ref, topics, topic_roles, is_enabled, is_default)
         VALUES ($1, $2, $3, NULLIF($4, ''), $5, $6, $7::jsonb, true, true)",
    )
    .bind(format!("{provider} {model_id}"))
    .bind(&provider)
    .bind(&model_id)
    .bind(&base_url)
    .bind(api_key_ref.as_deref())
    .bind(topics.as_slice())
    .bind(Value::Object(roles).to_string())
    .execute(db)
    .await;
    match inserted {
        Ok(_) => tracing::info!(
            %provider,
            %model_id,
            has_key = api_key_ref.is_some(),
            "bootstrap-model: seeded default model from BOOTSTRAP_* env"
        ),
        Err(err) => tracing::error!(%err, %provider, %model_id, "bootstrap-model: insert failed"),
    }
}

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
    /// Left waiting: the embedding model may not read them.
    pub refused: usize,
}

/// Why a row of the backlog stays.
enum Left {
    Failed(String),
    /// Its protection level keeps it from the embedding model in use.
    Refused(String),
}

impl From<String> for Left {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// `Left::Refused` when the embedding model may not read `content`: checked
/// before the earlier chunks go.
async fn admit(content: &Content) -> Result<(), Left> {
    match crate::note_embed::refused(content).await {
        Some(why) => Err(Left::Refused(why)),
        None => Ok(()),
    }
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
async fn index_document(db: &PgPool, row: &BacklogRow) -> Result<bool, Left> {
    type DocRow = (String, String, Option<String>, String);
    let doc: Option<DocRow> = sqlx::query_as(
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
        return Err("document not processed yet".to_owned().into());
    }
    if blank {
        return Ok(false);
    }
    let carries = Content::of_document(&id);
    admit(&carries).await?;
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
    crate::note_embed::index_source(
        db,
        &owner,
        purpose,
        &source,
        &text,
        &metadata,
        Some(&id),
        carries,
    )
    .await?;
    Ok(true)
}

/// `indexers.note` (`reindexById`): the owner's own note, else the note of
/// the space it was saved in; chunks replaced (`indexChunks`).
async fn index_note(db: &PgPool, row: &BacklogRow) -> Result<bool, Left> {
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
    let empty = octipus_models::js::trim(notes_write::text(&note, "body")).is_empty();
    let carries = crate::note_embed::note_content(db, &note).await;
    if !empty {
        admit(&carries).await?;
    }
    notes_write::delete_chunks(db, &note)
        .await
        .map_err(|e| e.to_string())?;
    if empty {
        return Ok(true);
    }
    let kind = note
        .get("noteKind")
        .and_then(Value::as_str)
        .unwrap_or("note");
    crate::note_embed::index_note(db, &note, notes_write::purpose(kind), carries).await?;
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
/// A row whose level keeps it from the embedding model costs no attempt and is
/// not looked at again until the model in use may read every level, or somebody
/// changed a level by hand.
///
/// # Errors
///
/// Reading the backlog or recording a failure failed.
#[allow(clippy::too_many_lines)] // one row after the other, each outcome in place
pub async fn run_index_backlog(db: &PgPool, batch: i64) -> Result<BacklogTotals, sqlx::Error> {
    let _running = BACKLOG_RUNNING.lock().await;
    let mut totals = BacklogTotals::default();
    let mut left_this_run: HashSet<String> = HashSet::new();
    let reads_all = crate::note_embed::reads_all().await;
    loop {
        if !knowledge::embedding_on(db).await? {
            break;
        }
        #[allow(clippy::cast_possible_wrap)] // a run's failures, far below i64::MAX
        let rows: Vec<RawBacklogRow> = sqlx::query_as(
            "SELECT kind, source_id, owner_user_id::text, workspace_id::text, purpose, metadata::text
               FROM index_backlog WHERE attempts < $1
                AND ($3 OR NOT metadata ? 'refused')
              ORDER BY created_at LIMIT $2",
        )
        .bind(MAX_BACKLOG_ATTEMPTS)
        .bind(batch + left_this_run.len() as i64)
        .bind(reads_all)
        .fetch_all(db)
        .await?;
        let todo: Vec<BacklogRow> = rows
            .into_iter()
            .filter(|r| !left_this_run.contains(&format!("{}:{}", r.0, r.1)))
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
            // The document worker indexes the one it is on itself.
            if row.kind == "document"
                && crate::routes::documents_worker::current().as_ref() == Some(&row.source_id)
            {
                left_this_run.insert(format!("{}:{}", row.kind, row.source_id));
                continue;
            }
            let outcome = match row.kind.as_str() {
                "document" => index_document(db, &row).await,
                "note" => index_note(db, &row).await,
                "repo" => index_repo(db, &row).await.map_err(Left::Failed),
                other => Err(Left::Failed(format!("unknown backlog kind {other}"))),
            };
            let done = match outcome {
                Ok(exists) => {
                    sqlx::query("DELETE FROM index_backlog WHERE kind = $1 AND source_id = $2")
                        .bind(&row.kind)
                        .bind(&row.source_id)
                        .execute(db)
                        .await
                        .map(|_| exists)
                        .map_err(|e| Left::Failed(e.to_string()))
                }
                Err(err) => Err(err),
            };
            match done {
                Ok(true) => totals.indexed += 1,
                Ok(false) => totals.dropped += 1,
                Err(Left::Refused(why)) => {
                    totals.refused += 1;
                    left_this_run.insert(format!("{}:{}", row.kind, row.source_id));
                    sqlx::query(
                        "UPDATE index_backlog SET metadata = metadata || $4::jsonb, last_error = $3
                          WHERE kind = $1 AND source_id = $2",
                    )
                    .bind(&row.kind)
                    .bind(&row.source_id)
                    .bind(&why)
                    .bind(crate::note_embed::REFUSED)
                    .execute(db)
                    .await?;
                    tracing::info!(%why, kind = row.kind, source_id = row.source_id, "Catch-up indexing: left out until a local embedding model is bound");
                }
                Err(Left::Failed(err)) => {
                    totals.failed += 1;
                    left_this_run.insert(format!("{}:{}", row.kind, row.source_id));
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
    if totals != BacklogTotals::default() {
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

// ── learning queue ─────────────────────────────────────────────────────────

/// `startLearningQueue` (src/core/learning/queue.ts): every 15 s, process
/// each queued `learning` job ([`crate::learning::drain`]).
async fn learning_queue_loop(state: Arc<AppState>, db: PgPool) {
    let mut every = tokio::time::interval(Duration::from_secs(15));
    loop {
        every.tick().await;
        if let Err(err) = crate::learning::drain(&state, &db).await {
            tracing::error!(%err, "Learning queue failed; queued checks remain durable");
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
    // #7: deferrals are per item; a run paused on them wakes as soon as one
    // of its items' deferral has passed, not only at the run-level time.
    let due: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, metadata->>'resumeAfter' FROM pipelines p
          WHERE status = 'paused' AND metadata->>'resumeAfter' IS NOT NULL
            AND NOT (metadata ? 'deferredWakeError')
            AND (metadata->>'resumeAfter' <= $1 OR EXISTS (SELECT 1 FROM plan_items i
                  WHERE i.pipeline_id = p.id AND i.status = 'pending'
                    AND i.lane->'block'->>'kind' = 'deferred' AND i.lane->'block'->>'until' <= $1))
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

// ── boot one-shots ─────────────────────────────────────────────────────────

/// `reapOrphans` (task-state-repository): terminal `task_state` rows whose
/// session was deleted (the table has no FK on purpose). Returns the count.
///
/// # Errors
///
/// The delete failed.
pub async fn reap_task_state_orphans(db: &PgPool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM task_state WHERE status IN ('done', 'failed', 'cancelled')
           AND NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = task_state.session_id)",
    )
    .execute(db)
    .await?
    .rows_affected())
}

/// `TOKEN_NAME` of `mcp-token-bootstrap.ts`.
pub const MCP_TOKEN_NAME: &str = "mcp-bootstrap";

/// `ensureMcpBootstrapToken`: the oldest active admin holds a valid,
/// unscoped, non-expiring `mcp-bootstrap` api token whose plaintext is in
/// `path` (Node: `~/.octipus/mcp-token`, mode 600). A file naming a live
/// token of that admin is kept; otherwise the admin's `mcp-bootstrap` rows
/// are revoked and a fresh token is issued (with Node's
/// `credential_created` audit row) and written. No admin: nothing.
/// Returns whether a token was minted.
///
/// # Errors
///
/// A database or file failure (Node logs it; the boot goes on).
pub async fn ensure_mcp_bootstrap_token(
    db: &PgPool,
    path: &std::path::Path,
) -> Result<bool, String> {
    let e = |e: sqlx::Error| e.to_string();
    let admin: Option<(String, String)> = sqlx::query_as(
        "SELECT id::text, username FROM users WHERE is_admin AND is_active ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(db)
    .await
    .map_err(e)?;
    let Some((admin, username)) = admin else {
        tracing::warn!(
            "multi-user is on but no active admin user exists — skipping MCP token bootstrap. Register an admin via the web UI then restart."
        );
        return Ok(false);
    };
    let on_disk = std::fs::read_to_string(path)
        .ok()
        .map(|t| t.trim().to_owned())
        .filter(|t| octipus_security::tokens::looks_like_api_token(t));
    if let Some(token) = on_disk {
        let live: Option<bool> = sqlx::query_scalar(
            "SELECT revoked_at IS NULL FROM api_tokens WHERE token_hash = $1 AND user_id = $2::uuid LIMIT 1",
        )
        .bind(octipus_security::tokens::hash_api_token(&token))
        .bind(&admin)
        .fetch_optional(db)
        .await
        .map_err(e)?;
        if live == Some(true) {
            return Ok(false);
        }
    }
    sqlx::query("UPDATE api_tokens SET revoked_at = now() WHERE user_id = $1::uuid AND name = $2")
        .bind(&admin)
        .bind(MCP_TOKEN_NAME)
        .execute(db)
        .await
        .map_err(e)?;
    // `getApiTokenManager().issue`: a remote member never holds a token.
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM users WHERE id = $1::uuid")
        .bind(&admin)
        .fetch_optional(db)
        .await
        .map_err(e)?;
    if kind.as_deref() != Some("local") {
        return Err("Members from other installs cannot hold API tokens here".into());
    }
    let plaintext = octipus_security::tokens::generate_api_token().map_err(|e| e.to_string())?;
    let prefix: String = plaintext
        .chars()
        .take(crate::routes::auth_rest::DISPLAY_PREFIX_LEN)
        .collect();
    let id: String = sqlx::query_scalar(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes, expires_at, metadata)
         VALUES ($1::uuid, $2, $3, $4, '{}'::text[], NULL, '{\"purpose\":\"mcp-bootstrap\",\"autoIssued\":true}'::jsonb)
         RETURNING id::text",
    )
    .bind(&admin)
    .bind(MCP_TOKEN_NAME)
    .bind(octipus_security::tokens::hash_api_token(&plaintext))
    .bind(&prefix)
    .fetch_one(db)
    .await
    .map_err(e)?;
    crate::routes::auth_rest::audit(
        db,
        &admin,
        "credential_created",
        ("api_token", &id),
        &serde_json::json!({ "name": MCP_TOKEN_NAME, "prefix": prefix }),
    )
    .await
    .map_err(|e| e.to_string())?;
    tracing::info!(
        user_id = admin,
        token_id = id,
        name = MCP_TOKEN_NAME,
        "API token issued"
    );
    write_token_file(path, &plaintext).map_err(|e| e.to_string())?;
    tracing::info!(token_path = %path.display(), admin_username = username, "Minted MCP bootstrap api token. bin/octi will pick it up on next .mcp.json regen.");
    Ok(true)
}

fn write_token_file(path: &std::path::Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{token}\n"))?;
    // Best effort, as Node's chmod.
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

/// `detectCapabilitiesForUndetectedRows`: each model row never detected is
/// asked once (Ollama) or judged by family, and stamped. Returns the rows
/// that gained a flag.
async fn detect_model_capabilities(state: &AppState) -> Result<usize, String> {
    let db = state.db().map_err(|e| e.to_string())?.clone();
    let ollama = match state.native.as_ref() {
        Some(n) => n.settings().current().await,
        None => None,
    }
    .and_then(|s| {
        s.service
            .get("ollama.url")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
    .or_else(|| state.env().get("OLLAMA_URL").cloned())
    .filter(|u| !u.is_empty());
    let client = reqwest::Client::new();
    octipus_models::registry::ModelRegistry::new(db)
        .detect_capabilities_for_undetected_rows(|row| {
            let (client, ollama) = (client.clone(), ollama.clone());
            async move {
                octipus_models::detect_inputs(
                    &client,
                    &row.provider,
                    &row.model_id,
                    row.endpoint.as_deref(),
                    ollama.as_deref(),
                )
                .await
            }
        })
        .await
        .map_err(|e| e.to_string())
}

/// Private folders of git runs and clones that a killed server left.
async fn sweep_git_folders(state: &AppState) {
    let root = crate::routes::sessions::setting(state, "workspace.rootPath").await;
    let root = root.as_ref().and_then(|v| v.as_str()).unwrap_or("");
    let root = crate::agent_host::install_root(root);
    let swept = tokio::task::spawn_blocking(move || {
        octipus_agent::repo_git::guard::sweep_private();
        octipus_tools::git::sweep_clones(&root);
    });
    if let Err(err) = swept.await {
        tracing::error!(%err, "Left-over git folders were not removed");
    }
}

/// Before anything resumes the work they were doing.
async fn stop_left_over() {
    match tokio::task::spawn_blocking(octipus_tools::shell::left_over::stop).await {
        Ok(0) | Err(_) => {}
        Ok(stopped) => tracing::warn!(
            stopped,
            "Stopped commands and CLI agents that a killed server left running"
        ),
    }
}

/// The DB-affecting one-shots of Node's boot (`src/index.ts`), in its
/// order, each logged and never stopping the boot: orphaned permission
/// requests released, stale `running` agents failed, agent events older
/// than a day deleted, model input capabilities detected (not awaited), the
/// capability probe persisted, the MCP bootstrap token ensured, background
/// jobs recovered (before the document worker and the channels), `task_state`
/// orphans reaped, the embedding-drift warning, and the stale role-turn
/// leases cleared (before the cron loop can claim). `all_leases` is Node's
/// `storageMode() === 'embedded' || OCTIPUS_SINGLE_PROCESS === '1'`;
/// `mcp_token` the token file (`~/.octipus/mcp-token`).
pub async fn boot(state: &Arc<AppState>, all_leases: bool, mcp_token: &std::path::Path) {
    let Ok(db) = state.db().cloned() else {
        return;
    };
    if let Some(native) = state.native.as_ref() {
        migrate_env_to_db(state).await;
        bootstrap_default_model(native).await;
        match crate::routes::voice::speech::Speech::new(state) {
            Ok(speech) => {
                if let Err(err) = speech.migrate_to_lanes().await {
                    tracing::error!(%err, "Moving the voice engine settings onto the speech lanes failed; bind them on the Topics page");
                }
            }
            Err(err) => {
                tracing::error!(%err, "Moving the voice engine settings onto the speech lanes failed; bind them on the Topics page");
            }
        }
        bootstrap_artifact_settings(state).await;
    }
    stop_left_over().await;
    let permissions = match state.gateway_handler() {
        Some(d) => Arc::clone(d.permissions()),
        None => octipus_agent::permissions::PermissionManager::new(db.clone()),
    };
    if let Some(manager) = crate::agent_host::live_manager(state) {
        // `gateway.start()`'s reaper first pass and periodic loop, then the
        // ledger resume, after the permission and stale-agent cleanup.
        let settings_state = Arc::clone(state);
        let (reaper, report) = octipus_agent::persistence::boot(
            &db,
            &manager,
            Some(&permissions),
            move || reaper_settings(Arc::clone(&settings_state)),
            Duration::from_mins(2),
        )
        .await;
        // ponytail: the periodic reaper lives as long as the process; hand
        // its handle to `start`'s shutdown list if a clean stop needs it.
        drop(reaper);
        if report.stale_agents > 0 {
            tracing::info!(
                stale_count = report.stale_agents,
                "Cleaned up stale agent records from previous run"
            );
        }
        if report.deleted_events > 0 {
            tracing::info!(
                deleted_events = report.deleted_events,
                "Cleaned up old agent events (>1 day)"
            );
        }
    } else {
        boot_cleanup_without_agents(&db, &permissions).await;
    }
    let detecting = Arc::clone(state);
    tokio::spawn(async move {
        if let Err(err) = detect_model_capabilities(&detecting).await {
            tracing::warn!(%err, "Model capability detection failed; rows keep their current flags");
        }
    });
    if let Err(err) = crate::routes::capabilities::probe_all(state).await {
        tracing::error!(%err, "capability probe failed — rootAgent will fall back to per-spawn probes");
    }
    if let Err(err) = ensure_mcp_bootstrap_token(&db, mcp_token).await {
        tracing::error!(%err, "MCP token bootstrap failed (non-fatal)");
    }
    sweep_git_folders(state).await;
    match recover_background_jobs(&db).await {
        Ok(0) => {}
        Ok(interrupted) => tracing::info!(interrupted, "Background jobs reconciled after restart"),
        Err(err) => tracing::error!(%err, "Background job recovery failed"),
    }
    match reap_task_state_orphans(&db).await {
        Ok(0) => {}
        Ok(removed) => tracing::warn!(
            removed,
            "task_state orphan reaper removed rows from deleted sessions"
        ),
        Err(err) => tracing::error!(%err, "task_state orphan reaper failed (non-fatal)"),
    }
    for table in ["embeddings", "memories"] {
        let distinct: Result<i64, _> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(DISTINCT embedding_version) FROM {table}"
        )))
        .fetch_one(&db)
        .await;
        match distinct {
            Ok(n) if n > 1 => tracing::warn!(
                table,
                distinct_versions = n,
                "Embedding-version drift detected: rows of several embedding models are compared"
            ),
            Ok(_) => {}
            Err(err) => tracing::debug!(%err, "embedding drift check skipped (non-fatal)"),
        }
    }
    if let Err(err) = crate::cron::heartbeat::clear_stale_role_turn_leases(&db, all_leases).await {
        tracing::warn!(%err, "Clearing stale role heartbeat leases failed (they lapse on their own)");
    }
    // Queued chat messages (steering v2, S5): run again after a restart,
    // only when no other process may still be running them.
    // ponytail: with several processes they are not replayed at boot; a
    // left-over row runs at its owner's next message in that session.
    if all_leases && let Some(host) = state.agents.get() {
        host.service.restore_followups().await;
    }
}

/// The agent cleanup of [`boot`] when no agent host runs here (no swarm to
/// reap): orphaned permission requests, stale agent rows, day-old events.
async fn boot_cleanup_without_agents(
    db: &PgPool,
    permissions: &octipus_agent::permissions::PermissionManager,
) {
    if let Err(err) = permissions.release_orphaned_requests().await {
        tracing::warn!(%err, "Could not release orphaned permission requests");
    }
    match octipus_agent::persistence::cleanup_stale_agents(db).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            stale_count = n,
            "Cleaned up stale agent records from previous run"
        ),
        Err(err) => tracing::error!(%err, "Stale agent cleanup failed"),
    }
    // Node: `.catch(() => 0)`.
    let cutoff = chrono::Utc::now() - chrono::TimeDelta::days(1);
    let deleted = octipus_agent::persistence::delete_events_older_than(db, cutoff)
        .await
        .unwrap_or(0);
    if deleted > 0 {
        tracing::info!(
            deleted_events = deleted,
            "Cleaned up old agent events (>1 day)"
        );
    }
}

/// The reaper's per-pass settings: `swarm.orphanReaperIntervalMs` (default
/// 600 000) as the age threshold and `swarm.worktreeIsolation`.
async fn reaper_settings(
    state: Arc<AppState>,
) -> (Duration, Option<octipus_agent::swarm::WorktreeSweep>) {
    let service = match &state.native {
        Some(native) => native.settings().current().await.map(|s| s.service.clone()),
        None => None,
    };
    let get = |key: &str| service.as_ref().and_then(|m| m.get(key));
    let ms = get("swarm.orphanReaperIntervalMs")
        .and_then(Value::as_u64)
        .unwrap_or(600_000);
    let isolation = get("swarm.worktreeIsolation").and_then(Value::as_bool) == Some(true);
    (
        Duration::from_millis(ms),
        Some(octipus_agent::swarm::WorktreeSweep::new(isolation)),
    )
}

/// The periodic workers of the background-topic owner: index catch-up,
/// learning maintenance, deferred pipeline wake-ups, monitors and the Companion
/// dispatcher (`startCompanion`). Abort the handles at
/// shutdown.
#[must_use]
pub fn start(state: &Arc<AppState>) -> Vec<JoinHandle<()>> {
    let Ok(db) = state.db().cloned() else {
        return Vec::new();
    };
    vec![
        tokio::spawn(learning_queue_loop(Arc::clone(state), db.clone())),
        tokio::spawn(index_backlog_loop(db)),
        tokio::spawn(learning_maintenance_loop(Arc::clone(state))),
        tokio::spawn(deferred_wakeups_loop(Arc::clone(state))),
        tokio::spawn(crate::companion_dispatch::run_loop(Arc::clone(state))),
        tokio::spawn(crate::monitors::run_loop(Arc::clone(state))),
        tokio::spawn(crate::monitor_events::run(Arc::clone(state))),
    ]
}
