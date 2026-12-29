//! Dark `/api/tasks` writes of plan item 3j-3b-8b (src/api/routes/tasks.ts),
//! served only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `tasks`, like the
//! writes of [`super::write`]:
//!
//! - `POST /` (a capture line read by the quick-add parser, a link to a
//!   note or a note line made with it, the creator's star, My Day and order),
//! - `PATCH /{id}` (fields, status with `completedAt`, the series moving on
//!   or taken back, the caller's personal layer, audit `complete`/`update`),
//! - `POST /{id}/notes` and `DELETE /{id}/notes/{noteId}` (`linkNote` /
//!   `unlinkNote` of core/tasks/note-links.ts, `newNoteFor` through the
//!   native `NoteService.save`),
//! - `PUT /role-agents` (`disableRoleHeartbeatHook`; turning a built-in
//!   role's agent on: `ensureRoleHeartbeatHook`, the pipeline template and
//!   `activateHeartbeatService`).
//!
//! Every write is told on the hub as Node's `TaskRepo` tells it
//! (`tasks.changed { taskId }` to the owner, a personal-layer change to the
//! caller): the repository writes of [`super::tool::Scope`] publish.
//!
//! `POST /` and `PATCH /{id}` run in a space too, in its scope
//! ([`super::space`]): its rows, the role's `can()`, a member as assignee,
//! `task.changed` to its subscribers and `notifyAssigned`.
//!
//! In a space the note links are the space's (`sameScope`), after the
//! role's `can('write')`; a link that makes a new note saves it in the
//! space ([`notes_write::create_in_space`]).

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::Utc;
use octipus_models::content::Content;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::rank::note_zone;
use super::tool::{
    Fail, Scope, assignee_patch, changed_fields, completion_patch, id_list, normalize_category,
    normalize_estimate,
};
use super::write::{audit, bounded, by_id, invalid, opt_bool, opt_bounded, refused, str_of};
use super::{STATUSES, not_found, quick_parse, scope, with_linked_notes};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, js_trim};
use crate::routes::notes::body_object;
use crate::routes::notes_write::{self, Refused, SaveInput};
use crate::routes::spaces::{self, Refusal};

use super::space::SpaceScope;

// ── schema helpers (TypeBox: a failure is 422) ───────────────────────────

/// `t.Optional(t.String({ minLength, maxLength }))`.
fn opt_text<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    b.get(key).map(|v| bounded(Some(v), min, max)).transpose()
}

/// `t.Optional(t.Union([t.String({ maxLength }), t.Null()]))`: absent,
/// null, or the string.
#[allow(clippy::option_option)]
fn opt_nullable<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<Option<&'a str>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        v @ Some(_) => Ok(Some(Some(bounded(v, 0, max)?))),
    }
}

/// `Number.isInteger` of a JSON number.
fn integer(v: &Value) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)]
    v.as_i64()
        .or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
}

/// `t.Optional(t.Integer({ minimum, maximum }))`.
fn opt_int(b: &Map<String, Value>, key: &str, min: i64, max: i64) -> Result<Option<i64>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(v) => match integer(v) {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(invalid()),
        },
    }
}

/// `t.Optional(t.Number())`.
fn opt_number(b: &Map<String, Value>, key: &str) -> Result<Option<f64>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(v) => v.as_f64().map(Some).ok_or_else(invalid),
    }
}

/// `t.Optional(t.Boolean())` or, with `nullable`, `t.Union([t.Boolean(), t.Null()])`:
/// absent, null, or the flag.
#[allow(clippy::option_option)]
fn opt_flag(b: &Map<String, Value>, key: &str) -> Result<Option<Option<bool>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::Bool(v)) => Ok(Some(Some(*v))),
        Some(_) => Err(invalid()),
    }
}

/// `ASSIGNEE_KIND` (or null with `nullable`).
fn check_kind(b: &Map<String, Value>, nullable: bool) -> Result<(), Failure> {
    match b.get("assigneeKind") {
        None => Ok(()),
        Some(Value::Null) if nullable => Ok(()),
        Some(Value::String(k)) if super::ASSIGNEE_KINDS.contains(&k.as_str()) => Ok(()),
        Some(_) => Err(invalid()),
    }
}

/// `t.Array(t.String(), { maxItems: 100 })` (or null with `nullable`).
fn check_ids(b: &Map<String, Value>, nullable: bool) -> Result<(), Failure> {
    match b.get("blockedBy") {
        None => Ok(()),
        Some(Value::Null) if nullable => Ok(()),
        Some(Value::Array(a)) if a.len() <= 100 && a.iter().all(Value::is_string) => Ok(()),
        Some(_) => Err(invalid()),
    }
}

/// `REPEAT`: null, a string of at most 20, or `{ unit, interval?, weekdays? }`.
fn check_repeat(b: &Map<String, Value>) -> Result<(), Failure> {
    let ok = match b.get("repeat") {
        None | Some(Value::Null) => true,
        Some(v @ Value::String(_)) => bounded(Some(v), 0, 20).is_ok(),
        Some(Value::Object(r)) => {
            bounded(r.get("unit"), 0, 10).is_ok()
                && r.get("interval").is_none_or(|i| integer(i).is_some())
                && match r.get("weekdays") {
                    None | Some(Value::Null) => true,
                    Some(Value::Array(d)) => d.len() <= 7 && d.iter().all(|x| integer(x).is_some()),
                    Some(_) => false,
                }
        }
        Some(_) => false,
    };
    if ok { Ok(()) } else { Err(invalid()) }
}

