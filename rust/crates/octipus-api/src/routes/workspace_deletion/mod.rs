//! Deleting a personal workspace with everything in it.
//!
//! Its owner sees what goes and what stays ([`preview`]) and agrees to that:
//! the request names the digest of the preview and the workspace's name
//! ([`delete`]). From the agreement on the workspace is of the kind
//! `deleting`: nothing finds it or starts work in it. The request is answered
//! then; the rest goes on by itself. What runs is stopped, one transaction
//! deletes the rows ([`purge`]), then the files go ([`files`]).
//! `workspace_deletions` says how far that is: [`preview`] answers it to the
//! owner, and [`sweep`] finishes what a restart or a file that could not be
//! removed left over. Work that does not stop, or a restart while it is being
//! stopped, takes the agreement back: the row is gone and the workspace is as
//! before.

mod content;
mod files;
#[cfg(test)]
mod pg_tests;
mod purge;

use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection, PgPool};

use self::content::{Places, Preview, Remote, Target};
use super::workspaces::{coded, data_root, js_trim, native, workspace_dir};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};

/// How long running work has to stop.
const STOP_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 25 });
/// How long the owner waits who only stops the work.
const STOP_ONLY_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const STOP_POLL: Duration = Duration::from_millis(250);
/// The deletions with something left to do. The pass for late rows comes a
/// minute after the last step.
const OPEN: &str = if cfg!(test) {
    "(state <> 'done' OR work <> '{}')"
} else {
    "(state <> 'done' OR (work <> '{}' AND finished_at < now() - interval '60 seconds'))"
};
/// A repeated request gets its answer for this long.
const KEEP_ANSWER: &str = "30 days";
/// Files that could not be removed for so long are left to the owner.
const OVERDUE: &str = "state = 'files' AND created_at < now() - interval '7 days'";
/// So many of the things that are left are named.
const MAX_LEFT: usize = 20;
const REASON: &str = "The workspace is being deleted.";

/// Held while a process works on one deletion. It is a lock of a database
/// connection of its own, so that it ends with the process.
struct Lease(PgConnection);

impl Lease {
    const KEY: &str = "hashtextextended('workspace_deletion:' || $1, 0)";

    /// `None` while somebody else works on it.
    async fn take(db: &PgPool, id: &str) -> Result<Option<Self>, sqlx::Error> {
        let mut conn = db.acquire().await?.detach();
        let sql = format!("SELECT pg_try_advisory_lock({})", Self::KEY);
        let taken: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_one(&mut conn)
            .await?;
        if taken {
            return Ok(Some(Self(conn)));
        }
        conn.close().await?;
        Ok(None)
    }

    async fn release(self) {
        if let Err(err) = self.0.close().await {
            tracing::warn!(%err, "The connection of a workspace deletion was not closed");
        }
    }
}

/// Whether `workspace`, or the one of `session`, is being or was deleted:
/// nothing may start in it.
///
/// # Errors
/// The query failed.
pub(crate) async fn gone(
    db: &PgPool,
    workspace: Option<&str>,
    session: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM workspace_deletions WHERE workspace_id::text = $1)
             OR EXISTS (SELECT 1 FROM workspace_deletions d JOIN sessions s ON s.workspace_id = d.workspace_id
                         WHERE s.id::text = $2)",
    )
    .bind(workspace)
    .bind(session)
    .fetch_one(db)
    .await
}

// ── the request ──────────────────────────────────────────────────────────

fn not_found() -> Reply {
    coded(
        StatusCode::NOT_FOUND,
        "Workspace not found",
        "workspace_not_found",
    )
}

