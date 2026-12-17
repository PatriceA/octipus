//! Dark `/api/tasks` writes (src/api/routes/tasks.ts) in the personal scope,
//! served only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `tasks` (plan item
//! 3j-3b-8; the joint cutover c9764a53 flips them).
//!
//! Ported: the lists (`POST`/`PATCH`/`DELETE /lists`, `POST /lists/move`),
//! `DELETE /{id}`, `POST /{id}/checkout`, `POST /{id}/release` and
//! `POST /{id}/comments`, with `TaskRepo`'s scope rules (an admin reaches a
//! task by id, never a list by name), the user audit row of each mutation
//! (`auditUserTaskMutation`) and the live `tasks.changed { taskId }` push to
//! the owner's sockets (`publishPersonalTaskChanged`, core/tasks/live.ts)
//! through the Rust hub.
//!
//! `POST /`, `PATCH /{id}`, the note links and turning a role agent off
//! are in [`super::upsert`]. In a space these run in the space's scope
//! ([`super::space`]): its rows, the role's `can()`, `task.changed` to its
//! subscribers. Node keeps the in-process close listeners
//! (`notifyTaskClosed`) of a delete.

use std::collections::HashSet;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_agent::hub::NewEvent;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::space::SpaceScope;
use super::tool::{Claim, Fail, NOW_MS, Scope, is_active, make_from_note, slice16};
use super::{ROW_JSON, list_rows, not_found, scope};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, js_trim};
use crate::reminders::Carry;
use crate::routes::notes::{body_object, rows, utf16_len};
use crate::routes::spaces::{self, Refusal};
use crate::task_wakeups::Cause;

/// The column list of a returned `task_comments` row, as Drizzle names it.
const COMMENT_JSON: &str = "json_build_object('id', c.id, 'taskId', c.task_id, 'userId', c.user_id,
    'authorKind', c.author_kind, 'authorRef', c.author_ref, 'body', c.body, 'createdAt',
    to_char(c.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text";

// ── the live push and the audit row ─────────────────────────────────────

/// The event `publishPersonalTaskChanged` publishes: `tasks.changed
/// { taskId }` to the owner's own connections (the repository writes of
/// [`Scope`] publish it on the hub; without a Rust gateway nobody listens).
pub(crate) fn changed_event(user: &str, task: &str) -> NewEvent {
    NewEvent::new(
        "tasks.changed",
        "tasks",
        Some(user),
        None,
        json!({ "taskId": task }),
    )
}

/// `auditUserTaskMutation`: filed under the task's owner; the actor is the
/// caller, `onBehalfOf` the owner when they differ (an admin on someone
/// else's task). No run. A failed write is logged, the mutation kept.
pub(super) async fn audit(db: &PgPool, actor: &str, task: &Value, op: &str, change: &[&str]) {
    let owner = str_of(task, "userId").unwrap_or_default();
    let id = str_of(task, "id").unwrap_or_default();
    let who = if actor == owner {
        json!({ "kind": "user", "id": actor })
    } else {
        json!({ "kind": "user", "id": actor, "onBehalfOf": owner })
    };
    let details =
        json!({ "taskId": id, "op": op, "change": change, "actor": who, "runId": Value::Null });
    let written = sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
         VALUES ($1::uuid, 'task_mutated', 'task', $2, NULL, $3::jsonb)",
    )
    .bind(owner)
    .bind(id)
    .bind(details.to_string())
    .execute(db)
    .await;
    if let Err(err) = written {
        tracing::warn!(%err, task_id = id, op, "Task audit write failed — mutation kept");
    }
}

pub(super) fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

// ── schema helpers (TypeBox: a failure is 422) ───────────────────────────

pub(super) fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// `t.String({ minLength, maxLength })`, UTF-16 units.
pub(super) fn bounded(v: Option<&Value>, min: usize, max: usize) -> Result<&str, Failure> {
    match v {
        Some(Value::String(s)) if (min..=max).contains(&utf16_len(s)) => Ok(s),
        _ => Err(invalid()),
    }
}

/// `t.Optional(t.String({ maxLength }))`.
pub(super) fn opt_bounded<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    b.get(key).map(|v| bounded(Some(v), 0, max)).transpose()
}

/// `t.Optional(t.Boolean())`.
pub(super) fn opt_bool(b: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(invalid()),
    }
}

