//! `/api/tasks` (src/api/routes/tasks.ts) and `/api/me/work`
//! (src/api/routes/me-work.ts) reads in the personal scope: the list (all
//! active tasks plus a page of done ones, or one status a page at a time),
//! one task, its comments, the lists, and "my work". `TaskRepo` in its
//! personal scope (src/db/repositories/scoped.ts), `withState`, `withLeases`
//! and `withLinkedNotes` (src/core/tasks/note-links.ts) as SQL.
//!
//! Also My Day (`/my-day`, src/core/tasks/my-day.ts), the next-action view
//! (`?view=next`, next.ts and [`rank`]), the quick-add parse (`/parse`,
//! [`quick_add`]), and the device zone a `?tz=` (or a parse's `tz`) reports,
//! remembered on the user's preferences like Node's `noteZone`.
//!
//! The writes are dark ([`write`], [`upsert`]): served only when
//! `OCTIPUS_RUST_DARK_GROUPS` names `tasks` (joint cutover c9764a53), in a
//! space too ([`space`]). Node keeps the reads in a space and the writes
//! there that touch a note ([`node_scope`]), `?due=today`
//! (Node answers 500 there, a recorded Node bug awaiting its upstream
//! decision), `GET /role-agents`, and the hand-overs of [`to_node`] (among
//! them turning on the agent of a role that is not built in: plugins add
//! roles to Node's in-process registry).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{Method, StatusCode};
use serde_json::{Map, Value, json};
// Every dynamic SQL string below interpolates only constants of this module.
use sqlx::{AssertSqlSafe, PgPool};

use octipus_agent::prompt::BUILTIN_ROLES;

use super::knowledge::embedding_on;
use super::notes::{body_object, escapes_ok, opt_str, rows, utf16_len};
use super::notifications::{js_parse_int, query_map};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace, js_trim};

mod quick_add;
mod rank;

use rank::{Zone, note_zone, resolve_tz};
use space::SpaceScope;
pub(crate) use space::TouchesNote;

/// `Date.toISOString` of a timestamp column.
macro_rules! iso {
    ($col:literal) => {
        concat!(
            "to_char(",
            $col,
            " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')"
        )
    };
}

/// The `tasks` columns as Drizzle returns them (schema order), `sortOrder`
/// left to the caller: the row's own, or the viewer's (`withState`).
macro_rules! task_fields {
    ($sort:literal) => {
        concat!(
            "'id', t.id, 'userId', t.user_id, 'workspaceId', t.workspace_id, 'title', t.title, 'notes', t.notes,
            'status', t.status, 'priority', t.priority, 'category', t.category, 'parentId', t.parent_id,
            'blockedBy', t.blocked_by, 'estimate', t.estimate, 'assigneeKind', t.assignee_kind,
            'assigneeRef', t.assignee_ref, 'checkedOutBy', t.checked_out_by, 'checkedOutAt', ",
            iso!("t.checked_out_at"),
            ", 'checkoutRunId', t.checkout_run_id, 'dueAt', ",
            iso!("t.due_at"),
            ", 'remindAt', ",
            iso!("t.remind_at"),
            ", 'remindedAt', ",
            iso!("t.reminded_at"),
            ", 'completedAt', ",
            iso!("t.completed_at"),
            ", 'sortOrder', ",
            $sort,
            ", 'repeat', t.repeat, 'repeatNextId', t.repeat_next_id, 'source', t.source,
            'sourceRef', t.source_ref, 'createdAt', ",
            iso!("t.created_at"),
            ", 'updatedAt', ",
            iso!("t.updated_at")
        )
    };
}

pub mod tool;

/// A raw `tasks` row.
const ROW_JSON: &str = concat!(
    "json_build_object(",
    task_fields!("t.sort_order"),
    ")::text"
);

/// A row as the viewer `$1` sees it (`withState`: their own order), then
/// their star and My Day day ([`STATE_COLUMNS`]). Needs the join [`STATE`].
const VIEW_JSON: &str = concat!(
    "json_build_object(",
    task_fields!("coalesce(s.sort_order, t.sort_order)"),
    ")::text"
);

const STATE_COLUMNS: &str = "coalesce(s.important, false), s.my_day_on::text";

/// `leaseExpiresAt` (`withLeases`): `checked_out_at + TASK_CHECKOUT_TTL_MS`,
/// from the millisecond value Node's driver read.
const LEASE: &str = concat!(
    "CASE WHEN t.checked_out_at IS NULL THEN NULL ELSE to_char(",
    "(date_trunc('milliseconds', t.checked_out_at) + interval '1800000 milliseconds')",
    " AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') END"
);

const STATE: &str = "LEFT JOIN task_user_state s ON s.task_id = t.id AND s.user_id = $1::uuid";

/// `workspaceFilter`: `$2` is the request's workspace (none: personal rows only).
const IN_WORKSPACE: &str = "($2::uuid IS NULL OR t.workspace_id = $2::uuid OR t.workspace_id IS NULL)
    AND (t.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = t.workspace_id AND pw.kind = 'personal'))";

/// `TASK_STATUSES` and `TASK_ASSIGNEE_KINDS` (src/core/tasks/status.ts).
const STATUSES: [&str; 4] = ["open", "in_progress", "done", "archived"];
const ASSIGNEE_KINDS: [&str; 3] = ["user", "role", "node"];