/// The signed-in owner in person: deleting is not for an agent, a token or
/// an admin acting as the user, and neither is what there is to agree to.
fn in_person(p: &Principal) -> Result<&str, Reply> {
    let Some(user) = &p.user else {
        return Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    if p.is_in_person_write() {
        Ok(&user.id)
    } else {
        Err(coded(
            StatusCode::FORBIDDEN,
            "Only the owner can delete a workspace, signed in and in person",
            "in_person_required",
        ))
    }
}

/// The caller's personal workspace that may be deleted.
async fn target(
    c: &mut PgConnection,
    user: &str,
    id: &str,
    lock: &'static str,
) -> Result<Result<Target, Reply>, Failure> {
    if !crate::pipeline::workspace::is_uuid(id) {
        return Ok(Err(not_found()));
    }
    let row: Option<(String, String, String, String, bool)> =
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id::text, user_id::text, name, files_dir, is_default FROM workspaces
              WHERE id = $1::uuid AND user_id = $2::uuid AND kind = 'personal'{lock}"
        )))
        .bind(id)
        .bind(user)
        .fetch_optional(c)
        .await?;
    Ok(match row {
        None => Err(not_found()),
        Some((.., true)) => Err(coded(
            StatusCode::BAD_REQUEST,
            "cannot delete the default workspace; promote another one first",
            "cannot_delete_default",
        )),
        Some((id, user_id, name, files_dir, false)) => Ok(Target {
            id,
            user_id,
            name,
            files_dir,
        }),
    })
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

async fn places(state: &AppState, t: &Target) -> Result<Places, Failure> {
    let home = workspace_dir(&data_root(native(state)?).await?, &t.user_id, &t.files_dir)?;
    let documents_root = super::documents::documents_root(state).await;
    let sp = match super::spaces::Sp::new(state).await {
        Ok(sp) => sp,
        Err(super::spaces::Refusal::Fail(e)) => return Err(e),
        Err(_) => return Err(Failure::internal("no settings snapshot")),
    };
    let bundles = super::artifacts::bundles_root(&sp);
    let mut found = Places {
        home,
        documents: documents_root
            .join("users")
            .join(&t.user_id)
            .join("workspaces")
            .join(&t.id),
        documents_root,
        bundles: std::path::absolute(&bundles).unwrap_or(bundles),
        environments: Vec::new(),
        other_roots: Vec::new(),
        own_roots: Vec::new(),
        remote: Vec::new(),
        backups: super::backups::kept(state).await?,
    };
    for e in super::sessions::configured_environments(state).await? {
        let roots = roots(&e);
        let theirs = text(&e, "userId") == Some(&t.user_id);
        let bound = text(&e, "workspaceId");
        let id = text(&e, "id").unwrap_or_default();
        if theirs && bound == Some(&t.id) {
            found.environments.push(id.to_owned());
        }
        if text(&e, "backend") == Some("ssh") {
            // Its folders are not on this machine.
            if theirs && bound.is_none_or(|b| b == t.id) {
                found.remote.push(Remote {
                    id: id.to_owned(),
                    name: text(&e, "name").unwrap_or(id).to_owned(),
                    roots,
                });
            }
            continue;
        }
        if theirs {
            found.own_roots.extend(roots.clone());
        }
        if !theirs || bound != Some(&t.id) {
            found.other_roots.extend(roots);
        }
    }
    found.environments.sort_unstable();
    Ok(found)
}

fn roots(environment: &Value) -> Vec<String> {
    let roots = environment.get("roots").and_then(Value::as_array);
    let roots = roots.into_iter().flatten().filter_map(Value::as_str);
    roots.map(str::to_owned).collect()
}

/// The worktrees of `paths` that hold uncommitted work, as far as they are
/// Octipus's own.
async fn unsaved(paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for path in paths.iter().filter(|p| own_worktree(FsPath::new(p))) {
        if octipus_agent::swarm::has_uncommitted(FsPath::new(path)).await {
            out.push(path.clone());
        }
    }
    out
}

fn own_worktree(path: &FsPath) -> bool {
    path.is_dir()
        && path.parent().is_some_and(|p| {
            p == octipus_agent::swarm::worktrees_root()
                || p == crate::agent_host::pipeline_effects::lanes_home()
        })
}

async fn look(c: &mut PgConnection, t: &Target, places: &Places) -> Result<Preview, Failure> {
    let tree = content::tree(c, t, places).await?;
    let unsaved = unsaved(&content::worktrees(c, &t.id).await?).await;
    content::preview(c, t, places, &tree, &unsaved).await
}

fn no_store(reply: Reply) -> Response {
    let mut res = reply.into_response();
    res.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    res
}