/// `t.Optional(t.Object(…))` body: none when the request sent nothing.
fn opt_body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    if bytes.is_empty() {
        Ok(Map::new())
    } else {
        body_object(bytes)
    }
}

/// The 400 of a thrown repository error.
pub(super) fn bad_request(message: impl Into<String>) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": message.into() }))
}

/// `name.trim().slice(0, 100)`.
fn list_name(name: &str) -> &str {
    slice16(js_trim(name), 100)
}

// ── lists ────────────────────────────────────────────────────────────────

/// `POST /api/tasks/lists` `{ name }`: an empty list; 409 when a list of
/// that name exists, in any case.
pub(crate) async fn create_list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let name = bounded(b.get("name"), 1, 100)?;
    let scoped = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    if let Err(f) = s.can("write") {
        return refused(f);
    }
    let (db, user, ws) = (s.db, s.user, s.ws);
    let clean = list_name(name);
    if clean.is_empty() {
        return Ok(bad_request("A list needs a name"));
    }
    let lower = clean.to_lowercase();
    if list_rows(db, s.space, (user, ws))
        .await?
        .iter()
        .any(|(n, _)| n.to_lowercase() == lower)
    {
        return Ok(Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": format!("A list called \"{clean}\" already exists") }),
        ));
    }
    sqlx::query(
        "INSERT INTO task_lists (user_id, workspace_id, name) VALUES ($1::uuid, $2::uuid, $3)",
    )
    .bind(user)
    .bind(ws)
    .bind(clean)
    .execute(db)
    .await?;
    Ok(Reply::ok(json!({ "name": clean })))
}

/// The scope's rows (`rows(tasks)`, no by-id reach) moved by `sets`, each
/// told (`afterWrite(row, row)`) and audited as a list move; the ids moved.
async fn move_rows(
    s: &Scope<'_>,
    filter: &str,
    category: Option<&str>,
    arg: Value,
) -> Result<Vec<String>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE tasks t SET category = $3, updated_at = {NOW_MS}
          WHERE {} AND {filter}
         RETURNING {ROW_JSON}",
        s.rows("t")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(category)
    .bind(arg.to_string())
    .fetch_all(s.db)
    .await?;
    let moved = rows(&texts)?;
    for row in &moved {
        s.after_write(row, Some(row)).await;
    }
    // `auditListMove`: the moved rows, read back in the by-id scope.
    for row in &moved {
        audit(s.db, s.user, row, "update", &["category"]).await;
    }
    Ok(moved
        .iter()
        .filter_map(|r| str_of(r, "id").map(str::to_owned))
        .collect())
}

/// `PATCH /api/tasks/lists` `{ name, newName }`: every to-do of the list
/// (archived ones too) and the stored empty list move; onto an existing
/// name the two merge.
pub(crate) async fn rename_list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let name = bounded(b.get("name"), 1, 100)?;
    let new_name = bounded(b.get("newName"), 1, 100)?;
    let scoped = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    if let Err(f) = s.can("write") {
        return refused(f);
    }
    let to = list_name(new_name);
    if to.is_empty() {
        return Ok(bad_request("A list needs a name"));
    }
    let ids = move_rows(
        &s,
        "t.category = ($4::jsonb #>> '{}')",
        Some(to),
        json!(name),
    )
    .await?;
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE task_lists t SET name = $3 WHERE {} AND t.name = $4",
        s.list_rows()
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(to)
    .bind(name)
    .execute(s.db)
    .await?;
    Ok(Reply::ok(
        json!({ "name": js_trim(new_name), "taskIds": ids }),
    ))
}

