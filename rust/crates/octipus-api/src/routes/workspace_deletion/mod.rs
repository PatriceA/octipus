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
use serde::{Deserialize, Serialize};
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
fn open() -> String {
    let late = if cfg!(test) { 0 } else { 60 };
    format!(
        "({DUE} AND (state <> 'done' OR (work <> '{{}}' AND finished_at <= now() - interval '{late} seconds')))"
    )
}
/// One that failed is tried again 2, 4, 8 … minutes after the last try, and
/// every six hours in the end.
const DUE: &str = "(attempts = 0 OR now() >= coalesce(tried_at, created_at) + interval '1 minute' *
    (CASE WHEN attempts < 9 THEN power(2, attempts) ELSE 360 END))";
/// A repeated request gets its answer for this long.
const KEEP_ANSWER: &str = "30 days";
/// Files that could not be removed for so long, and so often, are left to the
/// owner. A server that was off did not try.
const OVERDUE: &str = "files_at < now() - interval '7 days' AND attempts >= 9";
/// The same for the pass after the last step, from that step on.
const LATE_OVERDUE: &str = "finished_at < now() - interval '7 days' AND attempts >= 9";
/// What is told when that pass fails: nobody knows whether something is left.
const NOT_LOOKED: &str =
    "Perhaps entries and files that arrived at the last moment: looking for them failed";
/// So many of the things that are left are named, and of those used again.
const MAX_LEFT: usize = 20;

/// Why the work is stopped, as whoever finds it stopped reads it.
#[derive(Clone, Copy)]
struct Why {
    reason: &'static str,
    /// `interruption.event` of a pipeline.
    event: &'static str,
}

const DELETING: Why = Why {
    reason: "The workspace is being deleted.",
    event: "workspace_deleted",
};
const STOP_ONLY: Why = Why {
    reason: "The owner stopped the work in the workspace.",
    event: "workspace_stopped",
};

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
    let data = data_root(native(state)?).await?;
    let home = workspace_dir(&data, &t.user_id, &t.files_dir)?;
    let documents_root = super::documents::documents_root(state).await;
    let sp = match super::spaces::Sp::new(state).await {
        Ok(sp) => sp,
        Err(super::spaces::Refusal::Fail(e)) => return Err(e),
        Err(_) => return Err(Failure::internal("no settings snapshot")),
    };
    let bundles = super::artifacts::bundles_root(&sp);
    let mut found = Places {
        home,
        data,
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

/// The worktrees of `paths` that stay, as far as they are Octipus's own.
/// `used` is what something else uses.
async fn unsaved(paths: &[PathBuf], used: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for path in paths.iter().filter(|p| own_worktree(p).is_some()) {
        if !files::is_missing(path).unwrap_or(false)
            && (has_one_of(path, used) || worktree_stays(path).await)
        {
            out.push(path.clone());
        }
    }
    out
}

/// Whether one of `used` is in `path`, or is it.
fn has_one_of(path: &FsPath, used: &[PathBuf]) -> bool {
    files::both(&[path.to_owned()])
        .iter()
        .any(|p| used.iter().any(|u| u.starts_with(p)))
}

/// Something is only in this worktree: uncommitted work, or a repository that
/// git would remove with it. Or its own repository is not found.
async fn worktree_stays(path: &FsPath) -> bool {
    if purge::repo_of(path).is_none() || octipus_agent::swarm::has_uncommitted(path).await {
        return true;
    }
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || files::holds_repository(&path))
        .await
        .unwrap_or(true)
}

/// The branch of a worktree that Octipus made at `path`, for an agent or for
/// a lane of a pipeline; `None` for any other folder.
fn own_worktree(path: &FsPath) -> Option<String> {
    let (id, parent) = (path.file_name()?.to_str()?, path.parent()?);
    if is_lanes(parent) {
        return Some(octipus_agent::pipeline_lanes::GitLanes::branch(id));
    }
    (parent == octipus_agent::swarm::worktrees_root())
        .then(|| format!("{}{id}", octipus_agent::swarm::WORKTREE_BRANCH_PREFIX))
}

/// Whether `dir` holds the lanes of one pipeline.
fn is_lanes(dir: &FsPath) -> bool {
    dir.parent() == Some(&crate::agent_host::pipeline_effects::lanes_home())
        && dir
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("lanes-"))
}