/// `GET /api/me/workspaces/{id}/deletion`: what deleting it does, or, once
/// that was agreed to, how far it is ([`progress`]).
pub(crate) async fn preview(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Response, Failure> {
    let user = match in_person(&p) {
        Ok(user) => user,
        Err(reply) => return Ok(no_store(reply)),
    };
    shown(&state, user, &id).await.map(no_store)
}

async fn shown(state: &AppState, user: &str, id: &str) -> Result<Reply, Failure> {
    let db = state.db()?;
    if crate::pipeline::workspace::is_uuid(id) {
        // A request that is just agreeing decides first: "it is still there"
        // must not be told a moment before it is not.
        sqlx::query(
            "SELECT 1 FROM workspaces WHERE id = $1::uuid AND user_id = $2::uuid FOR KEY SHARE",
        )
        .bind(id)
        .bind(user)
        .execute(db)
        .await?;
    }
    if let Some(body) = progress(db, user, id).await? {
        return Ok(Reply::ok(body));
    }
    // One state of the database for every number.
    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let t = match target(&mut tx, user, id, "").await? {
        Ok(t) => t,
        Err(reply) => return Ok(reply),
    };
    let places = places(state, &t).await?;
    let mut body = look(&mut tx, &t, &places).await?.body;
    body["running"] = content::running(state, &mut tx, &t.id).await?;
    Ok(Reply::ok(body))
}

/// `POST /api/me/workspaces/{id}/deletion/stop`: stop what runs in it, so that
/// its content keeps still while its owner reads what is deleted. Nothing is
/// deleted, and new work can start. Answers what [`preview`] does.
pub(crate) async fn stop_work(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Response, Failure> {
    let user = match in_person(&p) {
        Ok(user) => user,
        Err(reply) => return Ok(no_store(reply)),
    };
    let db = state.db()?;
    let found = target(&mut *db.acquire().await?, user, &id, "").await?;
    if let Ok(t) = found {
        // What still runs then is in the answer.
        stopped(&state, db, &t, STOP_ONLY_WITHIN).await?;
    }
    shown(&state, user, &id).await.map(no_store)
}

/// One row of `workspace_deletions` as its owner reads it.
fn entry((id, name, state, left): (String, String, String, String)) -> Value {
    let state = match state.as_str() {
        "stopping" => "stopping",
        "purging" => "deleting",
        "files" => "cleaning",
        _ => "done",
    };
    let left: Vec<&str> = left.lines().collect();
    json!({ "workspaceId": id, "name": name, "state": state, "left": left })
}

/// What could not be removed yet is told, not why the database refused.
const ENTRY: &str = "workspace_id::text, name, state,
    CASE WHEN state IN ('files', 'done') THEN coalesce(last_error, '') ELSE '' END";

/// How far the deletion of one of the user's workspaces is:
/// `{ workspaceId, name, state, left }`. `stopping` can still end with the
/// workspace as before; from `cleaning` on its entries are gone.
async fn progress(db: &PgPool, user: &str, id: &str) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY} FROM workspace_deletions WHERE workspace_id::text = $1 AND user_id = $2::uuid"
    )))
    .bind(id.to_lowercase())
    .bind(user)
    .fetch_optional(db)
    .await
    .map(|row| row.map(entry))
}

/// The deletions of the user's workspaces in the last 30 days, the latest
/// first.
///
/// # Errors
/// The query failed.
pub(crate) async fn recent(db: &PgPool, user: &str) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY} FROM workspace_deletions WHERE user_id = $1::uuid ORDER BY created_at DESC"
    )))
    .bind(user)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(entry).collect())
}

/// Why the workspace a request names is not there, as far as its owner
/// deleted it: `deleting` as long as it can come back, then `deleted`.
pub(crate) async fn denied(
    db: &PgPool,
    user: &str,
    id: &str,
) -> Result<Option<&'static str>, sqlx::Error> {
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM workspace_deletions WHERE workspace_id::text = $1 AND user_id = $2::uuid",
    )
    .bind(id.trim().to_lowercase())
    .bind(user)
    .fetch_optional(db)
    .await?;
    Ok(state.map(|s| {
        if matches!(s.as_str(), "stopping" | "purging") {
            "deleting"
        } else {
            "deleted"
        }
    }))
}