/// `DELETE /api/tasks/lists?name=`: the to-dos stay, in no list; the
/// stored empty list goes. `taskIds` are the ones moved (for an Undo).
pub(crate) async fn delete_list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(query): RawQuery,
) -> Result<Reply, Failure> {
    let pairs =
        serde_urlencoded::from_str::<Vec<(String, String)>>(query.as_deref().unwrap_or_default())
            .map_err(|_| Failure::Validation("query".into()))?;
    let mut names = pairs.iter().filter(|(k, _)| k == "name").map(|(_, v)| v);
    let name = match (names.next(), names.next()) {
        (Some(n), None) if (1..=100).contains(&utf16_len(n)) => n.clone(),
        _ => return Err(Failure::Validation("query".into())),
    };
    let scoped = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    if let Err(f) = s.can("write") {
        return refused(f);
    }
    let ids = move_rows(&s, "t.category = ($4::jsonb #>> '{}')", None, json!(name)).await?;
    sqlx::query(AssertSqlSafe(format!(
        "DELETE FROM task_lists t WHERE {} AND t.name = $3",
        s.list_rows()
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(&name)
    .execute(s.db)
    .await?;
    Ok(Reply::ok(json!({ "taskIds": ids })))
}

/// `POST /api/tasks/lists/move` `{ taskIds, name }`: the scope's to-dos of
/// `taskIds` into list `name` (null: no list).
pub(crate) async fn move_to_list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let ids: Vec<&str> = match b.get("taskIds") {
        Some(Value::Array(a)) if a.len() <= 1000 => a
            .iter()
            .map(|v| v.as_str().ok_or_else(invalid))
            .collect::<Result<_, _>>()?,
        _ => return Err(invalid()),
    };
    let name = match b.get("name") {
        Some(Value::Null) => None,
        v @ Some(_) => Some(bounded(v, 1, 100)?),
        None => return Err(invalid()),
    };
    let scoped = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    if let Err(f) = s.can("write") {
        return refused(f);
    }
    let mut valid: Vec<&str> = vec![];
    for id in ids.into_iter().filter(|i| is_uuid(i)) {
        if !valid.contains(&id) {
            valid.push(id);
        }
    }
    if valid.is_empty() {
        return Ok(Reply::ok(json!({ "taskIds": [] })));
    }
    // `name?.trim().slice(0, 100) || null`.
    let category = name.map(list_name).filter(|n| !n.is_empty());
    let ids = move_rows(
        &s,
        "t.id IN (SELECT jsonb_array_elements_text($4::jsonb)::uuid)",
        category,
        json!(valid),
    )
    .await?;
    Ok(Reply::ok(json!({ "taskIds": ids })))
}

// ── one task ─────────────────────────────────────────────────────────────

/// The by-id scope of a request: the caller, their workspace, an admin's
/// reach (never in a space), the zone it reported, the space it acts in,
/// and where its writes are told.
pub(super) fn by_id<'a>(
    state: &'a AppState,
    (user, ws, admin): (&'a str, Option<&'a str>, bool),
    space: Option<&'a SpaceScope>,
    tz: Option<&'a str>,
) -> Result<Scope<'a>, Failure> {
    Ok(Scope {
        db: state.db()?,
        user,
        ws,
        admin: admin && space.is_none(),
        tz,
        hub: state.gateway().map(|g| g.hub().as_ref()),
        space,
        gateway: state.gateway().map(AsRef::as_ref),
    })
}

/// A refusal of the scope: a `SpaceError` keeps its status as
/// `{ error, code }` (the routes' error handler); anything else is Node's 500.
pub(super) fn refused(f: Fail) -> Result<Reply, Failure> {
    match f {
        Fail::Space(code, message) => spaces::done(Err(Refusal::Space(code, message))),
        other => Err(fail(other)),
    }
}

/// `POST /api/notes/{id}/todos` (notes.ts): `makeTodosFromNote` with the
/// body's `lines`; each to-do made is audited and served with its linked
/// notes, `marked: false` with the `reason` when the lines took no marks.
pub(crate) async fn todos_from_note(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    // `t.Optional(t.Object({ lines: t.Optional(t.Array(t.Integer({ minimum: 0 }), { maxItems: 200 })) }))`.
    let wanted = if bytes.is_empty() {
        None
    } else {
        match body_object(&bytes)?.get("lines") {
            None => None,
            Some(Value::Array(a)) if a.len() <= 200 => Some(
                a.iter()
                    .map(|v| match v.as_f64() {
                        #[allow(clippy::cast_possible_truncation)]
                        Some(n) if n.fract() == 0.0 && n >= 0.0 => Ok(n as i64),
                        _ => Err(invalid()),
                    })
                    .collect::<Result<HashSet<i64>, _>>()?,
            ),
            Some(_) => return Err(invalid()),
        }
    };
    let (user, ws, _) = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, (user, ws, false), space.as_ref(), None)?;
    let made = match make_from_note(&s, &id, wanted.as_ref(), ("user", None), true).await {
        Ok(made) => made,
        Err(f) => return refused(f),
    };
    let Some((mut tasks, reason)) = made else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Note not found" }),
        ));
    };
    for task in &tasks {
        audit(s.db, user, task, "create", &["title", "status"]).await;
    }
    super::with_linked_notes(s.db, space.as_ref(), (user, ws), &mut tasks).await?;
    let mut out = json!({ "tasks": tasks, "marked": reason.is_none() });
    if let Some(why) = reason {
        out["reason"] = Value::String(why);
    }
    Ok(Reply::ok(out))
}