/// `DONE_PAGE`, `DONE_PAGE_MAX`, `STATUS_PAGE`, `ACTIVE_LIST_MAX` of tasks.ts.
const DONE_PAGE: f64 = 50.0;
const DONE_PAGE_MAX: f64 = 500.0;
const STATUS_PAGE: f64 = 200.0;
const ACTIVE_LIST_MAX: i64 = 5000;
/// `ACTIVE_TASK_STATUSES`.
const ACTIVE: [&str; 2] = ["open", "in_progress"];

// ── hand-over ────────────────────────────────────────────────────────────

/// Whether Node answers this `/api/tasks…` request (`rest` follows the
/// prefix, `body` is the buffered body of a POST/PUT/PATCH); decided before
/// the pipeline. Escaped paths (Node decodes the id), query strings Node's
/// parser might read differently, repeated query keys (Node's schema sees an
/// array), and the reads named in the module comment go to Node. Of the dark
/// writes ([`write`], [`upsert`]): an escaped path; turning on the agent of
/// a role that is not built in (plugins add roles to Node's registry at run
/// time); and, while an embedding model is configured, a status change of a
/// to-do made from a note line (its tick saves the note, whose re-index
/// needs that model; [`note_lines`]).
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    query: Option<&str>,
    body: &[u8],
) -> bool {
    if method == Method::GET {
        return read_to_node(method, rest, query);
    }
    if rest.contains('%') {
        return true;
    }
    let json = || serde_json::from_slice::<Value>(body).ok();
    if method == Method::PUT && rest == "/role-agents" {
        return json().is_some_and(|b| {
            b.get("enabled") == Some(&Value::Bool(true))
                && b.get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| !BUILTIN_ROLES.contains(&r))
        });
    }
    let id = rest.strip_prefix('/').filter(|r| !r.contains('/'));
    method == Method::PATCH
        && id.is_some_and(|i| i != "lists")
        && json().is_some_and(|b| b.get("status").is_some())
        && line_todo(db, id.unwrap_or_default()).await
        && embedding_on(db).await.unwrap_or(true)
}

/// The reads of [`to_node`].
fn read_to_node(method: &Method, rest: &str, query: Option<&str>) -> bool {
    if method != Method::GET {
        return false;
    }
    if rest.contains('%') || rest == "/role-agents" {
        return true;
    }
    let Some(q) = query else { return false };
    if !escapes_ok(q) {
        return true;
    }
    let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
    let mut seen = HashSet::new();
    pairs
        .iter()
        .any(|(k, v)| !seen.insert(k.as_str()) || (rest.is_empty() && k == "due" && v == "today"))
}

/// Whether to-do `id` was made from a note line (an anchored link; by id
/// alone: the scope is checked after the hand-over); a failed read is
/// Node's to answer.
async fn line_todo(db: &PgPool, id: &str) -> bool {
    if !is_uuid(id) {
        return false;
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM task_note_links WHERE task_id = $1::uuid AND anchor IS NOT NULL)",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap_or(true)
}

/// A task request acting in a space that Node answers: a read (the
/// quick-add parse is one), and a write that needs a space note Rust cannot
/// write ([`TouchesNote`], put on the request by the hand-over): a link that
/// makes a new note, and the status of a to-do made from a note line while
/// the space's live notes are Node's (`space_notes` unset). The other
/// writes, note links included, are [`space`]'s.
pub(crate) async fn node_scope(
    native: &crate::pipeline::Native,
    method: &Method,
    path: &str,
    principal: &Principal,
    touches: Option<&TouchesNote>,
) -> bool {
    let Some(rest) = path
        .strip_prefix("/api/tasks")
        .filter(|r| r.is_empty() || r.starts_with('/'))
    else {
        return false;
    };
    if !matches!(principal.workspace, Some(Workspace::Shared { .. })) {
        return false;
    }
    if *method == Method::GET || rest == "/parse" {
        return true;
    }
    match touches {
        None => false,
        Some(TouchesNote::NewNote) => true,
        Some(TouchesNote::Status(id)) => {
            native.space_notes.get().is_none() && line_todo(&native.db, id).await
        }
    }
}

// ── helpers ──────────────────────────────────────────────────────────────

/// The personal scope `(user id, workspace id, admin)`, or the route's 401.
fn scope(p: &Principal) -> Result<(&str, Option<&str>, bool), Reply> {
    let Some(user) = &p.user else {
        return Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        ));
    };
    let ws = match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    Ok((&user.id, ws, user.is_admin))
}

macro_rules! scope_or_reply {
    ($p:expr) => {
        match scope(&$p) {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        }
    };
}

pub(crate) mod note_lines;
pub(crate) mod space;
mod upsert;
mod write;
pub(crate) use upsert::{create, link_note, role_agents, unlink_note, update};
pub(crate) use write::{
    checkout, comment, create_list, delete, delete_list, move_to_list, release, rename_list,
};

fn not_found() -> Reply {
    Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Task not found" }))
}

/// `boundedInt`: absent → `fallback`; `NaN` → `fallback`; else clamped.
fn bounded_int(value: Option<&String>, fallback: f64, min: f64, max: f64) -> f64 {
    match value.map(|v| js_parse_int(v)) {
        Some(Some(n)) => n.clamp(min, max),
        _ => fallback,
    }
}

/// A page bound as a SQL `bigint` (every value here is a clamped integer).
#[allow(clippy::cast_possible_truncation)]
fn as_i64(n: f64) -> i64 {
    n as i64
}

/// `^[0-9]+$` of the route schema.
fn digits(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
}

