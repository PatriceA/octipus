//! `/api/notes` (src/api/routes/notes.ts) in the personal scope: the reads
//! (list, property query, `[[` index, tag counts, daily lookup), the pin
//! toggle, and the space-only routes' 404. `PersonalNoteRepo` and
//! `NoteRepository` (src/db/repositories/note-repository.ts) as SQL. The
//! writes and the single-note reads are in [`super::notes_write`].
//!
//! Behind the dark switch (`OCTIPUS_RUST_DARK_GROUPS=notes`, 3j-3b-8c):
//! merge, revision restore and proposal accept/reject, which in the personal
//! scope are the same 404 as the other space-only routes.
//!
//! Node keeps (consistency audit, rust-port-consistency.md §4): every request
//! acting in a space ([`node_scope`]: the live Yjs `DocHub` serves space
//! notes), the to-dos route (task writes publish `tasks.changed`, 3j), and
//! the requests [`to_node`] lists.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use octipus_models::js;
use regex::Regex;
use serde_json::{Map, Value, json};
// Every dynamic SQL string below interpolates only constants of this module.
use sqlx::{AssertSqlSafe, PgPool};

use super::notifications::{js_parse_int, query_map};
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace, js_trim};

/// One `notes` row as Drizzle returns it, `JSON.stringify`-ready (schema
/// field order, `date` as text, timestamps as `Date.toISOString`).
pub(crate) const ROW_JSON: &str = r#"json_build_object(
    'id', n.id, 'userId', n.user_id, 'workspaceId', n.workspace_id, 'slug', n.slug, 'title', n.title,
    'body', n.body, 'bodySha256', n.body_sha256, 'frontmatter', n.frontmatter, 'tags', n.tags,
    'noteKind', n.note_kind, 'noteDate', n.note_date::text, 'createdByAgentId', n.created_by_agent_id,
    'pinned', n.pinned,
    'archivedAt', to_char(n.archived_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'createdAt', to_char(n.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(n.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

macro_rules! owner_sql {
    () => {
        "n.user_id = $1::uuid
    AND (n.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = n.workspace_id AND pw.kind = 'personal'))"
    };
}

/// `owner(scope)` of a personal scope: `$1` user id, any personal workspace
/// (the repository's update, unarchive and delete).
pub(crate) const OWNER: &str = owner_sql!();

/// `owner(scope)` + `inWorkspace` of a personal scope: `$1` user id, `$2`
/// the request's workspace (its rows plus user-level ones, never a space's).
/// No workspace (`$2` null) applies no workspace rule, as `inWorkspace`
/// with `undefined` (`PersonalNoteRepo.ws` of a `null` workspace).
pub(crate) const PERSONAL: &str = concat!(
    owner_sql!(),
    "\n    AND ($2::uuid IS NULL OR n.workspace_id = $2::uuid OR n.workspace_id IS NULL)"
);

/// [`PERSONAL`] for a slug lookup (`getBySlug`, `resolveSlug`): no
/// workspace means user-level notes only.
pub(crate) const PERSONAL_SLUG: &str = concat!(
    owner_sql!(),
    "\n    AND (n.workspace_id = $2::uuid OR n.workspace_id IS NULL)"
);

const SEARCH_MAX_WORDS: usize = 8;

// ── hand-over ────────────────────────────────────────────────────────────

/// Requests whose body the route reads (`rest` follows `/api/notes`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    match *method {
        Method::POST => {
            matches!(rest, "" | "/query" | "/capture" | "/daily")
                || one_id(rest).is_some_and(|tail| tail == "/move" || tail == "/merge")
        }
        Method::PATCH => rest.ends_with("/pin"),
        _ => false,
    }
}

/// `/{id}<tail>`: the tail after the first segment (empty for `/{id}`).
pub(crate) fn one_id(rest: &str) -> Option<&str> {
    let tail = rest.strip_prefix('/')?;
    let at = tail.find('/').unwrap_or(tail.len());
    (at > 0).then(|| &tail[at..])
}

/// Whether Node answers this `/api/notes…` request; decided before the
/// pipeline: [`shape_to_node`], then the content rules of
/// [`super::notes_write::to_node`].
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if shape_to_node(method, rest, query, headers, body) {
        return true;
    }
    let json = if reads_body(method, rest) {
        json_body(headers, body)
    } else {
        None
    };
    super::notes_write::to_node(db, method, rest, json.as_ref()).await
        || super::notes_space::to_node(db, method, rest, json.as_ref()).await
}