/// `DELETE /api/me/workspaces/{id}` `{ digest, name }`: 202 with
/// [`progress`] once the owner's agreement is stored.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let user = match in_person(&p) {
        Ok(user) => user.to_owned(),
        Err(reply) => return Ok(reply),
    };
    let db = state.db()?;
    let found = target(&mut *db.acquire().await?, &user, &id, "").await?;
    let t = match found {
        Ok(t) => t,
        Err(reply) => return agreed_before(db, &user, &id, reply).await,
    };
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let (Some(digest), Some(name)) = (text(&body, "digest"), text(&body, "name")) else {
        return Ok(coded(
            StatusCode::BAD_REQUEST,
            "Confirm the deletion with the digest of its preview and the workspace's name",
            "confirmation_required",
        ));
    };
    if js_trim(name) != js_trim(&t.name) {
        return Ok(coded(
            StatusCode::BAD_REQUEST,
            "The name is not the workspace's name",
            "name_mismatch",
        ));
    }
    let digest = digest.to_owned();
    let marking = Arc::clone(&state);
    // A closed connection does not stop it halfway.
    tokio::spawn(async move {
        let state = marking;
        let db = state.db()?;
        let lease = match mark(&state, db, &t, &digest).await? {
            Ok(lease) => lease,
            Err(reply) => return agreed_before(db, &t.user_id, &t.id, reply).await,
        };
        let answer = progress(db, &t.user_id, &t.id).await;
        let working = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = agreed(&working, &t).await {
                tracing::error!(workspace = %t.id, err = %e, "Deleting a workspace failed");
            }
            lease.release().await;
        });
        Ok(Reply::status(
            StatusCode::ACCEPTED,
            answer?.unwrap_or_default(),
        ))
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))?
}

/// How far it is, when the workspace is not there because its owner agreed to
/// this before; else `reply`.
async fn agreed_before(db: &PgPool, user: &str, id: &str, reply: Reply) -> Result<Reply, Failure> {
    Ok(match progress(db, user, id).await? {
        None => reply,
        Some(body) if body["state"] == "done" => Reply::ok(body),
        Some(body) => Reply::status(StatusCode::ACCEPTED, body),
    })
}

/// After [`mark`]: stop the work and delete, or leave the workspace as it was.
async fn agreed(state: &Arc<AppState>, t: &Target) -> Result<(), Failure> {
    let db = state.db()?;
    let stopped = stopped(state, db, t, STOP_WITHIN).await;
    if !matches!(stopped, Ok(true)) {
        if undo(db, &t.id).await? {
            tracing::warn!(workspace = %t.id, "A workspace was not deleted: its work did not stop");
        }
        return stopped.map(drop);
    }
    // From here it is finished, now or by the sweep.
    let purging = sqlx::query(
        "UPDATE workspace_deletions SET state = 'purging' WHERE workspace_id = $1::uuid AND state = 'stopping'",
    )
    .bind(&t.id)
    .execute(db)
    .await?;
    if purging.rows_affected() == 0 {
        // Taken back by a sweep that found nobody at work on it.
        return Ok(());
    }
    finish(state, db, t, "purging").await
}

/// From this transaction on nothing new starts in the workspace. The answer
/// when it is not what its owner agreed to any more.
async fn mark(
    state: &AppState,
    db: &PgPool,
    t: &Target,
    digest: &str,
) -> Result<Result<Lease, Reply>, Failure> {
    let places = places(state, t).await?;
    let mut tx = db.begin().await?;
    let now = match target(&mut tx, &t.user_id, &t.id, " FOR UPDATE").await? {
        Ok(now) => now,
        Err(reply) => return Ok(Err(reply)),
    };
    let seen = look(&mut tx, &now, &places).await?;
    if seen.digest != digest {
        let mut preview = seen.body;
        preview["running"] = content::running(state, &mut tx, &t.id).await?;
        return Ok(Err(Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "The workspace changed since you were shown what is deleted",
                "code": "content_changed", "preview": preview }),
        )));
    }
    sqlx::query("UPDATE workspaces SET kind = 'deleting' WHERE id = $1::uuid")
        .bind(&t.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO workspace_deletions (workspace_id, user_id, name, files_dir, digest, counts)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb)",
    )
    .bind(&t.id)
    .bind(&t.user_id)
    .bind(&now.name)
    .bind(&now.files_dir)
    .bind(digest)
    .bind(json!(content::map(&seen.counts)).to_string())
    .execute(&mut *tx)
    .await?;
    // Before a sweep can see the row. Only one that has just taken an earlier
    // agreement back can still hold it.
    let Some(lease) = Lease::take(db, &t.id).await? else {
        return Err(Failure::internal(
            "An earlier deletion of the workspace is just ending",
        ));
    };
    tx.commit().await?;
    Ok(Ok(lease))
}