/// `t.String({ format: 'uuid' })`.
// ponytail: TypeBox's format also takes a `urn:uuid:` prefix; no client sends one.
fn check_uuid(v: Option<&str>) -> Result<(), Failure> {
    if v.is_none_or(is_uuid) {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// `TODO_ANCHOR`: `^[a-z0-9]{6,16}$`.
fn anchor_ok(a: &str) -> bool {
    (6..=16).contains(&a.len())
        && a.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

// ── what a route throws ──────────────────────────────────────────────────

/// A thrown error of a write: a message (400), or a `NoteLinkError`.
enum Thrown {
    Fail(Fail),
    Link(&'static str, &'static str),
}

impl From<Fail> for Thrown {
    fn from(f: Fail) -> Self {
        Self::Fail(f)
    }
}

impl From<sqlx::Error> for Thrown {
    fn from(e: sqlx::Error) -> Self {
        Self::Fail(e.into())
    }
}

impl From<Failure> for Thrown {
    fn from(e: Failure) -> Self {
        Self::Fail(e.into())
    }
}

/// `noteLinkError`: `not_found` 404, `invalid` 400, else 409, `{ error, code }`.
fn link_reply(code: &str, message: &str) -> Reply {
    let status = match code {
        "not_found" => StatusCode::NOT_FOUND,
        "invalid" => StatusCode::BAD_REQUEST,
        _ => StatusCode::CONFLICT,
    };
    Reply::status(status, json!({ "error": message, "code": code }))
}

/// The route's catch: a link refusal keeps its status, a `SpaceError` its
/// own (rethrown to the error handler), anything else is a 400.
fn caught(t: Thrown) -> Reply {
    match t {
        Thrown::Link(code, message) => link_reply(code, message),
        Thrown::Fail(Fail::Space(code, message)) => {
            spaces::done(Err(Refusal::Space(code, message)))
                .unwrap_or_else(|_| Reply::status(StatusCode::INTERNAL_SERVER_ERROR, json!({})))
        }
        Thrown::Fail(f) => Reply::status(StatusCode::BAD_REQUEST, json!({ "error": f.message() })),
    }
}

const NOTE_NOT_FOUND: Thrown = Thrown::Link("not_found", "Note not found");
const TASK_NOT_FOUND: Thrown = Thrown::Link("not_found", "Task not found");
const ANCHOR_TAKEN: Thrown = Thrown::Link(
    "anchor_taken",
    "That line of the note is already another to-do",
);

// ── note links (core/tasks/note-links.ts) ────────────────────────────────

/// `repos.notes.getById` in the caller's scope: personally their own notes
/// (the workspace rule), in a space the space's (a guest's, those in their
/// folders). Whether `note` is reached.
async fn note_in_reach(s: &Scope<'_>, note: &str) -> Result<bool, Thrown> {
    if !is_uuid(note) {
        return Ok(false);
    }
    if let Some(space) = s.space {
        return Ok(sqlx::query_scalar::<_, bool>(
            "SELECT TRUE FROM notes n WHERE n.id = $1::uuid AND n.workspace_id = $2::uuid
               AND ($3::text[] IS NULL OR EXISTS (SELECT 1 FROM unnest($3::text[]) f
                 WHERE n.slug = f OR starts_with(n.slug, f || '/')))",
        )
        .bind(note)
        .bind(&space.id)
        .bind(space.folders())
        .fetch_optional(s.db)
        .await?
        .is_some());
    }
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT TRUE FROM notes n WHERE n.id = $3::uuid AND n.user_id = $1::uuid
           AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))
           AND ($2::uuid IS NULL OR n.workspace_id = $2::uuid OR n.workspace_id IS NULL)",
    )
    .bind(s.user)
    .bind(s.ws)
    .bind(note)
    .fetch_optional(s.db)
    .await?
    .is_some())
}

/// `checkNewNoteLink`: the note reached, its line not another to-do's.
async fn check_new_link(s: &Scope<'_>, note: &str, anchor: Option<&str>) -> Result<(), Thrown> {
    can_write(s)?;
    if !note_in_reach(s, note).await? {
        return Err(NOTE_NOT_FOUND);
    }
    if let Some(a) = anchor {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_note_links WHERE note_id = $1::uuid AND anchor = $2)",
        )
        .bind(note)
        .bind(a)
        .fetch_one(s.db)
        .await?;
        if taken {
            return Err(ANCHOR_TAKEN);
        }
    }
    Ok(())
}

/// `putLink`: the link (idempotent), its anchor as stored.
async fn put_link(
    db: &PgPool,
    (task, note, anchor, by): (&str, &str, Option<&str>, &str),
) -> Result<Option<String>, Thrown> {
    // A lost update race (anchor set meanwhile) goes round again, as Node recurses.
    loop {
        if let Some(a) = anchor {
            let holder: Option<String> = sqlx::query_scalar(
                "SELECT task_id::text FROM task_note_links WHERE note_id = $1::uuid AND anchor = $2 LIMIT 1",
            )
            .bind(note)
            .bind(a)
            .fetch_optional(db)
            .await?;
            if holder.is_some_and(|h| h != task) {
                return Err(ANCHOR_TAKEN);
            }
        }
        let inserted: Option<Option<String>> = sqlx::query_scalar(
            "INSERT INTO task_note_links (task_id, note_id, anchor, created_by)
             VALUES ($1::uuid, $2::uuid, $3, $4::uuid) ON CONFLICT DO NOTHING RETURNING anchor",
        )
        .bind(task)
        .bind(note)
        .bind(anchor)
        .bind(by)
        .fetch_optional(db)
        .await?;
        if let Some(stored) = inserted {
            return Ok(stored);
        }
        let existing: Option<Option<String>> = sqlx::query_scalar(
            "SELECT anchor FROM task_note_links WHERE task_id = $1::uuid AND note_id = $2::uuid LIMIT 1",
        )
        .bind(task)
        .bind(note)
        .fetch_optional(db)
        .await?;
        // The insert lost to the note's anchor index (a concurrent make of the same line).
        let Some(existing) = existing else {
            return Err(ANCHOR_TAKEN);
        };
        if anchor.is_none() || existing.as_deref() == anchor {
            return Ok(existing);
        }
        if existing.is_some() {
            return Err(Thrown::Link(
                "other_anchor",
                "This to-do is already made from another line of that note",
            ));
        }
        let updated: Option<Option<String>> = sqlx::query_scalar(
            "UPDATE task_note_links SET anchor = $3
              WHERE task_id = $1::uuid AND note_id = $2::uuid AND anchor IS NULL RETURNING anchor",
        )
        .bind(task)
        .bind(note)
        .bind(anchor)
        .fetch_optional(db)
        .await?;
        if let Some(stored) = updated {
            return Ok(stored);
        }
    }
}