/// Percent escapes in the path (Node decodes the id), a query string whose
/// escapes Node's parser might read differently, and bodies that are not
/// plain JSON go to Node.
pub(crate) fn shape_to_node(
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    rest.contains('%')
        || query.is_some_and(|q| !escapes_ok(q))
        || (reads_body(method, rest) && json_body(headers, body).is_none())
}

/// Every `%` starts a two-digit hex escape and the escapes decode to UTF-8.
pub(crate) fn escapes_ok(q: &str) -> bool {
    let b = q.as_bytes();
    let mut i = 0;
    while let Some(off) = b[i..].iter().position(|&c| c == b'%') {
        let at = i + off;
        if !(b.get(at + 1).is_some_and(u8::is_ascii_hexdigit)
            && b.get(at + 2).is_some_and(u8::is_ascii_hexdigit))
        {
            return false;
        }
        i = at + 3;
    }
    serde_urlencoded::from_str::<Vec<(String, String)>>(q).is_ok() && form_decodes_utf8(q)
}

/// `form_urlencoded` decodes invalid UTF-8 lossily; Node's decoder does not.
fn form_decodes_utf8(q: &str) -> bool {
    let b = q.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(hex) = q.get(i + 1..i + 3)
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).is_ok()
}

/// A request acting in a space: Node's live documents own space notes
/// (`withLive`, the `DocHub` merge), so every such request is Node's, but
/// those [`super::notes_space`] serves once this front's hub owns them.
pub(crate) fn node_scope(
    native: &crate::pipeline::Native,
    method: &Method,
    path: &str,
    principal: &Principal,
) -> bool {
    path.strip_prefix("/api/notes")
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        && matches!(principal.workspace, Some(Workspace::Shared { .. }))
        && !(native.space_notes.get().is_some()
            && super::notes_space::serves(method, &path["/api/notes".len()..]))
}

// ── helpers ──────────────────────────────────────────────────────────────

/// The personal scope `(user id, workspace id)`, or the route's own 401.
pub(crate) fn personal(p: &Principal) -> Result<(&str, Option<&str>), Reply> {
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
    Ok((&user.id, ws))
}

macro_rules! scope_or_reply {
    ($p:expr) => {
        match personal(&$p) {
            Ok(s) => s,
            Err(reply) => return Ok(reply),
        }
    };
}

pub(crate) fn rows(texts: &[String]) -> Result<Vec<Value>, Failure> {
    texts
        .iter()
        .map(|r| {
            serde_json::from_str::<Value>(r)
                .map(js::normalize)
                .map_err(|e| Failure::internal(e.to_string()))
        })
        .collect()
}

/// JavaScript `\s` (Rust's `White_Space` plus U+FEFF, minus U+0085).
pub(crate) fn js_ws(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{0085}')
}