/// The workspace is as before, without the work that did stop. False when
/// there was nothing to take back.
async fn undo(db: &PgPool, id: &str) -> Result<bool, Failure> {
    let mut tx = db.begin().await?;
    let undone = sqlx::query(
        "DELETE FROM workspace_deletions WHERE workspace_id = $1::uuid AND state = 'stopping'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    // Past that state it is deleted: there is no way back.
    if undone {
        sqlx::query(
            "UPDATE workspaces SET kind = 'personal' WHERE id = $1::uuid AND kind = 'deleting'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(undone)
}

// ── stopping ─────────────────────────────────────────────────────────────

/// Stop what runs in the workspace, again and again for as long as it has:
/// a turn that was just starting shows up late. False when some work still
/// runs then.
async fn stopped(
    state: &Arc<AppState>,
    db: &PgPool,
    t: &Target,
    within: Duration,
) -> Result<bool, Failure> {
    let until = tokio::time::Instant::now() + within;
    loop {
        if !stop(state, db, t).await? {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= until {
            return Ok(false);
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Ask everything that runs in the workspace to stop; true while some does.
async fn stop(state: &Arc<AppState>, db: &PgPool, t: &Target) -> Result<bool, Failure> {
    let user = t.user_id.as_str();
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM sessions WHERE workspace_id = $1::uuid
         UNION SELECT session_id::text FROM hooks WHERE workspace_id = $1::uuid AND session_id IS NOT NULL
         UNION SELECT s.session_id::text FROM hook_thread_sessions s JOIN hooks h ON h.id = s.hook_id
                WHERE h.workspace_id = $1::uuid",
    )
    .bind(&t.id)
    .fetch_all(db)
    .await?;
    let mut runs = false;
    let host = state.agents.get();
    if let Some(host) = host {
        for session in &sessions {
            drop(host.service.turns.stop_running(user, Some(session)));
            host.service.stop_queued(session, user);
        }
    }
    let manager = crate::agent_host::live_manager(state);
    if let Some(manager) = &manager {
        let _ = manager.stop_workspace(&t.id, None, None);
        for session in &sessions {
            let _ = manager.stop_session(session, Some(user));
        }
    }
    state
        .approvals
        .expire_scope(state, Some(user), Some(&t.id), REASON)
        .await?;

    let actor = octipus_agent::pipeline_walk::StopActor {
        user_id: user.to_owned(),
        event: "workspace_deleted".into(),
    };
    let pipelines: Vec<(String, bool)> = sqlx::query_as(
        "SELECT id::text, status IN ('planning', 'running', 'awaiting_approval') FROM pipelines
          WHERE (workspace_id = $1::uuid OR session_id::text = ANY($2))
            AND status NOT IN ('completed', 'failed')",
    )
    .bind(&t.id)
    .bind(&sessions)
    .fetch_all(db)
    .await?;
    for (id, open) in pipelines {
        if open {
            match host {
                Some(host) => host.pipelines.stop(&id, Some(&actor)).await,
                None => {
                    octipus_agent::pipeline_walk::stop_pipeline(db, &id, Some(&actor), || {}).await
                }
            }
            .map_err(|e| Failure::internal(e.to_string()))?;
        }
        // A stopped walk ends at its next step.
        runs |= host.is_some_and(|h| h.pipelines.cancellation(&id).is_some());
    }

    sqlx::query(
        "UPDATE background_jobs SET status = 'cancelled', error = $2, finished_at = now(), updated_at = now()
          WHERE workspace_id = $1::uuid AND status = 'queued'",
    )
    .bind(&t.id)
    .bind(REASON)
    .execute(db)
    .await?;
    // A document that is being read ends by itself once its row is gone.
    let jobs: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM background_jobs WHERE workspace_id = $1::uuid AND status = 'running' AND kind <> 'document'",
    )
    .bind(&t.id)
    .fetch_all(db)
    .await?;
    for id in &jobs {
        super::plugin_host::stop_plugin_run(id, REASON);
    }

    if let Some(host) = host {
        runs |= sessions
            .iter()
            .any(|s| host.service.turns.is_running(s) || host.service.turns.queued(s) > 0);
    }
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agents WHERE status = 'running' AND (workspace_id = $1::uuid OR session_id::text = ANY($2)))
             OR EXISTS (SELECT 1 FROM pipelines WHERE status IN ('planning', 'running', 'awaiting_approval')
                   AND (workspace_id = $1::uuid OR session_id::text = ANY($2)))
             OR EXISTS (SELECT 1 FROM companion_actions a JOIN companion_goals g ON g.id = a.goal_id
                   WHERE g.workspace_id = $1::uuid AND a.status = 'running' AND a.lease_until > now())
             OR EXISTS (SELECT 1 FROM companion_activations a JOIN companion_goals g ON g.id = a.goal_id
                   WHERE g.workspace_id = $1::uuid AND a.status = 'launched')
             OR EXISTS (SELECT 1 FROM companion_wakes w JOIN companion_settings c ON c.id = w.settings_id
                   WHERE c.workspace_id = $1::uuid AND w.status = 'running' AND w.lease_until > now())",
    )
    .bind(&t.id)
    .bind(&sessions)
    .fetch_one(db)
    .await?;
    // It ends at its next file.
    runs |= super::scan_folders::is_scanning(db, &t.id).await?;
    Ok(runs || recorded || !jobs.is_empty())
}

// ── finishing ────────────────────────────────────────────────────────────

/// Do the steps from `step` on. What fails is noted and done again by the
/// sweep; files that cannot be removed for days are left to the owner, who
/// is shown which.
async fn finish(state: &Arc<AppState>, db: &PgPool, t: &Target, step: &str) -> Result<(), Failure> {
    let left = match steps(state, db, t, step).await {
        Ok(left) if left.is_empty() => {
            tracing::info!(workspace = %t.id, "Workspace deleted");
            return Ok(());
        }
        Ok(left) => left,
        Err(e) => vec![e.to_string()],
    };
    tracing::error!(workspace = %t.id, ?left, "The deletion of a workspace is not finished yet");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE workspace_deletions SET attempts = attempts + 1, last_error = $2,
                finished_at = CASE WHEN {OVERDUE} THEN now() END, state = CASE WHEN {OVERDUE} THEN 'done' ELSE state END
          WHERE workspace_id = $1::uuid"
    )))
    .bind(&t.id)
    .bind(lines(&left))
    .execute(db)
    .await?;
    Ok(())
}