/// Whether the worktree is gone. Its branch stays.
async fn remove_own_worktree(path: &FsPath, branch: &str) -> bool {
    match files::is_missing(path) {
        Ok(true) => {}
        Ok(false) => {
            let (Some(repo), Some(id)) = (
                purge::repo_of(path),
                path.file_name().and_then(|n| n.to_str()),
            ) else {
                tracing::warn!(path = %path.display(), "A worktree of a deleted workspace has no repository any more; it stays");
                return false;
            };
            if worktree_stays(path).await {
                tracing::warn!(path = %path.display(), "A worktree of a deleted workspace holds something that is only there; it stays");
                return false;
            }
            let done = octipus_agent::swarm::remove_worktree(id, &repo, path, branch, false).await;
            if !done.removed {
                // Why is in the log.
                return false;
            }
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), err = %e, "A worktree of a deleted workspace cannot be read");
            return false;
        }
    }
    // The last one of a pipeline; not while it has another.
    if let Some(lanes) = path.parent().filter(|p| is_lanes(p)) {
        let _ = std::fs::remove_dir(lanes);
    }
    true
}

async fn look(c: &mut PgConnection, t: &Target, places: &Places) -> Result<Preview, Failure> {
    let mut tree = content::tree(c, t, places).await?;
    let worktrees = content::worktrees(c, &t.id).await?;
    let mut worktrees: Vec<PathBuf> = worktrees.into_iter().map(PathBuf::from).collect();
    worktrees.sort_unstable();
    // Of one that was moved and is a link now, both places.
    let used =
        content::shared_folders(c, &t.id, &files::both(&worktrees), &places.other_roots).await?;
    let staying = unsaved(&worktrees, &used).await;
    let mut roots = std::mem::take(&mut tree.roots);
    for root in [
        octipus_agent::swarm::worktrees_root(),
        crate::agent_host::pipeline_effects::lanes_home(),
    ] {
        if worktrees.iter().any(|p| p.starts_with(&root))
            && !files::is_missing(&root).unwrap_or(false)
        {
            roots.extend(files::names(&root));
        }
    }
    let away = files::away(&roots);
    let mut there = std::mem::take(&mut tree.there);
    let hidden = worktrees.iter().filter(|p| files::is_away(&away, p));
    there.extend(hidden.cloned());
    let going: Vec<PathBuf> = worktrees
        .into_iter()
        .filter(|p| own_worktree(p).is_some() && !staying.contains(p))
        .filter(|p| !files::is_missing(p).unwrap_or(false))
        .collect();
    let mut preview = content::preview(c, t, places, &tree, &staying, &going).await?;
    there.extend(going);
    preview.work = Work {
        told: files::both(&[tree.kept, tree.repositories].concat()),
        roots,
        there,
        staying,
        ..Work::default()
    };
    Ok(preview)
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
        Err(reply) => {
            // Somebody may have agreed since.
            drop(tx);
            return Ok(progress(db, user, id).await?.map_or(reply, Reply::ok));
        }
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
        stopped(&state, db, &t, STOP_ONLY_WITHIN, STOP_ONLY).await?;
    }
    shown(&state, user, &id).await.map(no_store)
}

/// One row of `workspace_deletions` as its owner reads it.
fn entry((id, name, state, left, failing): (String, String, String, String, bool)) -> Value {
    let state = match state.as_str() {
        "stopping" => "stopping",
        "purging" => "deleting",
        "files" => "cleaning",
        _ => "done",
    };
    let left: Vec<&str> = left.lines().collect();
    json!({ "workspaceId": id, "name": name, "state": state, "left": left, "failing": failing })
}

/// What could not be removed yet is told, and that it keeps failing or was
/// given up; why is in the log.
const ENTRY: &str = "workspace_id::text, name, state,
    CASE WHEN state IN ('files', 'done') THEN coalesce(last_error, '') ELSE '' END,
    attempts >= 3";