/// `searchWords`: up to 8 words as `ILIKE` patterns, `\ % _` taken literally.
fn search_words(search: Option<&str>) -> Vec<String> {
    let Some(s) = search else { return vec![] };
    js_trim(s)
        .split(js_ws)
        .filter(|w| !w.is_empty())
        .take(SEARCH_MAX_WORDS)
        .map(|w| {
            let mut out = String::from("%");
            for c in w.chars() {
                if matches!(c, '\\' | '%' | '_') {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('%');
            out
        })
        .collect()
}

pub(crate) fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// The body as an object (JSON checked by [`to_node`]); else the route schema's 422.
pub(crate) fn body_object(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// An optional `t.String()` member.
pub(crate) fn opt_str<'a>(
    b: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

/// An optional member that must be one of `allowed`.
fn opt_literal<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, Failure> {
    match opt_str(b, key)? {
        Some(s) if !allowed.contains(&s) => Err(Failure::Validation("body".into())),
        other => Ok(other),
    }
}

// ── GET /api/notes ───────────────────────────────────────────────────────

/// `GET /api/notes?kind&tag&includeArchived&archived&q&limit&preview`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    if q.get("archived").is_some_and(|a| a != "only")
        || q.get("q").is_some_and(|s| utf16_len(s) > 200)
    {
        return Err(Failure::Validation("query".into()));
    }
    let (user, ws) = scope_or_reply!(principal);
    // `Math.min(500, Math.max(1, parseInt(limit ?? '100', 10)))`; NaN reads every row.
    let limit =
        js_parse_int(q.get("limit").map_or("100", String::as_str)).map(|n| n.clamp(1.0, 500.0));
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit.map(|n| n as i64);
    let words = search_words(q.get("q").map(String::as_str));
    let only = q.contains_key("archived");
    let archived = if only {
        "n.archived_at IS NOT NULL"
    } else if q.get("includeArchived").is_some_and(|v| v == "true") {
        "TRUE"
    } else {
        "n.archived_at IS NULL"
    };
    let matches = "NOT EXISTS (SELECT 1 FROM unnest($5::text[]) w WHERE NOT (n.title ILIKE w OR n.slug ILIKE w
        OR array_to_string(n.tags, ' ') ILIKE w OR n.body ILIKE w))";
    let mut order = String::new();
    if only {
        order.push_str("n.archived_at DESC, ");
    }
    if !words.is_empty() {
        order.push_str("(SELECT bool_and(n.title ILIKE w) FROM unnest($5::text[]) w) DESC, ");
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n
         WHERE {PERSONAL} AND ($3::text IS NULL OR n.note_kind = $3) AND ($4::text IS NULL OR $4 = ANY(n.tags))
           AND {archived} AND {matches}
         ORDER BY {order}n.pinned DESC, (n.note_kind = 'lesson' OR 'session-learning' = ANY(n.tags)) ASC,
           n.updated_at DESC, n.id DESC
         LIMIT $6 OFFSET 0"
    )))
    .bind(user)
    .bind(ws)
    .bind(q.get("kind").filter(|s| !s.is_empty()))
    .bind(q.get("tag").filter(|s| !s.is_empty()))
    .bind(&words)
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    let mut notes = rows(&texts)?;
    if q.get("preview").is_some_and(|v| v == "true") {
        let re = regexes()?;
        for note in &mut notes {
            if let Value::Object(row) = note {
                let body = row.remove("body");
                let title = row.get("title").and_then(Value::as_str).unwrap_or_default();
                let preview = body_preview(re, body.as_ref().and_then(Value::as_str), title, 140);
                row.insert("preview".into(), Value::String(preview));
            }
        }
    }
    let total = notes.len();
    Ok(Reply::ok(json!({ "notes": notes, "total": total })))
}

// ── POST /api/notes/query ────────────────────────────────────────────────

/// `POST /api/notes/query`: Bases-style property query.
pub(crate) async fn query(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let kind = opt_str(&b, "kind")?;
    let tag = opt_str(&b, "tag")?;
    let frontmatter = match b.get("frontmatter") {
        None => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let sort = opt_literal(&b, "sort", &["updated", "created", "title", "date"])?;
    let order = opt_literal(&b, "order", &["asc", "desc"])?;
    let limit = match b.get("limit") {
        None => 100.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(_) => return Err(Failure::Validation("body".into())),
    };
    let (user, ws) = scope_or_reply!(principal);
    let limit = limit.clamp(1.0, 1000.0);
    // Drizzle binds the JavaScript number; Postgres refuses a fraction as bigint.
    if limit.fract() != 0.0 {
        return Err(Failure::internal(format!(
            "invalid input syntax for type bigint: \"{}\"",
            js::number_to_string(limit)
        )));
    }
    let col = match sort {
        Some("created") => "n.created_at",
        Some("title") => "n.title",
        Some("date") => "n.note_date",
        _ => "n.updated_at",
    };
    let dir = if order == Some("asc") { "asc" } else { "desc" };
    let fm = frontmatter
        .filter(|m| !m.is_empty())
        .map(|m| Value::Object(m.clone()).to_string());
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit as i64;
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n
         WHERE {PERSONAL} AND ($3::text IS NULL OR n.note_kind = $3) AND ($4::text IS NULL OR $4 = ANY(n.tags))
           AND ($5::text IS NULL OR n.frontmatter @> $5::jsonb) AND n.archived_at IS NULL
         ORDER BY {col} {dir}
         LIMIT $6"
    )))
    .bind(user)
    .bind(ws)
    .bind(kind.filter(|s| !s.is_empty()))
    .bind(tag.filter(|s| !s.is_empty()))
    .bind(fm)
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    let notes = rows(&texts)?;
    let total = notes.len();
    Ok(Reply::ok(json!({ "notes": notes, "total": total })))
}

// ── GET /api/notes/index, /tags ──────────────────────────────────────────