/// `repos.can('write')`: a space's role and archive (personally, always).
fn can_write(s: &Scope<'_>) -> Result<(), Fail> {
    s.space.map_or(Ok(()), |space| space.can("write"))
}

/// `linkNote`: both ends reached and the caller's own (in a space, both the
/// space's: the reach says so); the note as the to-do shows it (`LinkedNote`).
async fn link(
    s: &Scope<'_>,
    task: &str,
    note: &str,
    anchor: Option<&str>,
) -> Result<Value, Thrown> {
    let found = s.find(task).await?;
    let reached = note_in_reach(s, note).await?;
    let Some(task) = found else {
        return Err(TASK_NOT_FOUND);
    };
    // `sameScope`: personally both ends are the caller's (an admin's by-id
    // reach to someone else's to-do links nothing).
    if !reached || (s.space.is_none() && str_of(&task, "userId") != Some(s.user)) {
        return Err(NOTE_NOT_FOUND);
    }
    let task_id = str_of(&task, "id").unwrap_or_default();
    let stored = put_link(s.db, (task_id, note, anchor, s.user)).await?;
    let text: String = sqlx::query_scalar(
        "SELECT json_build_object('id', n.id, 'title', n.title, 'slug', n.slug, 'noteKind', n.note_kind,
            'noteDate', n.note_date::text, 'archived', n.archived_at IS NOT NULL, 'anchor', $2::text)::text
           FROM notes n WHERE n.id = $1::uuid",
    )
    .bind(note)
    .bind(stored)
    .fetch_one(s.db)
    .await?;
    Ok(serde_json::from_str(&text).map_err(|e| Fail::Db(e.to_string()))?)
}

/// `newNoteFor`: a note for a to-do, `title` its first line, at the slug of
/// the title (or, when a note holds that one, the title with a short suffix).
async fn new_note_for(db: &PgPool, s: &Scope<'_>, title: &str) -> Result<String, Failure> {
    let body = format!("{title}\n\n");
    for attempt in 0..3 {
        let slug = if attempt == 0 {
            title.to_owned()
        } else {
            format!("{title} {}", suffix())
        };
        let saved = if let Some(space) = s.space {
            notes_write::create_in_space(
                db,
                (&space.id, s.user),
                &slug,
                title,
                &body,
                (&[], &Map::new()),
                // The title the user typed.
                Content::unprotected(),
            )
            .await?
        } else {
            notes_write::save(
                db,
                notes_write::Scope {
                    user: s.user,
                    ws: s.ws,
                },
                SaveInput {
                    slug: Some(&slug),
                    title,
                    body: Some(&body),
                    create_only: true,
                    defer_index: true,
                    carries: Content::unprotected(),
                    ..SaveInput::default()
                },
            )
            .await?
            .map(|saved| str_of(&saved.note, "id").unwrap_or_default().to_owned())
        };
        match saved {
            Ok(id) if !id.is_empty() => return Ok(id),
            Ok(_) => return Err(Failure::internal("saved note without id")),
            Err(Refused::Exists { .. }) => {}
            Err(_) => return Err(Failure::internal("Could not save the note for the to-do")),
        }
    }
    Err(Failure::internal("Could not find a free name for the note"))
}

/// `Math.random().toString(36).slice(2, 6)`: four base-36 characters.
fn suffix() -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    (0..4)
        .map(|_| {
            let c = char::from_digit(n % 36, 36).unwrap_or('0');
            n /= 36;
            c
        })
        .collect()
}

// ── POST /api/tasks ──────────────────────────────────────────────────────

/// The checked body of `POST /api/tasks`.
struct NewTask<'a> {
    title: Option<&'a str>,
    quick: Option<&'a str>,
    priority: Option<i64>,
    important: Option<bool>,
    sort: Option<f64>,
    my_day: Option<bool>,
    note: Option<&'a str>,
    anchor: Option<&'a str>,
    b: &'a Map<String, Value>,
}

fn new_task(b: &Map<String, Value>) -> Result<NewTask<'_>, Failure> {
    let title = opt_text(b, "title", 1, 500)?;
    let quick = opt_text(b, "quick", 1, 500)?;
    opt_bounded(b, "notes", 10_000)?;
    let priority = opt_int(b, "priority", 0, 3)?;
    opt_bounded(b, "category", 100)?;
    let important = opt_bool(b, "important")?;
    let sort = opt_number(b, "sortOrder")?;
    let my_day = opt_bool(b, "myDay")?;
    check_repeat(b)?;
    opt_bounded(b, "dueAt", usize::MAX)?;
    opt_bounded(b, "remindAt", usize::MAX)?;
    opt_bounded(b, "estimate", 40)?;
    opt_bounded(b, "parentId", usize::MAX)?;
    check_ids(b, false)?;
    check_kind(b, false)?;
    opt_bounded(b, "assigneeRef", 200)?;
    opt_bounded(b, "tz", 64)?;
    let note = opt_bounded(b, "noteId", usize::MAX)?;
    check_uuid(note)?;
    let anchor = opt_bounded(b, "noteAnchor", usize::MAX)?;
    if anchor.is_some_and(|a| !anchor_ok(a)) {
        return Err(invalid());
    }
    Ok(NewTask {
        title,
        quick,
        priority,
        important,
        sort,
        my_day,
        note,
        anchor,
        b,
    })
}

/// `POST /api/tasks`: a to-do in the caller's scope.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let input = new_task(&b)?;
    let tz = opt_bounded(&b, "tz", 64)?;
    let scoped = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), tz)?;
    note_zone(s.db, s.user, tz).await;
    Ok(match create_task(&s, &input).await {
        Ok(reply) => reply,
        Err(t) => caught(t),
    })
}

// One route body, kept in Node's order (its thrown messages come in that order).
#[allow(clippy::too_many_lines)]
async fn create_task(s: &Scope<'_>, input: &NewTask<'_>) -> Result<Reply, Thrown> {
    create_value(s, input).await.map(Reply::ok)
}