/// How far the deletion of one of the user's workspaces is:
/// `{ workspaceId, name, state, left, failing }`. `stopping` can still end with the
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
    let stopped = stopped(state, db, t, STOP_WITHIN, DELETING).await;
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
        "INSERT INTO workspace_deletions (workspace_id, user_id, name, files_dir, digest, counts, work)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb, $7::jsonb)",
    )
    .bind(&t.id)
    .bind(&t.user_id)
    .bind(&now.name)
    .bind(&now.files_dir)
    .bind(digest)
    .bind(json!(content::map(&seen.counts)).to_string())
    .bind(json!(seen.work).to_string())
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
    why: Why,
) -> Result<bool, Failure> {
    let until = tokio::time::Instant::now() + within;
    loop {
        if !stop(state, db, t, why).await? {
            return Ok(true);
        }
        if tokio::time::Instant::now() >= until {
            return Ok(false);
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Ask everything that runs in the workspace to stop; true while some does.
async fn stop(state: &Arc<AppState>, db: &PgPool, t: &Target, why: Why) -> Result<bool, Failure> {
    let user = t.user_id.as_str();
    let sessions = content::sessions(&mut *db.acquire().await?, &t.id).await?;
    // Its schedules can work in a chat of another workspace. An agent there
    // has the id of that workspace, and its origin names the schedule, also
    // for a pipeline it started; the other work of the chat goes on.
    let schedules = content::schedules(&mut *db.acquire().await?, &t.id).await?;
    crate::schedule_actions::stop_runs(&schedules);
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
        let _ = manager.stop_hooks(&schedules);
        for session in &sessions {
            let _ = manager.stop_session(session, Some(user));
        }
    }
    state
        .approvals
        .expire_scope(state, Some(user), Some(&t.id), why.reason)
        .await?;

    let actor = octipus_agent::pipeline_walk::StopActor {
        user_id: user.to_owned(),
        event: why.event.into(),
    };
    let pipelines: Vec<(String, bool)> = sqlx::query_as(
        "SELECT id::text, status IN ('planning', 'running', 'awaiting_approval') FROM pipelines
          WHERE (workspace_id = $1::uuid OR session_id::text = ANY($2)
                 OR EXISTS (SELECT 1 FROM agents a WHERE a.id = root_agent_id AND a.origin->>'hookId' = ANY($3)))
            AND status NOT IN ('completed', 'failed')",
    )
    .bind(&t.id)
    .bind(&sessions)
    .bind(&schedules)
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
    .bind(why.reason)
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
        super::plugin_host::stop_plugin_run(id, why.reason);
    }

    if let Some(host) = host {
        runs |= sessions
            .iter()
            .any(|s| host.service.turns.is_running(s) || host.service.turns.queued(s) > 0);
    }
    let recorded: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM agents WHERE status = 'running' AND (workspace_id = $1::uuid OR session_id::text = ANY($2)
                   OR origin->>'hookId' = ANY($3)))
             OR EXISTS (SELECT 1 FROM pipelines WHERE status IN ('planning', 'running', 'awaiting_approval')
                   AND (workspace_id = $1::uuid OR session_id::text = ANY($2)))
             OR {}",
        content::COMPANION_RUNS
    )))
    .bind(&t.id)
    .bind(&sessions)
    .bind(&schedules)
    .fetch_one(db)
    .await?;
    runs |= content::starting(&mut *db.acquire().await?, &schedules).await? > 0;
    // It ends at its next file.
    runs |= super::scan_folders::scanning(&mut *db.acquire().await?, &t.id).await? > 0;
    Ok(runs || recorded || !jobs.is_empty())
}

// ── finishing ────────────────────────────────────────────────────────────

/// Do the steps from `step` on. What fails is noted and done again by the
/// sweep; files that cannot be removed for days are left to the owner, who
/// is shown which. Not after a try that did not come to all of them.
async fn finish(state: &Arc<AppState>, db: &PgPool, t: &Target, step: &str) -> Result<(), Failure> {
    let (left, all) = match steps(state, db, t, step).await {
        Ok(left) if left.is_empty() => {
            tracing::info!(workspace = %t.id, "Workspace deleted");
            return Ok(());
        }
        Ok(left) => (left, true),
        Err(e) => {
            tracing::error!(workspace = %t.id, err = %e, "A step of deleting a workspace failed");
            (Vec::new(), false)
        }
    };
    tracing::error!(workspace = %t.id, ?left, "The deletion of a workspace is not finished yet");
    let used = work(db, &t.id).await.unwrap_or_default().used;
    let over = format!("$3 AND state = 'files' AND {OVERDUE}");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE workspace_deletions SET attempts = attempts + 1, tried_at = now(),
                last_error = coalesce(nullif(CASE WHEN {over} THEN $4 ELSE $2 END, ''), last_error),
                finished_at = CASE WHEN {over} THEN now() END, state = CASE WHEN {over} THEN 'done' ELSE state END,
                work = CASE WHEN {over} THEN work || '{{\"givenUp\": true}}' ELSE work END
          WHERE workspace_id = $1::uuid"
    )))
    .bind(&t.id)
    .bind(lines(&left, &[]))
    .bind(all)
    .bind(lines(&left, &used))
    .execute(db)
    .await?;
    Ok(())
}