/// `GET /api/notes/index`: `{id,title,slug,noteKind,movedFrom?}` of active notes.
pub(crate) async fn index(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let (user, ws) = scope_or_reply!(principal);
    let found: Vec<(String, Option<String>)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT json_build_object('id', n.id, 'title', n.title, 'slug', n.slug, 'noteKind', n.note_kind)::text,
                (n.frontmatter -> 'movedFrom')::text
         FROM notes n WHERE {PERSONAL} AND n.archived_at IS NULL
         ORDER BY n.title LIMIT 2000"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(state.db()?)
    .await?;
    let mut notes = Vec::with_capacity(found.len());
    for (row, moved) in found {
        let mut row: Value =
            serde_json::from_str(&row).map_err(|e| Failure::internal(e.to_string()))?;
        let moved: Vec<Value> = moved
            .and_then(|m| serde_json::from_str::<Value>(&m).ok())
            .and_then(|m| m.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.as_str().is_some_and(|s| !s.is_empty()))
            .collect();
        if let (Value::Object(o), false) = (&mut row, moved.is_empty()) {
            o.insert("movedFrom".into(), Value::Array(moved));
        }
        notes.push(row);
    }
    Ok(Reply::ok(json!({ "notes": notes })))
}

/// `GET /api/notes/tags`: tag → count over active notes, most used first,
/// ties in `localeCompare` order.
// ponytail: ICU root collation stands in for Node's default-locale
// `localeCompare` (equal for the tags notes carry); needs Postgres with ICU,
// which the supported images have. Sort in Rust with an ICU crate if a
// deployment lacks it.
pub(crate) async fn tags(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let (user, ws) = scope_or_reply!(principal);
    let counts: Vec<(String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT t, count(*) FROM notes n, unnest(n.tags) t
         WHERE {PERSONAL} AND n.archived_at IS NULL
         GROUP BY t ORDER BY count(*) DESC, t COLLATE \"und-x-icu\""
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(state.db()?)
    .await?;
    let tags: Vec<Value> = counts
        .into_iter()
        .map(|(tag, count)| json!({ "tag": tag, "count": count }))
        .collect();
    Ok(Reply::ok(json!({ "tags": tags })))
}

// ── GET /api/notes/daily ─────────────────────────────────────────────────

/// `normalizeDay` for a `YYYY-MM-DD` day: the day must exist as written
/// (`Date.UTC` maps years 0–99 to 1900–1999, so those never do).
pub(crate) fn day_exists(day: &str) -> bool {
    let num = |r: std::ops::Range<usize>| day.get(r).and_then(|s| s.parse::<u32>().ok());
    let (Some(y), Some(m), Some(d)) = (num(0..4), num(5..7), num(8..10)) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    y >= 100 && (1..=days).contains(&d)
}

/// The route's `^\d{4}-\d{2}-\d{2}$` (ASCII digits).
pub(crate) fn day_shape(day: &str) -> bool {
    let b = day.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

/// The scope's note at `slug`: the workspace's before a user-level one.
pub(crate) async fn by_slug(
    db: &PgPool,
    user: &str,
    ws: Option<&str>,
    slug: &str,
) -> Result<Option<Value>, Failure> {
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM notes n WHERE {PERSONAL_SLUG} AND n.slug = $3
         ORDER BY n.workspace_id IS NULL LIMIT 1"
    )))
    .bind(user)
    .bind(ws)
    .bind(slug)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `GET /api/notes/daily?date=YYYY-MM-DD`: the day's note (none is made)
/// and the template a new one starts from.
pub(crate) async fn daily(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let Some(day) = q.get("date").filter(|d| day_shape(d)) else {
        return Err(Failure::Validation("query".into()));
    };
    let (user, ws) = scope_or_reply!(principal);
    if !day_exists(day) {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Invalid date for daily note: {day}") }),
        ));
    }
    let note = by_slug(state.db()?, user, ws, &format!("daily/{day}")).await?;
    Ok(Reply::ok(json!({
        "note": note,
        "template": format!("# {day}\n\n## Notes\n\n## Tasks\n"),
    })))
}

// ── space-only routes in the personal scope ──────────────────────────────

fn space_only(principal: &Principal) -> Reply {
    match personal(principal) {
        Err(reply) => reply,
        Ok(_) => Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Not found" })),
    }
}