// One route body, kept in Node's order (its thrown messages come in that order).
#[allow(clippy::too_many_lines)]
async fn create_value(s: &Scope<'_>, input: &NewTask<'_>) -> Result<Value, Thrown> {
    let b = input.b;
    let quick = match input.quick {
        Some(text) => {
            let timezone = super::rank::resolve_tz(s.db, s.user, s.tz).await?;
            Some(quick_parse(s.db, s.space, (s.user, s.ws), text, &timezone).await?)
        }
        None => None,
    };
    let q = |k: &str| {
        quick
            .as_ref()
            .and_then(|p| p.get(k))
            .filter(|v| !v.is_null())
    };
    let title = js_trim(
        input
            .title
            .or_else(|| q("title").and_then(Value::as_str))
            .unwrap_or(""),
    );
    if title.is_empty() {
        return Err(Fail::msg("title or quick is required").into());
    }
    // `body.dueAt ?? quick?.dueAt ?? null`, parsed when truthy.
    let due = b
        .get("dueAt")
        .or_else(|| q("dueAt"))
        .and_then(Value::as_str);
    let mut values = Map::new();
    values.insert("title".into(), json!(title));
    values.insert(
        "notes".into(),
        b.get("notes").cloned().unwrap_or(Value::Null),
    );
    values.insert(
        "priority".into(),
        json!(
            input
                .priority
                .or_else(|| q("priority").and_then(Value::as_i64))
                .unwrap_or(0)
        ),
    );
    values.insert(
        "category".into(),
        normalize_category(b.get("category").or_else(|| q("category"))),
    );
    let rule = b
        .get("repeat")
        .or_else(|| q("repeat"))
        .cloned()
        .unwrap_or(Value::Null);
    values.insert("repeat".into(), s.repeat_rule(&rule).await?);
    values.insert(
        "dueAt".into(),
        match due.filter(|d| !d.is_empty()) {
            Some(d) => s.task_date(d, "dueAt").await?,
            None => Value::Null,
        },
    );
    values.insert(
        "remindAt".into(),
        match b
            .get("remindAt")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
        {
            Some(d) => s.task_date(d, "remindAt").await?,
            None => Value::Null,
        },
    );
    values.insert("estimate".into(), normalize_estimate(b.get("estimate")));
    // `body.parentId || null`: untrimmed.
    values.insert(
        "parentId".into(),
        b.get("parentId")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map_or(Value::Null, |p| json!(p)),
    );
    values.insert("blockedBy".into(), json!(id_list(b.get("blockedBy"))));
    assignee_patch(b.get("assigneeKind"), b.get("assigneeRef"), &mut values)?;
    values.insert("source".into(), json!("user"));
    if input.anchor.is_some() && input.note.is_none() {
        return Err(Fail::msg("noteAnchor needs noteId").into());
    }
    if let Some(note) = input.note {
        check_new_link(s, note, input.anchor).await?;
    }
    let change = changed_fields(&values, None);
    let task = s.create(values).await?;
    let id = str_of(&task, "id").unwrap_or_default().to_owned();
    if let Some(note) = input.note
        && let Err(refused) = link(s, &id, note, input.anchor).await
    {
        // Lost a race for that line: the to-do is taken back as if never made.
        discard_new(s, &id).await?;
        return Err(refused);
    }
    let change: Vec<&str> = change.iter().map(String::as_str).collect();
    audit(s.db, s.user, &task, "create", &change).await;
    // The creator's own layer: star, My Day, position.
    let important = input
        .important
        .or_else(|| q("important").and_then(Value::as_bool))
        .filter(|i| *i);
    let today = if input.my_day == Some(true) {
        Some(s.my_day_date().await?)
    } else {
        None
    };
    let sort = input.sort.map(Some);
    let view = if important.is_some() || today.is_some() || sort.is_some() {
        s.set_personal(&id, important, today.as_deref().map(Some), sort)
            .await?
    } else {
        s.with_state(vec![task]).await?.pop()
    };
    Ok(match view {
        Some(v) => with_notes(s, v).await?,
        None => Value::Null,
    })
}

/// `/todo <text>` (src/core/commands/todo.ts): the capture line read by the
/// quick-add parser and filed in the user's own list, as `POST /api/tasks`
/// with `quick`. The reply names the title and what the parser understood.
///
/// # Errors
/// The message the command shows after `Error executing /todo:`.
pub(crate) async fn quick_todo(
    state: &Arc<AppState>,
    user: &str,
    workspace: Option<&str>,
    text: &str,
) -> Result<String, String> {
    let db = state.db().map_err(|e| e.to_string())?;
    let space = None;
    let gateway = state.gateway();
    let s = Scope {
        db,
        user,
        ws: workspace,
        admin: false,
        tz: None,
        hub: gateway.map(|g| g.hub().as_ref()),
        space,
        gateway: None,
    };
    let timezone = super::rank::resolve_tz(db, user, None)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let parsed = quick_parse(db, None, (user, workspace), text, &timezone)
        .await
        .map_err(|e| format!("{e:?}"))?;
    let body = Map::new();
    let input = NewTask {
        title: None,
        quick: Some(text),
        priority: None,
        important: None,
        sort: None,
        my_day: None,
        note: None,
        anchor: None,
        b: &body,
    };
    let task = create_value(&s, &input).await.map_err(|t| match t {
        Thrown::Fail(f) => f.message(),
        Thrown::Link(_, m) => m.to_owned(),
    })?;
    Ok(format!(
        "Added to-do **{}**{}.",
        str_of(&task, "title").unwrap_or_default(),
        todo_details(&parsed)
    ))
}

/// `todoDetails`: " — due Tue, Nov 24, 15:00 · high priority · #personal · weekly", or nothing.
fn todo_details(parsed: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(date) = parsed["due"]["date"].as_str()
        && let Ok(day) = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
    {
        let mut when = day.format("%a, %b %-d").to_string();
        if let Some(time) = parsed["due"]["time"].as_str() {
            when = format!("{when}, {time}");
        }
        parts.push(format!("due {when}"));
    }
    match parsed["priority"].as_i64() {
        Some(1) => parts.push("low priority".into()),
        Some(2) => parts.push("medium priority".into()),
        Some(3) => parts.push("high priority".into()),
        _ => {}
    }
    if parsed["important"] == true {
        parts.push("important".into());
    }
    if let Some(c) = parsed["category"].as_str().filter(|c| !c.is_empty()) {
        parts.push(format!("#{c}"));
    }
    if let Some(r) = repeat_label(&parsed["repeat"]) {
        parts.push(r);
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" — {}", parts.join(" · "))
    }
}