/// The list query as the route schema checks it.
fn check_list_query(q: &HashMap<String, String>) -> Result<(), Failure> {
    let bad = q
        .get("status")
        .is_some_and(|s| !STATUSES.contains(&s.as_str()))
        || q.get("assigneeKind")
            .is_some_and(|s| !ASSIGNEE_KINDS.contains(&s.as_str()))
        || q.get("assigneeRef").is_some_and(|s| utf16_len(s) > 200)
        || q.get("view").is_some_and(|s| s != "next")
        || q.get("tz").is_some_and(|s| utf16_len(s) > 64)
        || ["doneLimit", "doneOffset", "offset"]
            .iter()
            .any(|k| q.get(*k).is_some_and(|v| !digits(v)));
    if bad {
        Err(Failure::Validation("query".into()))
    } else {
        Ok(())
    }
}

/// `listFilters` of `TaskRepo` past the scope: `$3` status, `$4` statuses,
/// `$5` category (`''` = uncategorized), `$6` assignee kind, `$7` ref.
const FILTERS: &str =
    "($3::text IS NULL OR t.status = $3) AND ($4::text[] IS NULL OR t.status = ANY($4))
    AND ($5::text IS NULL OR ($5 = '' AND t.category IS NULL) OR t.category = $5)
    AND ($6::text IS NULL OR t.assignee_kind = $6) AND ($7::text IS NULL OR t.assignee_ref = $7)";

/// The filter values of the query (`category` trimmed; `''`/`none` = uncategorized).
#[derive(Default)]
struct Filter {
    category: Option<String>,
    assignee_kind: Option<String>,
    assignee_ref: Option<String>,
}

impl Filter {
    fn of(q: &HashMap<String, String>) -> Self {
        let category = q.get("category").map(|c| {
            let c = js_trim(c);
            if c.is_empty() || c.to_lowercase() == "none" {
                String::new()
            } else {
                c.to_owned()
            }
        });
        Self {
            category,
            assignee_kind: q.get("assigneeKind").filter(|s| !s.is_empty()).cloned(),
            assignee_ref: q.get("assigneeRef").filter(|s| !s.is_empty()).cloned(),
        }
    }
}

/// The statuses of a page: one, or a set.
#[derive(Clone, Copy)]
enum Statuses<'a> {
    One(&'a str),
    Any(&'a [&'a str]),
}

/// One `listOwn` page as viewed rows (`withState`), each with its lease end
/// when `lease` (`withLeases`); `my_day` keeps the caller's My Day of that date.
#[allow(clippy::too_many_arguments)]
async fn list_own(
    db: &PgPool,
    (user, ws): (&str, Option<&str>),
    f: &Filter,
    statuses: Statuses<'_>,
    my_day: Option<&str>,
    (limit, offset): (i64, i64),
    lease: bool,
) -> Result<Vec<Value>, Failure> {
    let (status, statuses) = match statuses {
        Statuses::One(s) => (Some(s), None),
        Statuses::Any(s) => (None, Some(s)),
    };
    let texts: Vec<Viewed> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {VIEW_JSON}, {STATE_COLUMNS}, {LEASE} FROM tasks t {STATE}
         WHERE t.user_id = $1::uuid AND {IN_WORKSPACE} AND {FILTERS}
           AND ($10::date IS NULL OR EXISTS (SELECT 1 FROM task_user_state d
                WHERE d.task_id = t.id AND d.user_id = $1::uuid AND d.my_day_on = $10::date))
         ORDER BY CASE t.status WHEN 'in_progress' THEN 0 WHEN 'open' THEN 1 WHEN 'done' THEN 2 WHEN 'archived' THEN 3 ELSE 4 END,
           CASE WHEN t.status NOT IN ('open', 'in_progress') THEN coalesce(t.completed_at, t.updated_at) END DESC NULLS LAST,
           t.priority DESC, t.due_at ASC, t.created_at DESC
         LIMIT $8 OFFSET $9"
    )))
    .bind(user)
    .bind(ws)
    .bind(status)
    .bind(statuses)
    .bind(&f.category)
    .bind(&f.assignee_kind)
    .bind(&f.assignee_ref)
    .bind(limit)
    .bind(offset)
    .bind(my_day)
    .fetch_all(db)
    .await?;
    viewed(texts, lease)
}

/// `countOwn` of the same filters.
async fn count_own(
    db: &PgPool,
    (user, ws): (&str, Option<&str>),
    f: &Filter,
    status: &str,
) -> Result<i64, Failure> {
    Ok(sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT count(*) FROM tasks t WHERE t.user_id = $1::uuid AND {IN_WORKSPACE} AND {FILTERS}"
    )))
    .bind(user)
    .bind(ws)
    .bind(status)
    .bind(None::<Vec<String>>)
    .bind(&f.category)
    .bind(&f.assignee_kind)
    .bind(&f.assignee_ref)
    .fetch_one(db)
    .await?)
}

/// A viewed row: the row, `important`, `myDayOn`, `leaseExpiresAt`.
type Viewed = (String, bool, Option<String>, Option<String>);

/// A [`Viewed`] row read by id, plus its owner.
type Found = (String, bool, Option<String>, Option<String>, String);

/// `withState` then `withLeases`: the members appended in Node's order.
fn viewed(texts: Vec<Viewed>, lease: bool) -> Result<Vec<Value>, Failure> {
    texts
        .into_iter()
        .map(|(json, important, my_day, lease_end)| {
            let mut row = rows(&[json])?.pop().unwrap_or(Value::Null);
            if let Value::Object(m) = &mut row {
                m.insert("important".into(), Value::Bool(important));
                m.insert("myDayOn".into(), my_day.map_or(Value::Null, Value::String));
                if lease {
                    m.insert(
                        "leaseExpiresAt".into(),
                        lease_end.map_or(Value::Null, Value::String),
                    );
                }
            }
            Ok(row)
        })
        .collect()
}