/// `left` for its owner, a line each, and what stays because something else
/// began to use it.
fn lines(left: &[PathBuf], used: &[PathBuf]) -> String {
    let named = |paths: &[PathBuf], why: &str| {
        let first = paths.iter().take(MAX_LEFT);
        let mut named: Vec<String> = first
            .map(|p| format!("{}{why}", p.to_string_lossy().replace('\n', " ")))
            .collect();
        if paths.len() > MAX_LEFT {
            let more = paths.len() - MAX_LEFT;
            named.push(format!("and {more} more{why}, named in the server log"));
        }
        named
    };
    [
        named(left, ""),
        named(used, " (something else uses it now)"),
    ]
    .concat()
    .join("\n")
}

/// What is left to do, empty when the deletion is done.
async fn steps(
    state: &Arc<AppState>,
    db: &PgPool,
    t: &Target,
    step: &str,
) -> Result<files::Failed, Failure> {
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
    let mut work = work(db, &t.id).await?;
    let left = remove_all(state, db, t, &mut work).await?;
    if !left.is_empty() {
        return Ok(left);
    }
    // What is needed once more, by [`late`].
    let work = Work {
        roots: work.roots,
        homes: work.homes,
        keep: work.keep,
        going: work.going,
        told: work.told,
        used: work.used,
        ..Work::default()
    };
    sqlx::query(
        "UPDATE workspace_deletions SET state = 'done', attempts = 0, last_error = nullif($2, ''), finished_at = now(), work = $3::jsonb
          WHERE workspace_id = $1::uuid AND state = 'files'",
    )
    .bind(&t.id)
    .bind(lines(&[], &work.used))
    .bind(json!(work).to_string())
    .execute(db)
    .await?;
    Ok(left)
}

/// Remove what is not in the database. What is left stays in `work`.
async fn remove_all(
    state: &AppState,
    db: &PgPool,
    t: &Target,
    work: &mut Work,
) -> Result<files::Failed, Failure> {
    let removed = remove_files(state, db, t, work).await;
    crate::trace_store::workspace_deleted(state, &t.id, &work.of("session")).await;
    let environments = remove_environments(state, t).await;
    let mut left = removed?;
    if let Err(e) = environments {
        tracing::warn!(workspace = %t.id, err = %e, "The environments of a deleted workspace are still in the settings");
        left.push("Settings: execution environments".into());
    }
    Ok(left)
}