/// `repeatLabel(rule).toLowerCase()`.
fn repeat_label(rule: &Value) -> Option<String> {
    const SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let unit = rule.get("unit").and_then(Value::as_str)?;
    let n = rule.get("interval").and_then(Value::as_i64).unwrap_or(1);
    let days: Vec<i64> = rule
        .get("weekdays")
        .and_then(Value::as_array)
        .map(|d| d.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let every = if n == 1 {
        format!("Every {unit}")
    } else {
        format!("Every {n} {unit}s")
    };
    let label = if unit == "week" && n == 1 && days == [1, 2, 3, 4, 5] {
        "Weekdays".to_owned()
    } else if unit == "week" && !days.is_empty() {
        let names: Vec<&str> = days
            .iter()
            .filter_map(|d| usize::try_from(*d).ok().and_then(|d| SHORT.get(d).copied()))
            .collect();
        format!(
            "{} on {}",
            if n == 1 { "Weekly" } else { every.as_str() },
            names.join(", ")
        )
    } else if n == 1 {
        match unit {
            "day" => "Daily".into(),
            "week" => "Weekly".into(),
            "month" => "Monthly".into(),
            _ => "Yearly".into(),
        }
    } else {
        every
    };
    Some(label.to_lowercase())
}

/// `discardNew`: the to-do this call made, removed plainly (no series, no
/// wakeups), its owner told.
async fn discard_new(s: &Scope<'_>, id: &str) -> Result<(), Thrown> {
    let gone: Option<(String, String)> = sqlx::query_as(
        "DELETE FROM tasks WHERE id = $1::uuid AND user_id = $2::uuid RETURNING id::text, user_id::text",
    )
    .bind(id)
    .bind(s.user)
    .fetch_optional(s.db)
    .await?;
    if let Some((id, user)) = gone {
        s.changed(&user, &id);
    }
    Ok(())
}

/// `oneWithNotes`: the row with the notes it links to that the reader opens.
async fn with_notes(s: &Scope<'_>, row: Value) -> Result<Value, Thrown> {
    let mut one = [row];
    with_linked_notes(s.db, s.space, (s.user, s.ws), &mut one).await?;
    let [row] = one;
    Ok(row)
}

// ── PATCH /api/tasks/{id} ────────────────────────────────────────────────

fn check_patch(b: &Map<String, Value>) -> Result<(), Failure> {
    opt_text(b, "title", 1, 500)?;
    opt_nullable(b, "notes", 10_000)?;
    opt_bounded(b, "status", usize::MAX)?;
    opt_int(b, "priority", 0, 3)?;
    opt_nullable(b, "category", 100)?;
    opt_bool(b, "important")?;
    opt_number(b, "sortOrder")?;
    opt_flag(b, "myDay")?;
    check_repeat(b)?;
    opt_nullable(b, "dueAt", usize::MAX)?;
    opt_nullable(b, "remindAt", usize::MAX)?;
    opt_nullable(b, "estimate", 40)?;
    opt_nullable(b, "parentId", usize::MAX)?;
    check_ids(b, true)?;
    check_kind(b, true)?;
    opt_nullable(b, "assigneeRef", 200)?;
    opt_bounded(b, "tz", 64)?;
    Ok(())
}

/// `PATCH /api/tasks/{id}`: the user is the boss here, a write goes through
/// a checkout (and open, done or archived ends it).
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    check_patch(&b)?;
    let tz = opt_bounded(&b, "tz", 64)?;
    let scoped = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), tz)?;
    let Some(existing) = s.find(&id).await.map_err(fail)? else {
        return Ok(not_found());
    };
    if let Some(status) = b.get("status").and_then(Value::as_str)
        && !STATUSES.contains(&status)
    {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Invalid status \"{status}\"") }),
        ));
    }
    note_zone(s.db, s.user, tz).await;
    Ok(match update_task(&s, &id, &b, &existing).await {
        Ok(Some(reply)) => reply,
        Ok(None) => not_found(),
        Err(t) => caught(t),
    })
}

async fn update_task(
    s: &Scope<'_>,
    id: &str,
    b: &Map<String, Value>,
    existing: &Value,
) -> Result<Option<Reply>, Thrown> {
    // The caller's own layer is theirs alone; the task's fields need write access.
    let important = b.get("important").and_then(Value::as_bool);
    let sort = b.get("sortOrder").and_then(Value::as_f64).map(Some);
    let my_day = match b.get("myDay") {
        None => None,
        Some(Value::Bool(true)) => Some(Some(s.my_day_date().await?)),
        Some(_) => Some(None),
    };
    let personal = important.is_some() || sort.is_some() || my_day.is_some();
    // Node's key order: the audit's `change` lists them so.
    let mut patch = Map::new();
    for k in ["title", "notes", "status", "priority"] {
        if let Some(v) = b.get(k) {
            patch.insert(k.into(), v.clone());
        }
    }
    if b.contains_key("category") {
        patch.insert("category".into(), normalize_category(b.get("category")));
    }
    if let Some(rule) = b.get("repeat") {
        patch.insert("repeat".into(), s.repeat_rule(rule).await?);
    }
    for (k, field) in [("dueAt", "dueAt"), ("remindAt", "remindAt")] {
        if let Some(v) = b.get(k) {
            let at = match v.as_str().filter(|d| !d.is_empty()) {
                Some(d) => s.task_date(d, field).await?,
                None => Value::Null,
            };
            patch.insert(k.into(), at);
        }
    }
    if b.contains_key("estimate") {
        patch.insert("estimate".into(), normalize_estimate(b.get("estimate")));
    }
    if let Some(p) = b.get("parentId") {
        let p = p.as_str().filter(|p| !p.is_empty());
        patch.insert("parentId".into(), p.map_or(Value::Null, |p| json!(p)));
    }
    if b.contains_key("blockedBy") {
        patch.insert("blockedBy".into(), json!(id_list(b.get("blockedBy"))));
    }
    assignee_patch(b.get("assigneeKind"), b.get("assigneeRef"), &mut patch)?;
    let status = b.get("status").and_then(Value::as_str);
    completion_patch(status, !existing["completedAt"].is_null(), &mut patch);
    let fields_given = !patch.is_empty() || !personal;
    let updated = if fields_given {
        match s.update(id, patch.clone(), None).await? {
            Some(row) => row,
            None => return Ok(None),
        }
    } else {
        existing.clone()
    };
    let change = if fields_given {
        changed_fields(&patch, Some(existing))
    } else {
        vec![]
    };
    if !change.is_empty() {
        let op = if status == Some("done") && str_of(existing, "status") != Some("done") {
            "complete"
        } else {
            "update"
        };
        let change: Vec<&str> = change.iter().map(String::as_str).collect();
        audit(s.db, s.user, &updated, op, &change).await;
    }
    let row = if personal {
        let viewed = s
            .set_personal(id, important, my_day.as_ref().map(Option::as_deref), sort)
            .await?;
        match viewed {
            // `{ ...viewed, ...updated, important, myDayOn, sortOrder }`.
            Some(v) => {
                let mut out = updated;
                for k in ["important", "myDayOn", "sortOrder"] {
                    out[k] = v.get(k).cloned().unwrap_or(Value::Null);
                }
                out
            }
            None => updated,
        }
    } else {
        s.with_state(vec![updated])
            .await?
            .pop()
            .unwrap_or(Value::Null)
    };
    Ok(Some(Reply::ok(with_notes(s, row).await?)))
}