/// `GET /api/notes/proposals?noteId&status`: proposals exist in spaces only.
pub(crate) fn proposals(principal: &Principal, raw: Option<&str>) -> Result<Reply, Failure> {
    let q: HashMap<String, String> = query_map(raw);
    let bad_status = q
        .get("status")
        .is_some_and(|s| !["pending", "accepted", "rejected", "stale"].contains(&s.as_str()));
    if q.get("noteId").is_some_and(|id| !is_uuid(id)) || bad_status {
        return Err(Failure::Validation("query".into()));
    }
    Ok(space_only(principal))
}

/// `GET /api/notes/{id}/revisions` and `…/revisions/{revisionId}`; dark:
/// `POST …/revisions/{revisionId}/restore` and
/// `POST /api/notes/proposals/{proposalId}/accept|reject`.
pub(crate) fn revisions(principal: &Principal) -> Reply {
    space_only(principal)
}

/// Dark `POST /api/notes/{id}/merge` `{ base, text }`: the body schema
/// first (Elysia validates before the handler), then the space-only 404.
pub(crate) fn merge(principal: &Principal, bytes: &Bytes) -> Result<Reply, Failure> {
    let b = body_object(bytes)?;
    if !["base", "text"]
        .iter()
        .all(|k| b.get(*k).is_some_and(Value::is_string))
    {
        return Err(Failure::Validation("body".into()));
    }
    Ok(space_only(principal))
}

// ── PATCH /api/notes/{id}/pin ────────────────────────────────────────────

/// `PATCH /api/notes/{id}/pin` `{ pinned }`.
pub(crate) async fn pin(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(Value::Bool(pinned)) = b.get("pinned") else {
        return Err(Failure::Validation("body".into()));
    };
    let (user, ws) = scope_or_reply!(principal);
    let id = uri
        .path()
        .strip_prefix("/api/notes/")
        .and_then(|r| r.strip_suffix("/pin"))
        .unwrap_or_default();
    // A malformed id fails the uuid cast in Postgres, as in Node (500).
    let updated: Option<(String, bool)> = sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE notes n SET pinned = $4, updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE n.id = $3::uuid AND {PERSONAL} RETURNING n.id::text, n.pinned"
    )))
    .bind(user)
    .bind(ws)
    .bind(id)
    .bind(*pinned)
    .fetch_optional(state.db()?)
    .await?;
    Ok(match updated {
        Some((id, pinned)) => Reply::ok(json!({ "id": id, "pinned": pinned })),
        None => Reply::status(StatusCode::NOT_FOUND, json!({ "error": "Note not found" })),
    })
}

// ── bodyPreview (src/shared/note-text.ts) ────────────────────────────────

/// The JavaScript regexes of `plainLine`, with JavaScript's `\s`, `\d`, `\w`
/// and `.` spelled out (Rust's are Unicode-wide).
struct Regexes {
    frontmatter: Regex,
    todo_tail: Regex,
    line_markers: Regex,
    wiki_pipe: Regex,
    wiki: Regex,
    link: Regex,
    emphasis: Regex,
    spaces: Regex,
}

const WS: &str = r"[\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";
const DOT: &str = r"[^\n\r\u{2028}\u{2029}]";

static REGEXES: LazyLock<Option<Regexes>> = LazyLock::new(|| {
    let re = |s: &str| Regex::new(&s.replace("WS", WS).replace("DOT", DOT)).ok();
    Some(Regexes {
        frontmatter: re(r"^\u{FEFF}?---\n(?s:.*?)\n---(?:\n|$)")?,
        todo_tail: re(r"[ \t]+\^todo-[a-z0-9]{6,16}[ \t]*$")?,
        line_markers: re(
            r"^(?:WS*(?:#{1,6}WS+|>WS*|[-*+]WS+(?:\[[ xX]\]WS+)?|[0-9]+[.)]WS+(?:\[[ xX]\]WS+)?))+",
        )?,
        wiki_pipe: re(r"\[\[([^\]|]*)\|([^\]]*)\]\]")?,
        wiki: re(r"\[\[([^\]]*)\]\]")?,
        link: re(r"!?\[([^\]]*)\]\([^)]*\)")?,
        // `(\*\*|__|~~|`)(.+?)\1` without the back-reference.
        emphasis: re(r"\*\*(DOT+?)\*\*|__(DOT+?)__|~~(DOT+?)~~|`(DOT+?)`")?,
        spaces: re(r"WS+")?,
    })
});