/// `withLinkedNotes`: each row's `linkedNotes`, the notes of its links the
/// viewer `$1` reaches in the workspace `$2` (`PersonalNoteRepo.getByIds`;
/// in a space `SpaceNoteRepo.getByIds`: the space's notes, a guest's those
/// of their folders), oldest link first.
async fn with_linked_notes(
    db: &PgPool,
    space: Option<&SpaceScope>,
    (user, ws): (&str, Option<&str>),
    tasks: &mut [Value],
) -> Result<(), Failure> {
    let reach = if space.is_some() {
        "n.workspace_id = $2::uuid AND ($4::text[] IS NULL OR EXISTS (SELECT 1 FROM unnest($4::text[]) f
           WHERE n.slug = f OR starts_with(n.slug, f || '/')))"
    } else {
        "n.user_id = $1::uuid
           AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))
           AND (n.workspace_id = $2::uuid OR n.workspace_id IS NULL) AND $4::text[] IS NULL"
    };
    let ids: Vec<&str> = tasks
        .iter()
        .filter_map(|t| t.get("id").and_then(Value::as_str))
        .collect();
    // ponytail: ties on the link's millisecond keep physical order, where
    // Node keeps its unordered read's order; order by key if that ever shows.
    let links: Vec<(String, String)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT l.task_id::text, json_build_object('id', n.id, 'title', n.title, 'slug', n.slug,
            'noteKind', n.note_kind, 'noteDate', n.note_date::text, 'archived', n.archived_at IS NOT NULL,
            'anchor', l.anchor)::text
         FROM task_note_links l JOIN notes n ON n.id = l.note_id
         WHERE l.task_id = ANY($3::uuid[]) AND {reach}
         ORDER BY date_trunc('milliseconds', l.created_at), l.ctid"
    )))
    .bind(user)
    .bind(ws)
    .bind(&ids)
    .bind(space.and_then(SpaceScope::folders))
    .fetch_all(db)
    .await?;
    let mut by_task: HashMap<String, Vec<Value>> = HashMap::new();
    for (task, note) in links {
        let note = rows(&[note])?.pop().unwrap_or(Value::Null);
        by_task.entry(task).or_default().push(note);
    }
    for t in tasks.iter_mut() {
        if let Value::Object(m) = t {
            let notes = m
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| by_task.remove(id))
                .unwrap_or_default();
            m.insert("linkedNotes".into(), Value::Array(notes));
        }
    }
    Ok(())
}

/// `withLeases`' `serverNow`: the database's clock.
async fn server_now(db: &PgPool) -> Result<String, Failure> {
    Ok(sqlx::query_scalar(concat!("SELECT ", iso!("now()")))
        .fetch_one(db)
        .await?)
}

/// `rows` sorted by `String.prototype.localeCompare` of `key(row)`, stably:
/// ICU's root collation in Postgres stands in for Node's ICU.
// ponytail: strings equal under ICU but different in bytes are ordered by
// bytes here and kept in order by Node; an ICU collator crate if that matters.
async fn locale_sorted<T>(
    db: &PgPool,
    rows: Vec<T>,
    key: impl Fn(&T) -> &str,
) -> Result<Vec<T>, Failure> {
    if rows.len() < 2 {
        return Ok(rows);
    }
    let names: Vec<&str> = rows.iter().map(&key).collect();
    let order: Vec<i64> = sqlx::query_scalar(
        "SELECT (u.ord - 1)::bigint FROM unnest($1::text[]) WITH ORDINALITY AS u(name, ord)
         ORDER BY u.name COLLATE \"und-x-icu\", u.ord",
    )
    .bind(&names)
    .fetch_all(db)
    .await?;
    let mut slots: Vec<Option<T>> = rows.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|i| {
            usize::try_from(i)
                .ok()
                .and_then(|i| slots.get_mut(i))
                .and_then(Option::take)
                .ok_or_else(|| Failure::internal("collation order out of range"))
        })
        .collect()
}

// ── GET /api/tasks ───────────────────────────────────────────────────────