/// A thrown repository error outside the route's catch: Node's 500.
fn fail(f: Fail) -> Failure {
    Failure::internal(f.message())
}

// ── note links ───────────────────────────────────────────────────────────

/// `POST /api/tasks/{id}/notes` `{ noteId }` or `{ title }`: link an
/// existing note, or a new one made for the to-do.
pub(crate) async fn link_note(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let note = opt_bounded(&b, "noteId", usize::MAX)?;
    check_uuid(note)?;
    let title = opt_text(&b, "title", 1, 200)?;
    let scoped = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    // `!body.noteId === !body.title`.
    if note.is_some_and(|n| !n.is_empty()) == title.is_some_and(|t| !t.is_empty()) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Give noteId or title" }),
        ));
    }
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    if let Err(f) = can_write(&s) {
        return refused(f);
    }
    let note_id = match (note, title) {
        (_, Some(title)) => {
            if s.find(&id).await.map_err(fail)?.is_none() {
                return Ok(link_reply("not_found", "Task not found"));
            }
            new_note_for(s.db, &s, js_trim(title)).await?
        }
        (Some(n), None) => n.to_owned(),
        (None, None) => String::new(),
    };
    match link(&s, &id, &note_id, None).await {
        Ok(note) => Ok(Reply::ok(json!({ "note": note }))),
        Err(Thrown::Link(code, message)) => Ok(link_reply(code, message)),
        Err(Thrown::Fail(f)) => Err(fail(f)),
    }
}

/// `DELETE /api/tasks/{id}/notes/{noteId}`: the note and its line stay.
pub(crate) async fn unlink_note(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((id, note)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    if !is_uuid(&note) {
        return Err(Failure::Validation("params".into()));
    }
    let scoped = match scope(&principal) {
        Ok(s) => s,
        Err(reply) => return Ok(reply),
    };
    let space = SpaceScope::of(&state, &principal).await?;
    let s = by_id(&state, scoped, space.as_ref(), None)?;
    if let Err(f) = can_write(&s) {
        return refused(f);
    }
    let gone = match s.find(&id).await.map_err(fail)? {
        Some(task) => {
            sqlx::query(
                "DELETE FROM task_note_links WHERE task_id = $1::uuid AND note_id = $2::uuid",
            )
            .bind(str_of(&task, "id"))
            .bind(&note)
            .execute(s.db)
            .await?
            .rows_affected()
                > 0
        }
        None => false,
    };
    Ok(if gone {
        Reply::ok(json!({ "unlinked": true }))
    } else {
        Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Link not found" }))
    })
}

// ── PUT /api/tasks/role-agents ───────────────────────────────────────────

/// `ROLE_NAME`: `^[a-z][a-z0-9_-]{0,63}$`.
fn role_name(r: &str) -> bool {
    let b = r.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
}

/// `scopesSatisfy(user.scopes, required)`.
fn scoped(user: &crate::pipeline::User, required: &str) -> bool {
    user.scopes.is_empty()
        || user
            .scopes
            .iter()
            .any(|g| g == "api:admin" || g == required)
}

/// `PUT /api/tasks/role-agents` `{ role, enabled, pipelineTemplate? }`: on
/// creates or re-enables the role's one heartbeat hook
/// (`ensureRoleHeartbeatHook`), off disables every hook of the role
/// (`disableRoleHeartbeatHook`). Node reloads its hook cache after an on;
/// a heartbeat hook is read fresh from its table when the tick fires, so a
/// row written here runs the same. A role must be in the role registry
/// (`ROLE_CONFIGS`: built in, or an operator role that loaded).
pub(crate) async fn role_agents(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let role = bounded(b.get("role"), 1, 64)?;
    let Some(enabled) = opt_bool(&b, "enabled")? else {
        return Err(invalid());
    };
    let template_ref = opt_nullable(&b, "pipelineTemplate", 200)?;
    let Some(user) = &principal.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    if !scoped(user, "api:write") {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Write scope required to change role heartbeat settings" }),
        ));
    }
    if !role_name(role) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Invalid role \"{role}\"") }),
        ));
    }
    let db = state.db()?;
    if !enabled {
        if let Err(err) = disable_role_hook(db, &user.id, role).await {
            tracing::error!(%err, user_id = user.id, role, enabled, "tasks: role agent toggle failed");
            return Ok(toggle_failed());
        }
        return Ok(Reply::ok(json!({ "role": role, "enabled": false })));
    }
    let registry = match super::super::roles::registry(db).await {
        Ok(registry) => registry,
        Err(err) => {
            tracing::error!(%err, user_id = user.id, role, "tasks: role registry lookup failed");
            return Ok(toggle_failed());
        }
    };
    if !registry
        .iter()
        .any(|entry| entry.loaded() && entry.role == role)
    {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Unknown role \"{role}\"") }),
        ));
    }
    // `Some(None)`: the agent works its tasks itself; `None`: left as it is.
    let template = match template_ref {
        None => None,
        Some(None | Some("")) => Some(None),
        Some(Some(wanted)) => match resolve_template(db, &user.id, wanted).await? {
            Ok(id) => Some(Some(id)),
            Err(error) => {
                return Ok(Reply::status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": error }),
                ));
            }
        },
    };
    let turned_on = async {
        let hook = ensure_role_hook(db, &user.id, role).await?;
        if let Some(t) = &template {
            set_role_template(db, &user.id, role, t.as_deref()).await?;
        }
        activate_heartbeat(&state, user).await?;
        Ok::<_, Failure>(hook)
    }
    .await;
    let hook = match turned_on {
        Ok(hook) => hook,
        Err(err) => {
            tracing::error!(%err, user_id = user.id, role, enabled, "tasks: role agent toggle failed");
            return Ok(toggle_failed());
        }
    };
    let mut out = json!({ "role": role, "enabled": true, "hookId": hook });
    if let Some(t) = template {
        out["pipelineTemplate"] = t.map_or(Value::Null, Value::from);
    }
    Ok(Reply::ok(out))
}