/// `workspace_deletions.work`: `roots`, `staying` and `told` are of the preview
/// that was agreed to, [`purge`] adds the rest.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct Work {
    /// What the files are below: while one is not there, what is below it is
    /// not looked at.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    roots: Vec<PathBuf>,
    /// The folders that something of the workspace may still be in: only
    /// those are named while their disk is not there.
    #[serde(skip_serializing_if = "HashSet::is_empty")]
    there: HashSet<PathBuf>,
    /// The worktrees the owner was told stay. They do, also when nothing is
    /// only in them any more.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    staying: Vec<PathBuf>,
    /// The folders in `homes` and the like that the owner was told stay.
    told: Vec<PathBuf>,
    /// What stays because something else began to use it after that.
    used: Vec<PathBuf>,
    /// What could not be removed was left to the owner.
    given_up: bool,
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

    /// Add `shared` to `keep`, and what stays with the folders in it, now that
    /// their disk is there.
    fn keep_too(&mut self, homes: &[PathBuf], shared: &[PathBuf]) {
        let areas = self.folders.iter().flat_map(|f| files::kept_areas(f));
        let areas: Vec<PathBuf> = homes.iter().cloned().chain(areas).collect();
        let with = content::whole(&self.keep, &files::both(&areas));
        self.keep.extend(with);
        self.keep.extend(shared.iter().cloned());
        self.keep.sort_unstable();
        self.keep.dedup();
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

/// Take out of `work` what something else uses by now. Answers the folders
/// that are used, but for those in worktrees. `missing` are the roots that
/// are not there.
async fn drop_used(
    state: &AppState,
    db: &PgPool,
    t: &Target,
    work: &mut Work,
    missing: &[PathBuf],
) -> Result<Vec<PathBuf>, Failure> {
    // Somebody may have started to use a folder since the last try.
    let others: Vec<String> = super::sessions::configured_environments(state)
        .await?
        .iter()
        .filter(|e| text(e, "backend") != Some("ssh") && text(e, "workspaceId") != Some(&t.id))
        .flat_map(roots)
        .collect();
    let mut places = work.homes.clone();
    places.extend(work.folders.iter().flat_map(|f| files::kept_areas(f)));
    let shared =
        content::shared_folders(&mut *db.acquire().await?, &t.id, &places, &others).await?;
    // Of one that was moved and is a link now, both places. It stays whole, so
    // what is in it is not named.
    let trees = files::both(&work.worktrees);
    let in_trees =
        content::shared_folders(&mut *db.acquire().await?, &t.id, &trees, &others).await?;
    let kept: Vec<&str> = work.kept.iter().map(String::as_str).collect();
    let paths: Vec<&str> = work
        .documents
        .iter()
        .filter_map(|p| p.to_str())
        .chain(work.indexed.iter().map(String::as_str))
        .collect();
    let used = purge::used_again(&mut *db.acquire().await?, t, &kept, &paths).await?;
    // Its owner was not told that it stays.
    let names: HashSet<String> = work
        .kept
        .iter()
        .filter(|k| used.contains(k))
        .cloned()
        .collect();
    // Its disk may have been away when that was written down.
    let told = files::both(&work.told);
    let mut news: Vec<PathBuf> = shared
        .iter()
        .filter(|s| !told.iter().any(|told| s.starts_with(told)))
        .cloned()
        .collect();
    let taken = work.worktrees.iter().filter(|p| has_one_of(p, &in_trees));
    let taken: Vec<PathBuf> = taken.cloned().collect();
    news.extend(taken.iter().cloned());
    for folder in &work.folders {
        // What cannot be looked at now is tried again, or named.
        news.extend(
            files::kept_paths(folder, &names)
                .into_iter()
                .flatten()
                .map(|(_, path)| path),
        );
    }
    news.extend(
        work.documents
            .iter()
            .filter(|d| used.iter().any(|u| *d == FsPath::new(u)))
            .cloned(),
    );
    news.retain(|p| {
        !work.staying.iter().any(|s| p.starts_with(s))
            && (files::is_away(missing, p) || !files::is_missing(p).unwrap_or(false))
    });
    // One by two names.
    for path in news {
        let real = |p: &PathBuf| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if !work.used.iter().any(|u| real(u) == real(&path)) {
            tracing::warn!(workspace = %t.id, path = %path.display(), "Something else uses this of a deleted workspace now; it stays");
            work.used.push(path);
        }
    }
    work.kept.retain(|k| !used.contains(k));
    work.indexed.retain(|k| !used.contains(k));
    work.documents
        .retain(|d| !used.iter().any(|u| d == FsPath::new(u)));
    work.worktrees
        .retain(|path| !work.staying.contains(path) && !taken.contains(path));
    Ok(shared)
}

/// Remove what `work` lists and nothing else uses by now. Everything is tried;
/// what could not be removed, or is on a disk that is not there, is answered
/// and stays in `work`, with the homes.
async fn remove_files(
    state: &AppState,
    db: &PgPool,
    t: &Target,
    work: &mut Work,
) -> Result<files::Failed, Failure> {
    // Everything on a disk that is not mounted looks as if it was gone. So one
    // that is away at any time is left alone, and one that went meanwhile
    // makes this start again without it.
    let mut missing = files::away(&work.roots);
    let (after, failed) = loop {
        if !missing.is_empty() {
            tracing::warn!(workspace = %t.id, ?missing, "What a deleted workspace has below these folders is not looked at: they are not there");
        }
        let mut after = work.clone();
        let failed = remove_below(state, db, t, &mut after, &missing).await?;
        let mut gone = files::away(&work.roots);
        gone.retain(|root| !missing.contains(root));
        if gone.is_empty() {
            break (after, failed);
        }
        missing.extend(gone);
    };
    *work = after;
    sqlx::query("UPDATE workspace_deletions SET work = $2::jsonb WHERE workspace_id = $1::uuid AND state = 'files'")
        .bind(&t.id)
        .bind(serde_json::to_string(work).map_err(|e| Failure::internal(e.to_string()))?)
        .execute(db)
        .await?;
    Ok(failed)
}

/// Remove what is not below one of `missing`.
async fn remove_below(
    state: &AppState,
    db: &PgPool,
    t: &Target,
    work: &mut Work,
    missing: &[PathBuf],
) -> Result<files::Failed, Failure> {
    let shared = drop_used(state, db, t, work, missing).await?;
    let (mut worktrees, mut failed) = (Vec::new(), Vec::new());
    for path in std::mem::take(&mut work.worktrees) {
        let Some(branch) = own_worktree(&path) else {
            continue;
        };
        if files::is_away(missing, &path) {
            worktrees.push(path);
        } else if !remove_own_worktree(&path, &branch).await {
            // One that got something only it has is tried again too: its owner
            // can save that.
            failed.push(path.clone());
            worktrees.push(path);
        }
    }
    work.worktrees = worktrees;
    let (mut todo, missing) = (std::mem::take(work), missing.to_owned());
    let (after, failed) = tokio::task::spawn_blocking(move || {
        failed.extend(remove_listed(&mut todo, &missing, &shared));
        (todo, failed)
    })
    .await
    .map_err(|e| Failure::internal(e.to_string()))?;
    *work = after;
    Ok(failed)
}

/// What [`remove_below`] does off the async threads. `missing` are the roots
/// that are not there.
fn remove_listed(work: &mut Work, missing: &[PathBuf], shared: &[PathBuf]) -> files::Failed {
    let mut failed = Vec::new();
    let sessions: HashSet<String> = work.of("session").into_iter().collect();
    // What is on a disk that is not there; of the folders, those that
    // were there.
    let mut away = Vec::new();
    let there = std::mem::take(&mut work.there);
    let mut is_away = |path: &FsPath, known: bool| {
        let is = files::is_away(missing, path);
        if is && (known || there.contains(path)) {
            away.push(path.to_owned());
        }
        is
    };
    for path in &work.worktrees {
        if !is_away(path, false) {
            work.there.insert(path.clone());
        }
    }
    // Whether something is left.
    let mut left = |now: files::Failed| {
        let some = !now.is_empty();
        failed.extend(now);
        some
    };
    let mut homes = files::both(&files::unlinked(&work.homes));
    work.keep_too(&homes, shared);
    let mut again = HashSet::new();
    work.folders.retain(|folder| {
        let own = folder.join(".octipus");
        if is_away(&own, false) {
            again.extend(work.kept.iter().cloned());
            return true;
        }
        if files::is_behind_link(folder, &work.homes) {
            return false;
        }
        let mut now = Vec::new();
        again.extend(files::remove_kept(
            folder, &work.kept, shared, &work.keep, &mut now,
        ));
        let some = left(now);
        work.there.extend(some.then_some(own));
        some
    });
    work.kept = again;
    let used = files::both(shared);
    homes.extend(work.homes.iter().cloned());
    for (of, index) in super::code_index::indexes_below(&homes) {
        if !used.iter().any(|s| of.starts_with(s)) {
            left(files::remove(&index, &[]));
        }
    }
    for home in &work.homes {
        if !is_away(home, false) && left(files::remove(home, &work.keep)) {
            work.there.insert(home.clone());
        }
    }
    let (root, keep) = (&work.documents_root, &work.keep);
    let below = files::names(root);
    work.documents.retain(|path| {
        if below.iter().any(|root| path.starts_with(root)) && is_away(path, true) {
            return true;
        }
        match files::is_elsewhere(root, path) {
            // Its owner was told.
            Ok(true) => false,
            Ok(false) => left(files::remove(path, keep)),
            Err(e) => {
                tracing::warn!(path = %path.display(), err = %e, "A document of a deleted workspace could not be looked at");
                left(vec![path.clone()])
            }
        }
    });
    // Only the first step names the folder of the bundles.
    if !work.bundles.as_os_str().is_empty() {
        let mut some = false;
        for id in work.of("artifact") {
            let bundle = work.bundles.join(id);
            if is_away(&bundle, false) {
                some = true;
            } else if left(files::remove(&bundle, &[])) {
                some = true;
                work.there.insert(bundle);
            }
        }
        if !some {
            work.bundles = PathBuf::new();
        }
    }
    work.indexed.retain(|path| {
        let index = super::code_index::index_dir(path);
        is_away(&index, true) || left(files::remove(&index, &[]))
    });
    work.trajectories.retain(|path| {
        if is_away(path, true) {
            return true;
        }
        left(blank(path, &sessions))
    });
    work.there.extend(away.iter().cloned());
    // A folder stands for what is in it.
    away.sort_unstable();
    away.dedup_by(|inner, outer| inner.starts_with(outer));
    failed.extend(away);
    failed
}

/// Take the records of `sessions` out of the file `path`.
fn blank(path: &FsPath, sessions: &HashSet<String>) -> files::Failed {
    let blanked = octipus_agent::trajectories::blank::sessions(path, sessions);
    blanked.err().map_or_else(Vec::new, |e| {
        tracing::warn!(path = %path.display(), err = %e, "The records of a deleted workspace are still in a file");
        vec![path.to_owned()]
    })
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
        "SELECT state FROM workspace_deletions WHERE workspace_id = $1::uuid AND {}",
        open()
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
        "SELECT workspace_id::text AS id, user_id::text, name, files_dir FROM workspace_deletions WHERE {} ORDER BY created_at",
        open()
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

/// What a turn that was just ending wrote after its workspace was gone, and
/// what was given up. One that fails is done again, for as long as files are.
async fn late(state: &AppState, db: &PgPool, t: &Target) -> Result<(), Failure> {
    let done = once_more(state, db, t).await;
    if done.is_err() {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE workspace_deletions SET attempts = attempts + 1, tried_at = now(), work = CASE WHEN {LATE_OVERDUE} THEN '{{}}' ELSE work END,
                    files_dir = CASE WHEN {LATE_OVERDUE} THEN '' ELSE files_dir END,
                    last_error = CASE WHEN attempts < 2 OR strpos(last_error, $2) > 0 THEN last_error
                                      ELSE concat_ws(E'\n', last_error, $2) END
              WHERE workspace_id = $1::uuid AND state = 'done'"
        )))
        .bind(&t.id)
        .bind(NOT_LOOKED)
        .execute(db)
        .await?;
    }
    done
}