fn regexes() -> Result<&'static Regexes, Failure> {
    REGEXES
        .as_ref()
        .ok_or_else(|| Failure::internal("note text patterns do not compile"))
}

/// JavaScript `\w`.
fn js_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `.replace(/(^|[^\w*])[*_]([^*_]+)[*_](?=[^\w*]|$)/g, '$1$2')`. The run
/// `[^*_]+` is maximal and cannot shrink (the closer must be `*` or `_`), so
/// a start either matches at that one closer or not at all.
fn single_emphasis(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let marker = |i: usize| c.get(i).is_some_and(|&x| x == '*' || x == '_');
    // From an opener at `open`: the closer's index when the match holds.
    let close_at = |open: usize| -> Option<usize> {
        if !marker(open) {
            return None;
        }
        let mut j = open + 1;
        while j < c.len() && !marker(j) {
            j += 1;
        }
        let ahead_ok = c.get(j + 1).is_none_or(|&x| !js_word(x) && x != '*');
        (j > open + 1 && j < c.len() && ahead_ok).then_some(j)
    };
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if i == 0
            && let Some(j) = close_at(0)
        {
            out.extend(&c[1..j]);
            i = j + 1;
            continue;
        }
        if !js_word(c[i])
            && c[i] != '*'
            && let Some(j) = close_at(i + 1)
        {
            out.push(c[i]);
            out.extend(&c[i + 2..j]);
            i = j + 1;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// `plainLine`: a line of markdown as it reads.
fn plain_line(re: &Regexes, line: &str) -> String {
    let s = re.todo_tail.replace(line, "");
    let s = re.line_markers.replace(&s, "");
    let s = re.wiki_pipe.replace_all(&s, "${2}");
    let s = re.wiki.replace_all(&s, "${1}");
    let s = re.link.replace_all(&s, "${1}");
    let s = re.emphasis.replace_all(&s, |c: &regex::Captures<'_>| {
        (1..=4)
            .find_map(|i| c.get(i))
            .map_or(String::new(), |m| m.as_str().to_owned())
    });
    let s = single_emphasis(&s);
    let s = re.spaces.replace_all(&s, " ");
    js_trim(&s).to_owned()
}

/// `s.slice(from, to)` in UTF-16 units.
// ponytail: a cut through a surrogate pair becomes U+FFFD where JavaScript
// keeps a lone surrogate; only lines over 560 units with an astral character
// at the cut, or a 140-unit preview cut at one.
fn slice16(s: &[u16], from: usize, to: usize) -> String {
    String::from_utf16_lossy(&s[from.min(s.len())..to.min(s.len())])
}

/// `bodyPreview(body, title, width)`.
fn body_preview(re: &Regexes, body: Option<&str>, title: &str, width: usize) -> String {
    let Some(body) = body.filter(|b| !b.is_empty()) else {
        return String::new();
    };
    let text: Vec<u16> = re.frontmatter.replace(body, "").encode_utf16().collect();
    let wanted = js_trim(title).to_lowercase();
    let mut parts: Vec<String> = vec![];
    let mut length = 0;
    let mut first = true;
    let mut i = 0;
    while i < text.len() && length <= width {
        let end = text[i..]
            .iter()
            .position(|&u| u == u16::from(b'\n'))
            .map_or(text.len(), |p| i + p);
        let plain = plain_line(re, &slice16(&text, i, end.min(i + width * 4)));
        i = end + 1;
        if plain.is_empty() {
            continue;
        }
        if first {
            first = false;
            let line = plain.to_lowercase();
            let cut = wanted
                .strip_suffix('…')
                .is_some_and(|w| line.starts_with(w));
            if line == wanted || cut {
                continue;
            }
        }
        length += utf16_len(&plain) + 3;
        parts.push(plain);
    }
    let joined = parts.join(" · ");
    let units: Vec<u16> = joined.encode_utf16().collect();
    if units.len() > width {
        let head = slice16(&units, 0, width - 1);
        format!("{}…", head.trim_end_matches(js_ws))
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(body: &str, title: &str) -> String {
        body_preview(regexes().unwrap(), Some(body), title, 140)
    }

    #[test]
    fn plain_line_matches_javascript() {
        let re = regexes().unwrap();
        // Cases checked against src/shared/note-text.ts under Node.
        assert_eq!(plain_line(re, "## Heading"), "Heading");
        assert_eq!(
            plain_line(re, "- [ ] write the draft ^todo-abc123"),
            "write the draft"
        );
        assert_eq!(plain_line(re, "> 1. [x] quoted task"), "quoted task");
        assert_eq!(
            plain_line(re, "See [[Beta notes]] and [[a|shown]]."),
            "See Beta notes and shown."
        );
        assert_eq!(plain_line(re, "![alt](u) and [t](x)"), "alt and t");
        assert_eq!(plain_line(re, "**bold** __u__ ~~s~~ `c`"), "bold u s c");
        assert_eq!(
            plain_line(re, "_the_ words *em* a_b_c x*y*"),
            "the words em a_b_c x*y*"
        );
        assert_eq!(plain_line(re, "100% of _the_ words"), "100% of the words");
        assert_eq!(
            plain_line(re, "  spaced\u{3000}out\u{0085}  "),
            "spaced out\u{0085}"
        );
    }

    #[test]
    fn preview_skips_the_title_line_and_cuts() {
        assert_eq!(
            preview(
                "# Alpha plan\n\nSee [[Beta notes]].\n- [ ] one",
                "Alpha plan"
            ),
            "See Beta notes. · one"
        );
        assert_eq!(
            preview("---\na: 1\n---\nFirst\nSecond", "Other"),
            "First · Second"
        );
        assert_eq!(preview("", "x"), "");
        let long = format!("Title\n{}", "word ".repeat(60));
        let p = preview(&long, "Title");
        assert_eq!(p.encode_utf16().count(), 140);
        assert!(p.ends_with('…'));
        let cut = format!("{}…", "t".repeat(119));
        assert_eq!(preview(&format!("{}\nrest", "t".repeat(200)), &cut), "rest");
    }

    #[test]
    fn search_words_escape_like_patterns() {
        assert_eq!(
            search_words(Some("  a%b  c_d\\ ")),
            vec!["%a\\%b%", "%c\\_d\\\\%"]
        );
        assert_eq!(search_words(Some("1 2 3 4 5 6 7 8 9")).len(), 8);
        assert!(search_words(Some("   ")).is_empty());
    }

    #[test]
    fn days_follow_date_utc() {
        assert!(day_exists("2024-02-29"));
        assert!(!day_exists("2026-02-29"));
        assert!(!day_exists("2026-13-01"));
        assert!(!day_exists("2026-04-31"));
        assert!(!day_exists("0099-01-01"));
        assert!(day_exists("0100-01-01"));
        assert!(day_shape("2026-03-04"));
        assert!(!day_shape("2026-3-04"));
        assert!(!day_shape("２０２６-03-04"));
    }

    #[test]
    fn query_escapes() {
        assert!(escapes_ok("q=100%25&limit=2"));
        assert!(!escapes_ok("q=%ZZ"));
        assert!(!escapes_ok("q=%FF"));
        assert!(escapes_ok("q=%C3%BC"));
    }
    #[test]
    fn notes_handover_preserves_parser_boundaries() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            "application/json; charset=utf-8".parse().unwrap(),
        );
        for (method, path, body) in [
            (Method::POST, "/query", br#"{"limit":1}"#.as_slice()),
            (Method::PATCH, "/id/pin", br#"{"pinned":true}"#.as_slice()),
        ] {
            assert!(!shape_to_node(
                &method,
                path,
                Some("q=%F0%9F%98%80"),
                &headers,
                body
            ));
            assert!(shape_to_node(&method, path, None, &HeaderMap::new(), body));
            assert!(shape_to_node(&method, path, None, &headers, b"{"));
            // Valid JSON with wrong shape belongs to native schema validation.
            assert!(!shape_to_node(&method, path, None, &headers, b"null"));
        }
        for query in ["q=%", "q=%1", "q=%GG", "q=%C3", "q=%ED%A0%80", "q=%C0%AF"] {
            assert!(
                shape_to_node(&Method::GET, "", Some(query), &headers, b""),
                "{query}"
            );
        }
        for query in ["q=%00", "q=%25", "q=%C3%BC", "q=a+b&q=c", "q=%F0%9F%98%80"] {
            assert!(
                !shape_to_node(&Method::GET, "", Some(query), &headers, b""),
                "{query}"
            );
        }
        assert!(shape_to_node(
            &Method::GET,
            "/a%2Fb/revisions",
            None,
            &headers,
            b""
        ));
        assert!(!reads_body(&Method::GET, "/query"));
        assert!(reads_body(&Method::POST, "/capture"));
        assert!(reads_body(&Method::POST, "/id/move"));
        assert!(!reads_body(&Method::POST, "/id/restore"));
        assert!(!reads_body(&Method::POST, "/id/a/move"));
        assert!(!reads_body(&Method::PATCH, "/id"));
    }

    #[test]
    fn dark_note_parser_boundaries_keep_node_error_ownership() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let merge = "/id/merge";
        for malformed in [b"".as_slice(), b"{", b"[", b"undefined"] {
            assert!(shape_to_node(
                &Method::POST,
                merge,
                None,
                &headers,
                malformed
            ));
        }
        for valid_json in [b"null".as_slice(), b"[]", b"{}", b"false"] {
            assert!(!shape_to_node(
                &Method::POST,
                merge,
                None,
                &headers,
                valid_json
            ));
        }
        for path in [
            "/id/revisions/revision/restore",
            "/proposals/id/accept",
            "/proposals/id/reject",
        ] {
            // No body schema: malformed or absent JSON must not change ownership.
            assert!(!reads_body(&Method::POST, path), "{path}");
            assert!(
                !shape_to_node(&Method::POST, path, None, &headers, b"{"),
                "{path}"
            );
        }
        assert!(!reads_body(&Method::GET, merge));
        assert!(!reads_body(&Method::POST, "/id/merge/extra"));
        assert!(shape_to_node(
            &Method::POST,
            "/id%2Fother/merge",
            None,
            &headers,
            b"{}"
        ));
        assert!(shape_to_node(
            &Method::POST,
            merge,
            Some("q=%FF"),
            &headers,
            b"{}"
        ));
    }

    #[test]
    fn search_words_use_javascript_whitespace_and_literal_sql_patterns() {
        assert!(search_words(None).is_empty());
        assert!(search_words(Some("\u{FEFF}\u{A0}\u{2028}")).is_empty());
        assert_eq!(
            search_words(Some("a\u{FEFF}b\u{0085}c")),
            ["%a%", "%b\u{0085}c%"]
        );
        assert_eq!(search_words(Some(r"\%_")), [r"%\\\%\_%"]);
        assert_eq!(
            search_words(Some("1 2 3 4 5 6 7 8 ignored")),
            (1..=8).map(|n| format!("%{n}%")).collect::<Vec<_>>()
        );
    }

    #[test]
    fn daily_calendar_century_and_shape_boundaries() {
        for day in ["2000-02-29", "2400-02-29", "0100-01-01", "9999-12-31"] {
            assert!(day_shape(day) && day_exists(day), "{day}");
        }
        for day in [
            "0000-01-01",
            "0099-12-31",
            "1900-02-29",
            "2100-02-29",
            "2026-00-01",
            "2026-01-00",
            "2026-12-32",
        ] {
            assert!(day_shape(day) && !day_exists(day), "{day}");
        }
        for day in [
            "2026-1-01",
            "2026-01-01\n",
            "2026/01/01",
            "２０２６-01-01",
            "",
        ] {
            assert!(!day_shape(day), "{day:?}");
        }
    }

    #[test]
    fn preview_counts_utf16_and_keeps_complete_astral_characters() {
        let body = format!("{}😀tail", "x".repeat(137));
        assert_eq!(preview(&body, "Other"), format!("{}😀…", "x".repeat(137)));
        assert_eq!(utf16_len(&"😀".repeat(100)), 200);
        assert_eq!(
            preview("\u{FEFF}---\na: 1\n---\n# TITLE\n\nBody", " title "),
            "Body"
        );
        assert_eq!(preview("# Title\n\n", "Title"), "");
    }

    #[test]
    fn benchmark_notes_preview_without_timing_threshold() {
        let re = regexes().unwrap();
        let body = format!(
            "# Title\n{}\n- [ ] task ^todo-abc123",
            "[[topic|label]] **word** ".repeat(1000)
        );
        let expected = body_preview(re, Some(&body), "Title", 140);
        let start = std::time::Instant::now();
        for _ in 0..1000 {
            assert_eq!(
                body_preview(re, Some(std::hint::black_box(&body)), "Title", 140),
                expected
            );
        }
        eprintln!(
            "notes preview: 1000 long Markdown bodies in {:?}",
            start.elapsed()
        );
        assert_eq!(expected.encode_utf16().count(), 140);
    }
}