fn toggle_failed() -> Reply {
    Reply::status(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "Could not update the role agent" }),
    )
}

/// `resolveRoleTemplate(user, ref)`: the first of `listRecipes(user)` with
/// that id or (case-insensitive, trimmed) name, refused when it needs a
/// parameter no one can fill in for a role agent. `Ok(Err(text))`: the 400.
pub(crate) async fn resolve_template(
    db: &PgPool,
    user: &str,
    wanted: &str,
) -> Result<Result<String, String>, Failure> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id::text, name, parameters::text FROM pipeline_templates
          WHERE user_id = $1::uuid OR is_preset = true OR user_id IS NULL",
    )
    .bind(user)
    .fetch_all(db)
    .await?;
    let name = js_trim(wanted).to_lowercase();
    let Some((id, title, params)) = rows
        .into_iter()
        .find(|(id, n, _)| id == wanted || n.to_lowercase() == name)
    else {
        return Ok(Err(format!("Unknown pipeline template \"{wanted}\"")));
    };
    let params = params.and_then(|p| serde_json::from_str::<Value>(&p).ok());
    let missing: Vec<String> = params
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| {
            p.get("requirement").and_then(Value::as_str) != Some("optional")
                && p.get("default").is_none()
        })
        .map(|p| {
            format!(
                "\"{}\"",
                p.get("key").and_then(Value::as_str).unwrap_or("undefined")
            )
        })
        .collect();
    if !missing.is_empty() {
        return Ok(Err(format!(
            "Pipeline template \"{title}\" needs {} filled in, which no one can do for a role agent",
            missing.join(", ")
        )));
    }
    Ok(Ok(id))
}

/// `ensureRoleHeartbeatHook`: an enabled row of the role wins (the oldest,
/// if several), else the oldest is re-enabled and due now; none: a new
/// enabled hook due now. The hook id.
async fn ensure_role_hook(db: &PgPool, user: &str, role: &str) -> Result<String, Failure> {
    // Node's one `new Date()` for both columns.
    let now = Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let existing: Option<(String, bool)> = sqlx::query_as(
        "SELECT id::text, is_enabled FROM hooks
          WHERE trigger = 'heartbeat' AND user_id = $1::uuid AND trigger_config->>'role' = $2
          ORDER BY is_enabled DESC, created_at ASC, id ASC LIMIT 1",
    )
    .bind(user)
    .bind(role)
    .fetch_optional(db)
    .await?;
    if let Some((id, enabled)) = existing {
        if !enabled {
            sqlx::query(
                "UPDATE hooks SET is_enabled = true, next_run_at = $2::timestamptz, updated_at = $2::timestamptz WHERE id = $1::uuid",
            )
            .bind(&id)
            .bind(&now)
            .execute(db)
            .await?;
        }
        return Ok(id);
    }
    Ok(sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, description, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ($1::uuid, $3, $4, 'heartbeat', jsonb_build_object('role', $2::text), 'spawn_agent',
                 '{\"orchestrated\": false, \"agentPrompt\": \"\"}'::jsonb, true, $5::timestamptz)
         RETURNING id::text",
    )
    .bind(user)
    .bind(role)
    .bind(format!("Heartbeat ({role})"))
    .bind(format!(
        "The {role} agent: wakes on the heartbeat, checks out ready tasks assigned to the {role} role and works them."
    ))
    .bind(now)
    .fetch_one(db)
    .await?)
}

/// `setRolePipelineTemplate`: merged into every heartbeat hook of the role.
async fn set_role_template(
    db: &PgPool,
    user: &str,
    role: &str,
    template: Option<&str>,
) -> Result<(), Failure> {
    sqlx::query(
        "UPDATE hooks SET trigger_config = CASE WHEN $3::text IS NULL THEN trigger_config - 'pipelineTemplate'
               ELSE trigger_config || jsonb_build_object('pipelineTemplate', $3::text) END,
             updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE user_id = $1::uuid AND trigger = 'heartbeat' AND trigger_config->>'role' = $2",
    )
    .bind(user)
    .bind(role)
    .bind(template)
    .execute(db)
    .await?;
    Ok(())
}

/// `activateHeartbeatService`: an admin with the admin scope turning a role
/// agent on switches the server's heartbeat on (`settings:changed` reaches
/// Node's heartbeat switch).
async fn activate_heartbeat(state: &AppState, user: &crate::pipeline::User) -> Result<(), Failure> {
    if !user.is_admin || !scoped(user, "api:admin") {
        return Ok(());
    }
    let c = crate::routes::settings::ctx(state).await?;
    // The to-do is saved either way; a switch the policy file locks stays.
    if crate::pipeline::settings::truthy(&c.get("heartbeat.enabled").await?)
        || crate::policy::current()
            .refusal("heartbeat.enabled")
            .is_some()
    {
        return Ok(());
    }
    c.set("heartbeat.enabled", Value::Bool(true), &user.id)
        .await?
        .map_err(Failure::Internal)
}