fn lines(left: &[String]) -> String {
    let named: Vec<String> = left
        .iter()
        .take(MAX_LEFT)
        .map(|l| l.replace('\n', " "))
        .collect();
    named.join("\n")
}

/// What is left to do, empty when the deletion is done.
async fn steps(
    state: &Arc<AppState>,
    db: &PgPool,
    t: &Target,
    step: &str,
) -> Result<Vec<String>, Failure> {
    if step == "purging" {
        let purged = purge::purge(db, t, &places(state, t).await?).await?;
        super::sessions::sessions_removed(state, &purged.sessions);
        for (group, kind, chat) in &purged.channels {
            super::channels::group_store::invalidate_group(kind, chat, group);
        }
        for artifact in &purged.artifacts {
            super::artifacts::revoke_viewers(state, artifact, "The artifact was deleted");
        }
    }
    let work = work(db, &t.id).await?;
    let mut left = remove_files(state, db, t, &work)
        .await
        .unwrap_or_else(|e| vec![e.to_string()]);
    crate::trace_store::workspace_deleted(state, &t.id, &work.of("session")).await;
    if let Err(e) = remove_environments(state, t).await {
        left.push(format!("Its execution environments: {e}"));
    }
    if !left.is_empty() {
        return Ok(left);
    }
    // The name and the folder were its owner's; the ids are needed once more.
    sqlx::query(
        "UPDATE workspace_deletions SET state = 'done', name = '', files_dir = '', last_error = NULL, finished_at = now(),
                work = jsonb_build_object('homes', work->'homes', 'keep', work->'keep', 'going', work->'going')
          WHERE workspace_id = $1::uuid AND state = 'files'",
    )
    .bind(&t.id)
    .execute(db)
    .await?;
    Ok(left)
}