/// `DELETE /api/tasks/{id}`.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let scoped = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    let db = s.db;
    // Read first: the audit row is filed under the task's owner.
    let Some(existing) = s.find(&id).await.map_err(fail)? else {
        return Ok(not_found());
    };
    if let Err(f) = s.can("write") {
        return refused(f);
    }
    // A repeating occurrence's note links go with its row: read first, so
    // the next one can take them on (by id alone, as Node).
    let carry: Vec<Carry> = if is_uuid(&id) {
        sqlx::query_as(
            "SELECT note_id::text, anchor, created_by::text FROM task_note_links WHERE task_id = $1::uuid",
        )
        .bind(&id)
        .fetch_all(db)
        .await?
    } else {
        vec![]
    };
    let gone: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "DELETE FROM tasks t WHERE t.id = $3::uuid AND {} RETURNING {ROW_JSON}",
        s.reach("t")
    )))
    .bind(scoped.0)
    .bind(scoped.1)
    .bind(&id)
    .fetch_optional(db)
    .await?;
    let Some(gone) = gone
        .map(|t| rows(&[t]))
        .transpose()?
        .and_then(|mut r| r.pop())
    else {
        return Ok(not_found());
    };
    let status = str_of(&gone, "status").unwrap_or_default().to_owned();
    // Deleting an occurrence of a series skips it: the series goes on.
    if is_active(&status) && gone.get("repeat").is_some_and(|r| !r.is_null()) {
        s.next_after_delete(&gone, &carry).await;
    }
    if is_active(&status) {
        // `wakeAfter({ ...gone, updatedAt: new Date() }, gone.status, 'deleted')`.
        let mut closed = gone.clone();
        closed["updatedAt"] = json!(
            chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string()
        );
        s.wake_after(&closed, &status, Cause::Deleted).await;
    }
    s.changed_gone(&gone).await;
    audit(db, scoped.0, &existing, "delete", &[]).await;
    Ok(Reply::ok(json!({ "deleted": true })))
}

/// A repository failure: a thrown message is Node's 500 here too (the
/// routes below catch nothing), a database error likewise.
pub(super) fn fail(f: super::tool::Fail) -> Failure {
    Failure::internal(f.message())
}

/// `POST /api/tasks/{id}/checkout` `{ actor?, runId?, early? }`: one
/// conditional claim; 409 names why not.
pub(crate) async fn checkout(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = opt_body(&bytes)?;
    let actor = opt_bounded(&b, "actor", 200)?;
    let run = opt_bounded(&b, "runId", 200)?;
    let early = opt_bool(&b, "early")?;
    let scoped = scope_or_reply!(principal);
    let given = actor.map(js_trim).filter(|a| !a.is_empty());
    let actor = given.map_or_else(|| format!("user:{}", scoped.0), str::to_owned);
    // The user claiming it themselves, or a runner told so, may take a future occurrence now.
    let early = early.unwrap_or(given.is_none());
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    let claim = match s.checkout(&id, &actor, run, early).await {
        Ok(claim) => claim,
        Err(f) => return refused(f),
    };
    Ok(match claim {
        // The scope told the owner (`changed`).
        Claim::Ok(task) => Reply::ok(task),
        Claim::NotFound | Claim::Unheld(_) => not_found(),
        Claim::Blocked((blockers, open_children)) => Reply::status(
            StatusCode::CONFLICT,
            json!({
                "error": "Task is blocked",
                "reason": "blocked",
                "waiting": {
                    "blockers": blockers.iter().map(|(id, title)| json!({ "id": id, "title": title })).collect::<Vec<_>>(),
                    "openChildren": open_children,
                },
            }),
        ),
        Claim::NotDue(due) => Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "This occurrence is not due yet", "reason": "not_due", "dueAt": due }),
        ),
        Claim::Conflict(holder, status) => {
            let error = match &holder {
                Value::String(h) if !h.is_empty() => format!("Task is checked out by {h}"),
                _ => format!("Task is {status}"),
            };
            Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": error, "reason": "conflict", "holder": holder, "status": status }),
            )
        }
    })
}