/// `disableRoleHeartbeatHook`: a disabled hook is written when there is
/// none (so the inherited per-user heartbeat no longer covers the role),
/// then every hook of the role is off.
async fn disable_role_hook(db: &PgPool, user: &str, role: &str) -> Result<(), sqlx::Error> {
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM hooks WHERE user_id = $1::uuid AND trigger = 'heartbeat' AND trigger_config->>'role' = $2)",
    )
    .bind(user)
    .bind(role)
    .fetch_one(db)
    .await?;
    if !any {
        sqlx::query(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled)
             VALUES ($1::uuid, $3, 'heartbeat', jsonb_build_object('role', $2::text), 'spawn_agent', '{\"agentPrompt\": \"\"}'::jsonb, false)",
        )
        .bind(user)
        .bind(role)
        .bind(format!("Heartbeat ({role})"))
        .execute(db)
        .await?;
    }
    sqlx::query(
        "UPDATE hooks SET is_enabled = false, updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE trigger = 'heartbeat' AND user_id = $1::uuid AND trigger_config->>'role' = $2",
    )
    .bind(user)
    .bind(role)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_create_schema_checks_anchor_boundaries_and_note_ids() {
        let note = "d3d3d3d3-d3d3-4d3d-8d3d-d3d3d3d3d3d3";
        for anchor in ["abc123".to_owned(), "a".repeat(16)] {
            let value = json!({"title": "line", "noteId": note, "noteAnchor": anchor});
            let parsed = new_task(value.as_object().unwrap()).unwrap();
            assert_eq!(parsed.note, Some(note));
            assert_eq!(parsed.anchor, Some(anchor.as_str()));
        }
        for anchor in [
            json!("abc12"),
            json!("a".repeat(17)),
            json!("ABC123"),
            json!("abc12é"),
            json!("abc123\n"),
            json!(123_456),
        ] {
            let value = json!({"title": "line", "noteId": note, "noteAnchor": anchor});
            assert!(new_task(value.as_object().unwrap()).is_err(), "{value}");
        }
        for note in [json!("not-a-uuid"), json!(""), json!(42)] {
            let value = json!({"title": "line", "noteId": note, "noteAnchor": "abc123"});
            assert!(new_task(value.as_object().unwrap()).is_err(), "{value}");
        }
    }

    #[test]
    fn patch_schema_distinguishes_clearing_fields_from_invalid_nulls() {
        // Clearing these fields is part of the PATCH contract; omission is also valid.
        for value in [
            json!({}),
            json!({ "title": "x", "priority": 0, "blockedBy": [] }),
            json!({ "title": "x".repeat(500), "priority": 3 }),
            json!({
                "notes": null, "category": null, "myDay": null, "repeat": null,
                "dueAt": null, "remindAt": null, "estimate": null, "parentId": null,
                "blockedBy": null, "assigneeKind": null, "assigneeRef": null
            }),
        ] {
            assert!(check_patch(value.as_object().unwrap()).is_ok(), "{value}");
        }
        for value in [
            json!({ "title": null }),
            json!({ "title": "" }),
            json!({ "title": "x".repeat(501) }),
            json!({ "important": null }),
            json!({ "priority": null }),
            json!({ "sortOrder": null }),
            json!({ "myDay": "false" }),
            json!({ "blockedBy": [null] }),
            json!({ "priority": -1 }),
            json!({ "priority": 4 }),
        ] {
            assert!(check_patch(value.as_object().unwrap()).is_err(), "{value}");
        }
    }

    #[test]
    fn schema_pieces_follow_typebox() {
        assert!(anchor_ok("abc123") && anchor_ok(&"a".repeat(16)));
        assert!(
            !anchor_ok("AB")
                && !anchor_ok("abc12")
                && !anchor_ok(&"a".repeat(17))
                && !anchor_ok("abc-12")
        );
        assert!(
            role_name("coding") && role_name("a") && role_name(&format!("a{}", "-".repeat(63)))
        );
        assert!(
            !role_name("")
                && !role_name("Coding")
                && !role_name("1x")
                && !role_name(&"a".repeat(65))
        );
        let body = |v: Value| v.as_object().cloned().unwrap_or_default();
        assert_eq!(
            opt_int(&body(json!({ "priority": 1.0 })), "priority", 0, 3).ok(),
            Some(Some(1))
        );
        for p in [json!(1.5), json!(4), json!(-1), json!("1"), Value::Null] {
            assert!(opt_int(&body(json!({ "priority": p })), "priority", 0, 3).is_err());
        }
        for r in [
            json!(null),
            json!("daily"),
            json!({ "unit": "week", "weekdays": [1, 2] }),
            json!({ "unit": "day", "interval": 2, "x": 1 }),
        ] {
            assert!(check_repeat(&body(json!({ "repeat": r }))).is_ok());
        }
        for r in [
            json!("x".repeat(21)),
            json!({ "unit": 1 }),
            json!({ "unit": "day", "interval": 1.5 }),
            json!([1]),
            json!({ "unit": "week", "weekdays": [1, 2, 3, 4, 5, 6, 0, 1] }),
        ] {
            assert!(check_repeat(&body(json!({ "repeat": r }))).is_err());
        }
        assert!(check_kind(&body(json!({ "assigneeKind": null })), true).is_ok());
        assert!(check_kind(&body(json!({ "assigneeKind": null })), false).is_err());
        assert!(check_kind(&body(json!({ "assigneeKind": "team" })), true).is_err());
        assert!(check_ids(&body(json!({ "blockedBy": vec!["a"; 101] })), false).is_err());
        assert!(check_ids(&body(json!({ "blockedBy": [1] })), false).is_err());
        assert_eq!(suffix().len(), 4);
    }

    #[test]
    fn todo_reply_details_follow_node() {
        let parsed = json!({
            "due": { "date": "2026-11-24", "time": "15:00" }, "priority": 3,
            "important": true, "category": "personal",
            "repeat": { "unit": "week", "interval": 1, "weekdays": [1, 2, 3, 4, 5] },
        });
        assert_eq!(
            super::todo_details(&parsed),
            " — due Tue, Nov 24, 15:00 · high priority · important · #personal · weekdays"
        );
        assert_eq!(super::todo_details(&json!({})), "");
    }
}