/// `workspace_deletions.work`, as [`purge`] writes it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Work {
    /// The folders that go, but for what is in `keep`.
    homes: Vec<PathBuf>,
    keep: Vec<PathBuf>,
    documents_root: PathBuf,
    documents: Vec<PathBuf>,
    bundles: PathBuf,
    /// Where its chats worked: what Octipus kept for them is there.
    folders: Vec<PathBuf>,
    /// Such as `attachments/<chat>`, in the `.octipus` of those folders.
    kept: HashSet<String>,
    trajectories: Vec<PathBuf>,
    indexed: Vec<String>,
    worktrees: Vec<PathBuf>,
    going: Vec<(String, String)>,
}

impl Work {
    fn of(&self, kind: &str) -> Vec<String> {
        self.going
            .iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, id)| id.clone())
            .collect()
    }
}

async fn work(db: &PgPool, id: &str) -> Result<Work, Failure> {
    let raw: String = sqlx::query_scalar(
        "SELECT work::text FROM workspace_deletions WHERE workspace_id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    serde_json::from_str(&raw).map_err(|e| Failure::internal(e.to_string()))
}

/// Remove what `work` lists. Everything is tried; what could not be removed
/// is answered.
async fn remove_files(
    state: &AppState,
    db: &PgPool,
    t: &Target,
    work: &Work,
) -> Result<Vec<String>, Failure> {
    // Somebody may have started to use a folder since the last try.
    let others: Vec<String> = super::sessions::configured_environments(state)
        .await?
        .iter()
        .filter(|e| text(e, "backend") != Some("ssh") && text(e, "workspaceId") != Some(&t.id))
        .flat_map(roots)
        .collect();
    let shared =
        content::shared_folders(&mut *db.acquire().await?, &t.id, &work.homes, &others).await?;
    for path in work.worktrees.iter().filter(|p| own_worktree(p)) {
        let (Some(repo), Some(id)) = (
            purge::repo_of(path),
            path.file_name().and_then(|n| n.to_str()),
        ) else {
            tracing::warn!(path = %path.display(), "A worktree of a deleted workspace has no repository any more; it stays");
            continue;
        };
        let branch = format!("{}{id}", octipus_agent::swarm::WORKTREE_BRANCH_PREFIX);
        // One with uncommitted work is refused and stays; its owner was told.
        octipus_agent::swarm::remove_worktree(id, &repo, path, &branch, false).await;
    }
    let mut work = work.clone();
    tokio::task::spawn_blocking(move || {
        let sessions: HashSet<String> = work.of("session").into_iter().collect();
        let mut failed = Vec::new();
        for folder in &work.folders {
            failed.extend(files::remove_kept(folder, &work.kept));
        }
        for (of, index) in super::code_index::indexes_below(&work.homes) {
            if !shared.iter().any(|s| of.starts_with(s)) {
                failed.extend(files::remove(&index, &[]));
            }
        }
        work.keep.extend(shared);
        for home in &work.homes {
            failed.extend(files::remove(home, &work.keep));
        }
        for path in &work.documents {
            failed.extend(files::remove_document(&work.documents_root, path));
        }
        for id in work.of("artifact") {
            // Only the first step names the folder of the bundles.
            if !work.bundles.as_os_str().is_empty() {
                failed.extend(files::remove(&work.bundles.join(id), &[]));
            }
        }
        for path in &work.indexed {
            failed.extend(files::remove(&super::code_index::index_dir(path), &[]));
        }
        for path in &work.trajectories {
            if let Err(e) = octipus_agent::trajectories::blank::sessions(path, &sessions) {
                failed.push(format!("{}: {e}", path.display()));
            }
        }
        failed
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))
}

/// The workspace's execution environments, out of the settings.
async fn remove_environments(state: &AppState, t: &Target) -> Result<(), Failure> {
    let theirs =
        |e: &Value| text(e, "userId") == Some(&t.user_id) && text(e, "workspaceId") == Some(&t.id);
    if !super::sessions::configured_environments(state)
        .await?
        .iter()
        .any(theirs)
    {
        return Ok(());
    }
    let c = super::settings::ctx(state).await?;
    let written = c
        .update(
            super::settings_host::ENVIRONMENTS,
            &t.user_id,
            |current| match current {
                Value::Array(all) => Ok(all.into_iter().filter(|e| !theirs(e)).collect()),
                other => Err(format!(
                    "The execution environments are not a list: {other}"
                )),
            },
        )
        .await?;
    c.settle().await;
    written.map(drop).map_err(Failure::Internal)
}

// ── the sweep ────────────────────────────────────────────────────────────

/// Go on with every deletion that is not finished, from the step it is at.
/// The owner's agreement is stored with it.
pub(crate) async fn sweep(state: &Arc<AppState>) {
    if let Err(e) = sweep_all(state).await {
        tracing::error!(err = %e, "The sweep of deleted workspaces failed");
    }
}

async fn resume(state: &Arc<AppState>, db: &PgPool, t: &Target) -> Result<(), Failure> {
    let Some(lease) = Lease::take(db, &t.id).await? else {
        return Ok(());
    };
    // Whoever had it may just have finished.
    let step: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT state FROM workspace_deletions WHERE workspace_id = $1::uuid AND {OPEN}"
    )))
    .bind(&t.id)
    .fetch_optional(db)
    .await?;
    let done = match step.as_deref() {
        None => Ok(()),
        Some("done") => late(state, db, t).await,
        // The process that was stopping its work is gone. The work ended with
        // it or goes on elsewhere; its owner was not told that it is deleted.
        Some("stopping") => undo(db, &t.id).await.map(drop),
        Some(step) => finish(state, db, t, step).await,
    };
    lease.release().await;
    done
}