/// `GET /api/tasks?status&category&assigneeKind&assigneeRef&limit&offset&doneLimit&doneOffset&view&tz`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    check_list_query(&q)?;
    let (user, ws, _) = scope_or_reply!(principal);
    let db = state.db()?;
    note_zone(db, user, q.get("tz").map(String::as_str)).await;
    if q.contains_key("view") {
        return next_view(db, (user, ws), &q).await;
    }
    let f = Filter::of(&q);
    let mut out = Map::new();
    let (mut tasks, tail) = if let Some(status) = q.get("status") {
        let limit = bounded_int(q.get("limit"), STATUS_PAGE, 1.0, DONE_PAGE_MAX);
        let offset = bounded_int(q.get("offset"), 0.0, 0.0, 9_007_199_254_740_991.0);
        let rows = list_own(
            db,
            (user, ws),
            &f,
            Statuses::One(status),
            None,
            (as_i64(limit), as_i64(offset)),
            true,
        )
        .await?;
        let total = count_own(db, (user, ws), &f, status).await?;
        #[allow(clippy::cast_precision_loss)]
        let more = offset + (rows.len() as f64) < total as f64;
        let page = json!({ "total": total, "offset": offset, "limit": limit, "hasMore": more });
        (rows, ("page", page))
    } else {
        let done_limit = bounded_int(q.get("doneLimit"), DONE_PAGE, 0.0, DONE_PAGE_MAX);
        let done_offset = bounded_int(q.get("doneOffset"), 0.0, 0.0, 9_007_199_254_740_991.0);
        let mut rows = list_own(
            db,
            (user, ws),
            &f,
            Statuses::Any(&ACTIVE),
            None,
            (ACTIVE_LIST_MAX, 0),
            true,
        )
        .await?;
        let done = if done_limit > 0.0 {
            list_own(
                db,
                (user, ws),
                &f,
                Statuses::One("done"),
                None,
                (as_i64(done_limit), as_i64(done_offset)),
                true,
            )
            .await?
        } else {
            vec![]
        };
        let total = count_own(db, (user, ws), &f, "done").await?;
        #[allow(clippy::cast_precision_loss)]
        let more = done_offset + (done.len() as f64) < total as f64;
        rows.extend(done);
        let summary =
            json!({ "total": total, "offset": done_offset, "limit": done_limit, "hasMore": more });
        (rows, ("done", summary))
    };
    let now = server_now(db).await?;
    with_linked_notes(db, None, (user, ws), &mut tasks).await?;
    out.insert("serverNow".into(), Value::String(now));
    out.insert("tasks".into(), Value::Array(tasks));
    out.insert(tail.0.into(), tail.1);
    Ok(Reply::ok(octipus_models::js::normalize(Value::Object(out))))
}

// ── ?view=next, /my-day, /parse ──────────────────────────────────────────

/// `nextActions` (next.ts) over the caller's active rows: `(rows, ranking)`,
/// the ranking's indices into `rows`. Rows carry their lease end when `lease`.
async fn next_actions(
    db: &PgPool,
    scope: (&str, Option<&str>),
    zone: Zone<'_>,
    now_ms: i64,
    lease: bool,
) -> Result<(Vec<Value>, Vec<rank::Ranked>, rank::Wall), Failure> {
    let rows = list_own(
        db,
        scope,
        &Filter::default(),
        Statuses::Any(&ACTIVE),
        None,
        (ACTIVE_LIST_MAX, 0),
        lease,
    )
    .await?;
    let (today, days) = zone.day_bounds(now_ms).await?;
    let ranked = rank::rank(&rows, now_ms, days);
    Ok((rows, ranked, today))
}

/// `ranked[i].task` with its bucket and reason appended.
fn with_rank(mut task: Value, bucket: &str, reason: &str) -> Value {
    if let Value::Object(m) = &mut task {
        m.insert("bucket".into(), Value::String(bucket.into()));
        m.insert("reason".into(), Value::String(reason.into()));
    }
    task
}

/// `GET /api/tasks?view=next[&category][&limit][&tz]`: the active tasks in
/// next-action order, each with `bucket` and `reason`, then its lease end
/// and linked notes; `category` filters after ranking (a blocker in another
/// list still blocks).
async fn next_view(
    db: &PgPool,
    scope: (&str, Option<&str>),
    q: &HashMap<String, String>,
) -> Result<Reply, Failure> {
    let limit = q
        .get("limit")
        .and_then(|v| js_parse_int(v))
        .filter(|n| *n != 0.0)
        .unwrap_or(200.0)
        .clamp(1.0, 200.0);
    let timezone = resolve_tz(db, scope.0, q.get("tz").map(String::as_str)).await?;
    let zone = Zone { db, tz: &timezone };
    let now = chrono::Utc::now().timestamp_millis();
    let (rows, ranked, _) = next_actions(db, scope, zone, now, true).await?;
    let category = q.get("category").map(|c| js_trim(c));
    let wanted = |t: &Value| {
        let own = t.get("category").and_then(Value::as_str);
        match category {
            None => true,
            Some(c) if c.is_empty() || c.to_lowercase() == "none" => own.is_none_or(str::is_empty),
            Some(c) => own == Some(c),
        }
    };
    let mut tasks: Vec<Value> = ranked
        .iter()
        .filter(|r| wanted(&rows[r.index]))
        .take(as_i64(limit).try_into().unwrap_or(200))
        .map(|r| {
            // `withLeases` runs after the rank is appended: the lease end goes last.
            let mut task = rows[r.index].clone();
            let lease = task
                .as_object_mut()
                .and_then(|m| m.shift_remove("leaseExpiresAt"))
                .unwrap_or(Value::Null);
            let mut task = with_rank(task, r.bucket, &r.reason);
            if let Value::Object(m) = &mut task {
                m.insert("leaseExpiresAt".into(), lease);
            }
            task
        })
        .collect();
    let server_now = server_now(db).await?;
    with_linked_notes(db, None, scope, &mut tasks).await?;
    Ok(Reply::ok(octipus_models::js::normalize(json!({
        "timezone": timezone, "serverNow": server_now, "tasks": tasks,
    }))))
}