/// `POST /api/tasks/{id}/release` `{ actor?, force? }`: the holder gives the
/// claim back (anyone with `force`); nobody holding it is a no-op success.
pub(crate) async fn release(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = opt_body(&bytes)?;
    let actor = opt_bounded(&b, "actor", 200)?;
    let force = opt_bool(&b, "force")?;
    let scoped = scope_or_reply!(principal);
    let actor = actor
        .map(js_trim)
        .filter(|a| !a.is_empty())
        .map_or_else(|| format!("user:{}", scoped.0), str::to_owned);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    let claim = match s.release(&id, &actor, force == Some(true)).await {
        Ok(claim) => claim,
        Err(f) => return refused(f),
    };
    Ok(match claim {
        // The scope told the owner; releasing a task nobody holds
        // writes nothing and tells nobody.
        Claim::Ok(task) | Claim::Unheld(task) => Reply::ok(task),
        Claim::Conflict(holder, _) => {
            let shown = match &holder {
                Value::String(h) => h.clone(),
                _ => "null".into(),
            };
            Reply::status(
                StatusCode::CONFLICT,
                json!({ "error": format!("Task is checked out by {shown}"), "reason": "conflict", "holder": holder }),
            )
        }
        _ => not_found(),
    })
}

/// `POST /api/tasks/{id}/comments` `{ body }`: a comment by the user, filed
/// under the task's owner.
pub(crate) async fn comment(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let body = bounded(b.get("body"), 1, 10_000)?;
    let scoped = scope_or_reply!(principal);
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    let db = s.db;
    let Some(task) = s.find(&id).await.map_err(fail)? else {
        return Ok(not_found());
    };
    if let Err(f) = s.can("comment") {
        return refused(f);
    }
    // A personal comment is filed under the task's owner; in a space the
    // commenting member is its `user_id` (its author, D4).
    let filed = if s.space.is_some() {
        Some(s.user)
    } else {
        str_of(&task, "userId")
    };
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO task_comments AS c (task_id, user_id, author_kind, author_ref, body)
         VALUES ($1::uuid, $2::uuid, 'user', $3, $4) RETURNING {COMMENT_JSON}"
    )))
    .bind(str_of(&task, "id"))
    .bind(filed)
    .bind(scoped.0)
    .bind(body)
    .fetch_one(db)
    .await?;
    s.changed_row(&task).await;
    let row = rows(&[text])?.pop().unwrap_or(Value::Null);
    Ok(Reply::ok(row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_strings_use_inclusive_utf16_limits() {
        for (text, valid) in [("", false), ("x", true), ("😀", true), ("😀x", false)] {
            let value = json!(text);
            assert_eq!(bounded(Some(&value), 1, 2).is_ok(), valid, "{text:?}");
        }
        for value in [Value::Null, json!(1), json!([]), json!({}), json!(false)] {
            assert!(bounded(Some(&value), 0, 100).is_err());
        }
        assert!(bounded(None, 0, 100).is_err());
    }

    #[test]
    fn optional_body_and_fields_reject_wrong_types() {
        assert!(opt_body(&Bytes::new()).unwrap().is_empty());
        assert!(opt_body(&Bytes::from_static(b"{}")).unwrap().is_empty());
        for body in [b"null".as_slice(), b"[]", b"false", b"{"] {
            assert!(opt_body(&Bytes::copy_from_slice(body)).is_err());
        }
        let absent = Map::new();
        assert_eq!(opt_bool(&absent, "force").unwrap(), None);
        assert_eq!(opt_bounded(&absent, "actor", 200).unwrap(), None);
        for value in [Value::Null, json!("true"), json!(1), json!([])] {
            let mut fields = Map::new();
            fields.insert("force".into(), value);
            assert!(opt_bool(&fields, "force").is_err());
        }
        for flag in [true, false] {
            let mut fields = Map::new();
            fields.insert("force".into(), json!(flag));
            assert_eq!(opt_bool(&fields, "force").unwrap(), Some(flag));
        }
    }

    #[test]
    fn list_names_trim_javascript_whitespace_at_boundaries() {
        assert_eq!(list_name("\u{feff} Later \u{a0}"), "Later");
        assert_eq!(list_name(" \t\n"), "");
        assert_eq!(list_name(&"x".repeat(101)), "x".repeat(100));
        assert_eq!(list_name(&"😀".repeat(51)), "😀".repeat(50));
        assert_eq!(list_name("\u{200b}Later\u{200b}"), "\u{200b}Later\u{200b}");
    }
}