async fn sweep_all(state: &Arc<AppState>) -> Result<(), Failure> {
    let db = state.db()?;
    let open: Vec<Target> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT workspace_id::text AS id, user_id::text, name, files_dir FROM workspace_deletions WHERE {OPEN} ORDER BY created_at"
    )))
    .fetch_all(db)
    .await?;
    for t in open {
        if let Err(e) = resume(state, db, &t).await {
            tracing::error!(workspace = %t.id, err = %e, "A deleted workspace was not swept");
        }
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM workspace_deletions WHERE state = 'done' AND work = '{{}}' AND finished_at < now() - interval '{KEEP_ANSWER}'"
    )))
    .execute(db)
    .await?;
    Ok(())
}

/// What a turn that was just ending wrote after its workspace was gone.
async fn late(state: &AppState, db: &PgPool, t: &Target) -> Result<(), Failure> {
    let work = work(db, &t.id).await?;
    let rows = purge::late(db, t, &work.going).await?;
    if rows > 0 {
        tracing::info!(workspace = %t.id, rows, "Late rows of a deleted workspace removed");
    }
    crate::trace_store::workspace_deleted(state, &t.id, &work.of("session")).await;
    let again = Work {
        homes: work.homes,
        keep: work.keep,
        ..Work::default()
    };
    // What cannot be removed was tried often enough, or shows up now.
    let left = remove_files(state, db, t, &again).await?;
    sqlx::query(
        "UPDATE workspace_deletions SET work = '{}', last_error = coalesce(last_error, nullif($2, ''))
          WHERE workspace_id = $1::uuid AND state = 'done'",
    )
    .bind(&t.id)
    .bind(lines(&left))
    .execute(db)
    .await?;
    Ok(())
}