/// `GET /api/tasks/my-day[?tz]` (`myDay`, my-day.ts): today's picks, active
/// and done, with their linked notes, and up to 12 suggestions: left in My
/// Day on an earlier day, then the ranking's pressing buckets.
pub(crate) async fn my_day(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    const SUGGESTED: [&str; 6] = ["doing", "overdue", "today", "high", "inbound", "upcoming"];
    let q = query_map(raw.as_deref());
    let tz = q.get("tz").map(String::as_str);
    if tz.is_some_and(|t| utf16_len(t) > 64) {
        return Err(Failure::Validation("query".into()));
    }
    let (user, ws, _) = scope_or_reply!(principal);
    let db = state.db()?;
    note_zone(db, user, tz).await;
    let timezone = resolve_tz(db, user, tz).await?;
    let zone = Zone { db, tz: &timezone };
    let now = chrono::Utc::now().timestamp_millis();
    let (active, ranked, today) = next_actions(db, (user, ws), zone, now, false).await?;
    let date = today.date.format("%Y-%m-%d").to_string();
    let mut picked = list_own(
        db,
        (user, ws),
        &Filter::default(),
        Statuses::Any(&["open", "in_progress", "done"]),
        Some(&date),
        (500, 0),
        false,
    )
    .await?;
    let str_of = |t: &Value, k: &str| t.get(k).and_then(Value::as_str).map(str::to_owned);
    let top_level = |t: &Value| str_of(t, "parentId").is_none_or(|p| p.is_empty());
    let yesterday = today.date.pred_opt();
    let mut earlier: Vec<(String, &Value)> = active
        .iter()
        .filter_map(|t| {
            let on = str_of(t, "myDayOn").filter(|on| !on.is_empty() && *on < date)?;
            top_level(t).then_some((on, t))
        })
        .collect();
    earlier.sort_by(|a, b| b.0.cmp(&a.0));
    let mut suggestions: Vec<Value> = vec![];
    let mut seen = HashSet::new();
    for (on, task) in earlier {
        let day = chrono::NaiveDate::parse_from_str(&on, "%Y-%m-%d").ok();
        let when = match day {
            Some(d) if Some(d) == yesterday => "yesterday".to_owned(),
            Some(d) => format!("on {}", quick_add::due_chip_label(d, today.date)),
            None => format!("on {on}"),
        };
        seen.insert(str_of(task, "id"));
        suggestions.push(with_rank(
            task.clone(),
            "earlier",
            &format!("in My Day {when}"),
        ));
    }
    for r in ranked.iter().take(200) {
        let task = &active[r.index];
        if SUGGESTED.contains(&r.bucket)
            && top_level(task)
            && str_of(task, "myDayOn").as_deref() != Some(date.as_str())
            && !seen.contains(&str_of(task, "id"))
        {
            suggestions.push(with_rank(task.clone(), r.bucket, &r.reason));
        }
    }
    suggestions.truncate(12);
    with_linked_notes(db, None, (user, ws), &mut picked).await?;
    Ok(Reply::ok(octipus_models::js::normalize(json!({
        "timezone": timezone, "date": date, "tasks": picked, "suggestions": suggestions,
    }))))
}

/// `POST /api/tasks/parse` `{ text, tz? }`: the capture line read by the
/// quick-add parser, the `dueAt` it would store (`quickAddDueAt`) and the zone.
pub(crate) async fn parse(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let text = match b.get("text") {
        Some(Value::String(s)) if (1..=500).contains(&utf16_len(s)) => s.as_str(),
        _ => return Err(Failure::Validation("body".into())),
    };
    let tz = opt_str(&b, "tz")?;
    if tz.is_some_and(|t| utf16_len(t) > 64) {
        return Err(Failure::Validation("body".into()));
    }
    let (user, ws, _) = scope_or_reply!(principal);
    let db = state.db()?;
    note_zone(db, user, tz).await;
    let timezone = resolve_tz(db, user, tz).await?;
    let mut parsed = quick_parse(db, None, (user, ws), text, &timezone).await?;
    if let Value::Object(m) = &mut parsed {
        m.insert("timezone".into(), Value::String(timezone.clone()));
    }
    Ok(Reply::ok(parsed))
}

/// `parseQuickAdd(text, { timezone, lists: categories() })` with the
/// `dueAt` it would store (`quickAddDueAt`).
async fn quick_parse(
    db: &PgPool,
    space: Option<&SpaceScope>,
    (user, ws): (&str, Option<&str>),
    text: &str,
    timezone: &str,
) -> Result<Value, Failure> {
    let lists: Vec<String> = list_rows(db, space, (user, ws))
        .await?
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let zone = Zone { db, tz: timezone };
    let walls = zone.walls(&[chrono::Utc::now().timestamp_millis()]).await?;
    let [today] = walls[..] else {
        return Err(Failure::internal("wall clock"));
    };
    let mut parsed = quick_add::parse(text, today.date, today.hour * 60 + today.minute, &lists)?;
    let due_at = due_at(zone, &parsed["due"]).await?;
    if let Value::Object(m) = &mut parsed {
        m.insert("dueAt".into(), due_at);
    }
    Ok(parsed)
}

/// `quickAddDueAt`: a bare date, or the instant of the date and time in the zone.
async fn due_at(zone: Zone<'_>, due: &Value) -> Result<Value, Failure> {
    let Some(date) = due.get("date").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let Some(time) = due.get("time").and_then(Value::as_str) else {
        return Ok(Value::String(date.to_owned()));
    };
    let day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map_err(|_| Failure::internal("quick-add date"))?;
    let (h, m) = time.split_once(':').unwrap_or_default();
    let naive = rank::utc_ms(day, h.parse().unwrap_or(0), m.parse().unwrap_or(0));
    let at = zone.instants(&[naive]).await?;
    let iso = at
        .first()
        .and_then(|ms| chrono::DateTime::from_timestamp_millis(*ms))
        .ok_or_else(|| Failure::internal("quick-add instant"))?
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    Ok(Value::String(iso))
}