async fn once_more(state: &AppState, db: &PgPool, t: &Target) -> Result<(), Failure> {
    let mut work = work(db, &t.id).await?;
    let rows = purge::late(db, t, &work.going).await?;
    if rows > 0 {
        tracing::info!(workspace = %t.id, rows, "Late rows of a deleted workspace removed");
    }
    let left = remove_all(state, db, t, &mut work).await?;
    if !left.is_empty() && !work.given_up {
        // It starts over, and is given up after days too.
        sqlx::query(
            "UPDATE workspace_deletions SET state = 'files', files_at = now(), tried_at = now(), attempts = 1, last_error = $2,
                    finished_at = NULL, work = $3::jsonb
              WHERE workspace_id = $1::uuid AND state = 'done'",
        )
        .bind(&t.id)
        .bind(lines(&left, &[]))
        .bind(json!(work).to_string())
        .execute(db)
        .await?;
        return Ok(());
    }
    // The name and the folder were its owner's. The name stays with what is
    // left.
    sqlx::query(
        "UPDATE workspace_deletions SET work = '{}', files_dir = '', last_error = nullif($2, ''),
                name = CASE WHEN $2 = '' THEN '' ELSE name END, attempts = CASE WHEN $3 THEN 0 ELSE attempts END
          WHERE workspace_id = $1::uuid AND state = 'done'",
    )
    .bind(&t.id)
    .bind(lines(&left, &work.used))
    .bind(left.is_empty())
    .execute(db)
    .await?;
    Ok(())
}