// ── GET /api/tasks/{id}, /api/tasks/{id}/comments ────────────────────────

/// `findById` in the personal scope: an admin's by-id reach drops the owner,
/// never the workspace rule. The owner's id rides along.
async fn find(
    db: &PgPool,
    (user, ws, admin): (&str, Option<&str>, bool),
    id: &str,
) -> Result<Option<(Value, String)>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let row: Option<Found> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {VIEW_JSON}, {STATE_COLUMNS}, NULL::text, t.user_id::text FROM tasks t {STATE}
         WHERE t.id = $3::uuid AND ($4 OR t.user_id = $1::uuid) AND {IN_WORKSPACE} LIMIT 1"
    )))
    .bind(user)
    .bind(ws)
    .bind(id)
    .bind(admin)
    .fetch_optional(db)
    .await?;
    row.map(|(json, important, my_day, lease, owner)| {
        let row = viewed(vec![(json, important, my_day, lease)], false)?.pop();
        Ok((row.unwrap_or(Value::Null), owner))
    })
    .transpose()
}

/// `GET /api/tasks/{id}`.
pub(crate) async fn one(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let (user, ws, admin) = scope_or_reply!(principal);
    let db = state.db()?;
    let Some((task, _)) = find(db, (user, ws, admin), &id).await? else {
        return Ok(not_found());
    };
    let mut one = [task];
    with_linked_notes(db, None, (user, ws), &mut one).await?;
    let [task] = one;
    Ok(Reply::ok(task))
}

/// `GET /api/tasks/{id}/comments`: the newest 200, oldest first.
pub(crate) async fn comments(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    const LIMIT: usize = 200;
    let (user, ws, admin) = scope_or_reply!(principal);
    let db = state.db()?;
    let Some((task, owner)) = find(db, (user, ws, admin), &id).await? else {
        return Ok(not_found());
    };
    let texts: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT json_build_object('id', c.id, 'taskId', c.task_id, 'userId', c.user_id,
            'authorKind', c.author_kind, 'authorRef', c.author_ref, 'body', c.body, 'createdAt', ",
        iso!("c.created_at"),
        ")::text FROM task_comments c WHERE c.task_id = $1::uuid AND c.user_id = $2::uuid
         ORDER BY c.created_at DESC, c.id DESC LIMIT 201"
    ))
    .bind(task.get("id").and_then(Value::as_str))
    .bind(&owner)
    .fetch_all(db)
    .await?;
    let mut newest = rows(&texts)?;
    let truncated = newest.len() > LIMIT;
    newest.truncate(LIMIT);
    newest.reverse();
    Ok(Reply::ok(
        json!({ "comments": newest, "truncated": truncated }),
    ))
}

// ── GET /api/tasks/lists ─────────────────────────────────────────────────

/// `GET /api/tasks/lists`: every category on a task that is not archived and
/// every made list without a to-do, with the open top-level count, sorted.
pub(crate) async fn lists(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let (user, ws, _) = scope_or_reply!(principal);
    let lists: Vec<Value> = list_rows(state.db()?, None, (user, ws))
        .await?
        .into_iter()
        .map(|(name, open)| json!({ "name": name, "open": open }))
        .collect();
    Ok(Reply::ok(json!({ "lists": lists })))
}

/// `TaskRepo.lists()`: `(name, open top-level count)`, sorted; in a space
/// its lists (a guest's: the categories of their rooms' tasks alone).
async fn list_rows(
    db: &PgPool,
    space: Option<&SpaceScope>,
    (user, ws): (&str, Option<&str>),
) -> Result<Vec<(String, i64)>, Failure> {
    let personal = format!("t.user_id = $1::uuid AND {IN_WORKSPACE}");
    let (rows, made) = match space {
        Some(s) => (s.rows("t"), s.lists("t")),
        None => (personal.clone(), personal),
    };
    let categories: Vec<(String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT t.category, count(*) FILTER (WHERE t.status IN ('open', 'in_progress') AND t.parent_id IS NULL)
         FROM tasks t WHERE {rows} AND t.category IS NOT NULL AND t.status <> 'archived'
         GROUP BY t.category"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    let made: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT t.name FROM task_lists t WHERE {made}"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    let mut out = categories;
    for name in made {
        let lower = name.to_lowercase();
        if !out.iter().any(|(k, _)| k.to_lowercase() == lower) {
            out.push((name, 0));
        }
    }
    locale_sorted(db, out, |(name, _)| name.as_str()).await
}

// ── GET /api/me/work ─────────────────────────────────────────────────────

/// `GET /api/me/work` (`myWork`, src/core/tasks/team.ts): the caller's open
/// tasks assigned to them across their spaces and personal workspaces,
/// grouped by workspace, personal groups first, then by name.
pub(crate) async fn my_work(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &principal.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    let db = state.db()?;
    let places: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT w.id::text, w.name, true FROM workspace_members m JOIN workspaces w ON w.id = m.workspace_id
         WHERE m.user_id = $1::uuid AND w.kind = 'shared' AND w.archived_at IS NULL AND m.role <> 'guest'
         UNION ALL
         SELECT w.id::text, w.name, false FROM workspaces w WHERE w.user_id = $1::uuid AND w.kind = 'personal'",
    )
    .bind(&user.id)
    .fetch_all(db)
    .await?;
    let spaces: Vec<&str> = places
        .iter()
        .filter(|p| p.2)
        .map(|p| p.0.as_str())
        .collect();
    let personal: Vec<&str> = places
        .iter()
        .filter(|p| !p.2)
        .map(|p| p.0.as_str())
        .collect();
    let texts: Vec<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {ROW_JSON}, t.workspace_id::text FROM tasks t
         WHERE t.assignee_kind = 'user' AND t.assignee_ref = $1 AND t.status IN ('open', 'in_progress')
           AND (t.workspace_id = ANY($2::uuid[])
             OR (t.user_id = $1::uuid AND (t.workspace_id IS NULL OR t.workspace_id = ANY($3::uuid[]))))
         ORDER BY t.priority DESC, t.due_at ASC NULLS LAST, t.created_at
         LIMIT 500"
    )))
    .bind(&user.id)
    .bind(&spaces)
    .bind(&personal)
    .fetch_all(db)
    .await?;
    let names: HashMap<&str, &str> = places
        .iter()
        .map(|p| (p.0.as_str(), p.1.as_str()))
        .collect();
    // (workspace id, name, shared, tasks) in first-seen order.
    let mut groups: Vec<(Option<String>, String, bool, Vec<Value>)> = vec![];
    for (json, ws) in texts {
        let row = rows(&[json])?.pop().unwrap_or(Value::Null);
        if let Some(g) = groups.iter_mut().find(|g| g.0 == ws) {
            g.3.push(row);
            continue;
        }
        let (name, shared) = match ws.as_deref() {
            None => ("Personal".to_owned(), false),
            Some(id) => (
                names.get(id).copied().unwrap_or("Workspace").to_owned(),
                spaces.contains(&id),
            ),
        };
        groups.push((ws, name, shared, vec![row]));
    }
    let (shared, own): (Vec<_>, Vec<_>) = groups.into_iter().partition(|g| g.2);
    let mut sorted = locale_sorted(db, own, |g| g.1.as_str()).await?;
    sorted.extend(locale_sorted(db, shared, |g| g.1.as_str()).await?);
    let groups: Vec<Value> = sorted
        .into_iter()
        .map(|(ws, name, shared, tasks)| {
            json!({
                "workspaceId": ws,
                "name": name,
                "kind": if shared { "shared" } else { "personal" },
                "tasks": tasks,
            })
        })
        .collect();
    Ok(Reply::ok(json!({ "groups": groups })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_due_today_role_agents_and_odd_queries_go_to_node() {
        let get = Method::GET;
        for (rest, q) in [
            ("/role-agents", None),
            ("", Some("due=today")),
            ("", Some("status=open&status=done")),
            ("/my-day", Some("tz=UTC&tz=Europe/Berlin")),
            ("/%61bc", None),
            ("", Some("category=%zz")),
        ] {
            assert!(read_to_node(&get, rest, q), "{rest}?{q:?}");
        }
        for (rest, q) in [
            ("", None),
            ("", Some("tz=")),
            ("", Some("tz=UTC")),
            ("", Some("view=next")),
            ("", Some("view=bogus")),
            ("", Some("view=next&category=Work&limit=3&tz=Europe/Berlin")),
            ("/my-day", None),
            ("/my-day", Some("tz=UTC")),
            ("", Some("due=tomorrow")),
            ("", Some("status=open&limit=2")),
            ("/lists", None),
            ("/3f3f3f3f-3f3f-4f3f-8f3f-3f3f3f3f3f3f", Some("tz=UTC")),
        ] {
            assert!(!read_to_node(&get, rest, q), "{rest}?{q:?}");
        }
        assert!(!read_to_node(&Method::POST, "/my-day", None));
    }

    #[test]
    fn list_query_schema() {
        let q = |s: &str| query_map(Some(s));
        assert!(check_list_query(&q("status=open&assigneeKind=user&doneLimit=0")).is_ok());
        for bad in [
            "status=bogus",
            "assigneeKind=team",
            "view=later",
            "doneLimit=-1",
            "offset=1.5",
            "doneOffset=",
        ] {
            assert!(check_list_query(&q(bad)).is_err(), "{bad}");
        }
        assert!(check_list_query(&q(&format!("assigneeRef={}", "r".repeat(200)))).is_ok());
        assert!(check_list_query(&q(&format!("assigneeRef={}", "r".repeat(201)))).is_err());
    }

    #[test]
    fn bounded_int_is_parse_int_clamped() {
        let v = |s: &str| Some(s.to_owned());
        assert!((bounded_int(None, 200.0, 1.0, 500.0) - 200.0).abs() < f64::EPSILON);
        assert!((bounded_int(v("abc").as_ref(), 200.0, 1.0, 500.0) - 200.0).abs() < f64::EPSILON);
        assert!((bounded_int(v("0").as_ref(), 200.0, 1.0, 500.0) - 1.0).abs() < f64::EPSILON);
        assert!((bounded_int(v("9999").as_ref(), 200.0, 1.0, 500.0) - 500.0).abs() < f64::EPSILON);
        assert!((bounded_int(v("7x").as_ref(), 200.0, 1.0, 500.0) - 7.0).abs() < f64::EPSILON);
    }

    #[test]
    fn category_filter_trims_and_reads_none_as_uncategorized() {
        let f = |s: &str| Filter::of(&query_map(Some(s))).category;
        assert_eq!(f("category=%20Work%20"), Some("Work".into()));
        assert_eq!(f("category=NONE"), Some(String::new()));
        assert_eq!(f("category="), Some(String::new()));
        assert_eq!(f("status=open"), None);
    }
}
