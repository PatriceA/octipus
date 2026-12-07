//! `/api/cases` (src/api/routes/cases.ts) over `CaseRepo`
//! (src/db/repositories/cases.ts) and the link resolution of
//! src/core/cases/links.ts, in the personal scope (`personalScope`: the
//! owner plus the personal workspace rule; an admin's by-id reads skip the
//! owner).
//!
//! Native-safe (consistency audit): no Node cache reads `cases` or
//! `case_links`. Node keeps:
//! - every request acting in a space ([`node_scope`]: space roles and
//!   membership checks);
//! - `POST /{id}/follow-ups` (it writes a task: MOVE-WITH-3j);
//! - links to an entity other than a contact or a record (documents, tasks,
//!   notes, artifacts and mail each have their own store and scope): a
//!   `POST /{id}/links` or `GET /linked` naming one, and `GET /{id}` of a
//!   case that has one;
//! - escaped paths, bodies that are not plain JSON, repeated query keys.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::{body_object, escapes_ok, rows, utf16_len};
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace, js_trim};

const STATUSES: [&str; 4] = ["open", "waiting", "done", "archived"];
const ENTITY_TYPES: [&str; 7] = [
    "contact", "document", "task", "note", "artifact", "record", "mail",
];
/// The entity types resolved here; both belong to the `business` module,
/// which the module gate already requires for `/api/cases`.
const NATIVE_ENTITIES: [&str; 2] = ["contact", "record"];
const MAX_LINKS: i64 = 500;

/// A case row as Drizzle selects it (schema order).
pub(crate) const CASE_JSON: &str =
    "json_build_object('id', c.id, 'userId', c.user_id, 'workspaceId', c.workspace_id,
    'title', c.title, 'kind', c.kind, 'status', c.status, 'summary', c.summary,
    'assigneeUserId', c.assignee_user_id, 'source', c.source, 'sourceRef', c.source_ref,
    'externalKey', c.external_key, 'protectionLevel', c.protection_level,
    'closedAt', to_char(c.closed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'createdAt', to_char(c.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
    'updatedAt', to_char(c.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))";

const LINK_JSON: &str = "json_build_object('id', l.id, 'caseId', l.case_id, 'entityType', l.entity_type,
    'entityId', l.entity_id, 'role', l.role, 'createdByUserId', l.created_by_user_id,
    'createdAt', to_char(l.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text";

/// `personalScope(...).shared(t)` on alias `a`: `$1` user id, `$2` workspace
/// id, `$3` whether the owner is dropped (an admin's by-id read).
pub(crate) fn owner(a: &str) -> String {
    format!(
        "($3 OR {a}.user_id = $1::uuid)
         AND ($2::uuid IS NULL OR {a}.workspace_id = $2::uuid OR {a}.workspace_id IS NULL)
         AND ({a}.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {a}.workspace_id AND pw.kind = 'personal'))"
    )
}

// ── hand-over ────────────────────────────────────────────────────────────

/// A request acting in a space: Node's space scope owns it.
pub(crate) fn node_scope(path: &str, principal: &Principal) -> bool {
    path.strip_prefix("/api/cases")
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
        && matches!(principal.workspace, Some(Workspace::Shared { .. }))
}

/// Requests whose body the route reads (`rest` follows `/api/cases`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    let segs: Vec<&str> = rest.split('/').skip(1).collect();
    match (method.as_str(), segs.as_slice()) {
        ("POST", []) => rest.is_empty(),
        ("PATCH", [_]) | ("POST", [_, "links" | "follow-ups"]) => true,
        _ => false,
    }
}

/// Whether Node answers this request (see the module comment).
pub(crate) async fn to_node(
    db: &PgPool,
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if rest.contains('%') || query.is_some_and(|q| !escapes_ok(q) || repeated(q)) {
        return true;
    }
    let segs: Vec<&str> = rest.split('/').skip(1).collect();
    if reads_body(method, rest) {
        let Some(Value::Object(b)) = json_body(headers, body) else {
            return true;
        };
        if let [_, "follow-ups"] = segs.as_slice() {
            return true;
        }
        // An empty assignee reaches Postgres as a uuid; Node answers its error.
        if b.get("assigneeUserId").and_then(Value::as_str) == Some("") {
            return true;
        }
        if let [_, "links"] = segs.as_slice() {
            return b
                .get("entityType")
                .and_then(Value::as_str)
                .is_some_and(|t| ENTITY_TYPES.contains(&t) && !NATIVE_ENTITIES.contains(&t));
        }
        return false;
    }
    match (method.as_str(), segs.as_slice()) {
        ("GET", ["linked"]) => super::notifications::query_map(query)
            .get("entityType")
            .is_some_and(|t| {
                ENTITY_TYPES.contains(&t.as_str()) && !NATIVE_ENTITIES.contains(&t.as_str())
            }),
        ("GET", [id]) if is_uuid(id) => sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM case_links WHERE case_id = $1::uuid
               AND entity_type <> ALL($2::text[]))",
        )
        .bind(*id)
        .bind(NATIVE_ENTITIES.map(str::to_owned).to_vec())
        .fetch_one(db)
        .await
        .unwrap_or(true),
        _ => false,
    }
}

/// A query key given twice (an Elysia array, which the schema refuses).
pub(crate) fn repeated(q: &str) -> bool {
    let pairs = serde_urlencoded::from_str::<Vec<(String, String)>>(q).unwrap_or_default();
    pairs
        .iter()
        .enumerate()
        .any(|(i, (k, _))| pairs[..i].iter().any(|(j, _)| j == k))
}

// ── scope ────────────────────────────────────────────────────────────────

/// `(user id, workspace id, admin)` of the personal scope.
struct Scope<'a> {
    user: &'a str,
    ws: Option<&'a str>,
    admin: bool,
}

fn scope(p: &Principal) -> Option<Scope<'_>> {
    let user = p.user.as_ref()?;
    let ws = match &p.workspace {
        Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id.as_str()),
        None => None,
    };
    Some(Scope {
        user: &user.id,
        ws,
        admin: user.is_admin,
    })
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Not authenticated" }),
    )
}

macro_rules! scope_or_401 {
    ($p:expr) => {
        match scope(&$p) {
            Some(s) => s,
            None => return Ok(unauthenticated()),
        }
    };
}

fn bad(message: impl Into<String>) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": message.into() }))
}

fn not_found(message: &str) -> Reply {
    Reply::status(StatusCode::NOT_FOUND, json!({ "error": message }))
}

fn one(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `CaseRepo.findById` (`by_id`: an admin skips the owner) or `findInScope`.
async fn find_case(
    db: &PgPool,
    s: &Scope<'_>,
    id: &str,
    by_id: bool,
) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {CASE_JSON}::text FROM cases c WHERE c.id = $4::uuid AND {} LIMIT 1",
        owner("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(by_id && s.admin)
    .bind(id)
    .fetch_optional(db)
    .await?;
    one(text)
}

// ── entities ─────────────────────────────────────────────────────────────

/// `resolveEntity` for a contact or a record: `(label, detail)`, `None` when
/// gone or out of reach.
async fn resolve(
    db: &PgPool,
    s: &Scope<'_>,
    kind: &str,
    id: &str,
) -> Result<Option<Value>, Failure> {
    Ok(resolve_many(db, s, kind, &[id]).await?.remove(id))
}

/// [`resolve`] for many ids of one kind in one query: id to view, entries
/// gone or out of reach absent.
async fn resolve_many(
    db: &PgPool,
    s: &Scope<'_>,
    kind: &str,
    ids: &[&str],
) -> Result<HashMap<String, Value>, Failure> {
    let ids: Vec<&str> = ids.iter().copied().filter(|id| is_uuid(id)).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = if kind == "contact" {
        // `ContactRepo.findById`: by id, so an admin skips the owner.
        format!(
            "SELECT c.id::text, json_build_object('label', c.name, 'detail', c.kind)::text
             FROM contacts c WHERE c.id = ANY($4::uuid[]) AND {}",
            owner("c")
        )
    } else {
        // `records.findById` then `recordTypes.findById` (no by-id bypass):
        // `row.title ?? type?.name ?? 'Record'`, `type?.key ?? null`.
        format!(
            "SELECT r.id::text, json_build_object('label', coalesce(r.title, t.name, 'Record'), 'detail', t.key)::text
             FROM records r LEFT JOIN record_types t ON t.id = r.type_id AND {}
             WHERE r.id = ANY($4::uuid[]) AND {}",
            owner("t"),
            owner("r")
        )
    };
    let found: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(s.user)
        .bind(s.ws)
        .bind(kind == "contact" && s.admin)
        .bind(&ids)
        .fetch_all(db)
        .await?;
    let (ids, texts): (Vec<String>, Vec<String>) = found.into_iter().unzip();
    Ok(ids.into_iter().zip(rows(&texts)?).collect())
}

/// `toResolved`.
fn resolved(link: &Value, view: &Value) -> Value {
    json!({
        "id": link["id"], "entityType": link["entityType"], "entityId": link["entityId"],
        "role": link["role"], "createdAt": link["createdAt"],
        "label": view["label"], "detail": view["detail"],
    })
}

/// `caseLinks`: the case's links resolved, oldest first; links whose entity
/// row is gone are deleted on the way (`pruneDangling`).
async fn case_links(db: &PgPool, s: &Scope<'_>, case_id: &str) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {LINK_JSON} FROM case_links l WHERE l.case_id = $1::uuid ORDER BY l.created_at LIMIT $2"
    )))
    .bind(case_id)
    .bind(MAX_LINKS)
    .fetch_all(db)
    .await?;
    let links = rows(&texts)?;
    // One query per entity kind, not per link.
    let mut views = HashMap::new();
    for kind in NATIVE_ENTITIES {
        let ids: Vec<&str> = links
            .iter()
            .filter(|l| l["entityType"] == kind)
            .filter_map(|l| l["entityId"].as_str())
            .collect();
        if !ids.is_empty() {
            views.insert(kind, resolve_many(db, s, kind, &ids).await?);
        }
    }
    let mut out = vec![];
    let mut unresolved: Vec<Value> = vec![];
    for link in links {
        let view = link["entityType"]
            .as_str()
            .and_then(|k| views.get(k))
            .and_then(|m| m.get(link["entityId"].as_str().unwrap_or_default()));
        match view {
            Some(view) => out.push(resolved(&link, view)),
            None => unresolved.push(link),
        }
    }
    // Existence by id alone: a link out of reach but live stays.
    for kind in NATIVE_ENTITIES {
        let table = if kind == "contact" {
            "contacts"
        } else {
            "records"
        };
        let links: Vec<&Value> = unresolved
            .iter()
            .filter(|l| l["entityType"] == kind)
            .collect();
        if links.is_empty() {
            continue;
        }
        let ids: Vec<String> = links
            .iter()
            .filter_map(|l| l["entityId"].as_str().map(str::to_owned))
            .collect();
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id::text FROM {table} WHERE id = ANY($1::uuid[])"
        )))
        .bind(&ids)
        .fetch_all(db)
        .await?;
        let gone: Vec<String> = links
            .iter()
            .filter(|l| !found.iter().any(|f| l["entityId"].as_str() == Some(f)))
            .filter_map(|l| l["id"].as_str().map(str::to_owned))
            .collect();
        if !gone.is_empty() {
            sqlx::query("DELETE FROM case_links WHERE case_id = $1::uuid AND id = ANY($2::uuid[])")
                .bind(case_id)
                .bind(&gone)
                .execute(db)
                .await?;
        }
    }
    Ok(out)
}

// ── body ─────────────────────────────────────────────────────────────────

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// An optional member: absent, a string within `min..=max` UTF-16 units, or
/// `null` when `nullable`. `Some(None)` is an explicit `null`.
// Absent and `null` differ on a patch (Drizzle skips `undefined`, writes `null`).
#[allow(clippy::option_option)]
fn member<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    nullable: bool,
) -> Result<Option<Option<&'a str>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Null) if nullable => Ok(Some(None)),
        Some(Value::String(s)) if (min..=max).contains(&utf16_len(s)) => Ok(Some(Some(s))),
        Some(_) => Err(invalid()),
    }
}

fn status_member(b: &Map<String, Value>) -> Result<Option<&str>, Failure> {
    match b.get("status") {
        None => Ok(None),
        Some(Value::String(s)) if STATUSES.contains(&s.as_str()) => Ok(Some(s)),
        Some(_) => Err(invalid()),
    }
}

/// `normalizeLabel`: trimmed, at most 100 UTF-16 units, empty to null.
fn label(value: Option<&str>) -> Option<String> {
    let v = js_trim(value?);
    if v.is_empty() {
        return None;
    }
    let units: Vec<u16> = v.encode_utf16().take(100).collect();
    Some(String::from_utf16_lossy(&units))
}

/// `closedAtPatch` as SQL for `closed_at`, or `None` to leave it.
fn closed_at(next: Option<&str>, was_closed: bool) -> Option<&'static str> {
    let active = matches!(next?, "open" | "waiting");
    match (active, was_closed) {
        (false, false) => Some("now()"),
        (true, true) => Some("NULL"),
        _ => None,
    }
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/cases?status&active&kind&assignee&q&limit`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = super::notifications::query_map(raw.as_deref());
    let bad_query = q
        .get("status")
        .is_some_and(|s| !STATUSES.contains(&s.as_str()))
        || q.get("kind").is_some_and(|k| utf16_len(k) > 100)
        || q.get("q").is_some_and(|t| utf16_len(t) > 200);
    if bad_query {
        return Err(Failure::Validation("query".into()));
    }
    let s = scope_or_401!(principal);
    let limit = q
        .get("limit")
        .filter(|l| !l.is_empty())
        .and_then(|l| js::parse_int(l))
        .filter(|n| *n != 0.0)
        .unwrap_or(200.0)
        .clamp(1.0, 500.0);
    #[allow(clippy::cast_possible_truncation)]
    let limit = limit as i64;
    let status = q.get("status").filter(|v| !v.is_empty());
    let statuses: Option<Vec<String>> = (status.is_none()
        && q.get("active").is_some_and(|a| a == "true"))
    .then(|| vec!["open".to_owned(), "waiting".to_owned()]);
    let kind = q.get("kind").filter(|v| !v.is_empty());
    let assignee = q.get("assignee").filter(|v| !v.is_empty());
    if assignee.is_some_and(|a| !is_uuid(a)) {
        return Ok(Reply::ok(json!([])));
    }
    let pattern = q
        .get("q")
        .map(|t| js_trim(t))
        .filter(|t| !t.is_empty())
        .map(|t| {
            let escaped: String = t
                .chars()
                .flat_map(|c| match c {
                    '\\' | '%' | '_' => vec!['\\', c],
                    c => vec![c],
                })
                .collect();
            format!("%{escaped}%")
        });
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {CASE_JSON}::text FROM cases c WHERE {}
           AND ($4::text IS NULL OR c.status = $4)
           AND ($5::text[] IS NULL OR c.status = ANY($5))
           AND ($6::text IS NULL OR c.kind = $6)
           AND ($7::uuid IS NULL OR c.assignee_user_id = $7::uuid)
           AND ($8::text IS NULL OR c.title ILIKE $8 OR c.summary ILIKE $8)
         ORDER BY CASE WHEN c.status IN ('open', 'waiting') THEN 0 ELSE 1 END, c.updated_at DESC
         LIMIT $9",
        owner("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(status)
    .bind(statuses)
    .bind(kind)
    .bind(assignee)
    .bind(pattern)
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(Value::Array(rows(&texts)?)))
}

/// `GET /api/cases/linked?entityType&entityId` (contacts and records here).
pub(crate) async fn linked(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = super::notifications::query_map(raw.as_deref());
    let (Some(kind), Some(id)) = (q.get("entityType"), q.get("entityId")) else {
        return Err(Failure::Validation("query".into()));
    };
    if !ENTITY_TYPES.contains(&kind.as_str()) {
        return Err(Failure::Validation("query".into()));
    }
    let s = scope_or_401!(principal);
    let db = state.db()?;
    if resolve(db, &s, kind, id).await?.is_none() {
        return Ok(Reply::ok(json!([])));
    }
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('case', {CASE_JSON}, 'role', l.role)::text
         FROM case_links l JOIN cases c ON c.id = l.case_id
         WHERE l.entity_type = $4 AND l.entity_id = $5::uuid AND {}
         ORDER BY c.updated_at DESC LIMIT 200",
        owner("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(kind)
    .bind(id)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(Value::Array(rows(&texts)?)))
}

/// `POST /api/cases`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(Some(title)) = member(&b, "title", 1, 500, false)? else {
        return Err(invalid());
    };
    let kind = member(&b, "kind", 0, 100, false)?.flatten();
    let status = status_member(&b)?;
    let summary = member(&b, "summary", 0, 20_000, false)?.flatten();
    let assignee = member(&b, "assigneeUserId", 0, usize::MAX, false)?.flatten();
    let protection = match b.get("protectionLevel") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_f64() {
            Some(n) if n.fract() == 0.0 && (1.0..=4.0).contains(&n) =>
            {
                #[allow(clippy::cast_possible_truncation)]
                Some(n as i16)
            }
            _ => return Err(invalid()),
        },
    };
    let s = scope_or_401!(principal);
    let title = js_trim(title);
    if title.is_empty() {
        return Ok(bad("title cannot be empty"));
    }
    // `checkAssignee`: personally only the owner.
    if assignee.is_some_and(|a| a != s.user) {
        return Ok(bad("A personal case can be assigned only to its owner"));
    }
    let status = status.unwrap_or("open");
    let closed = closed_at(Some(status), false).unwrap_or("NULL");
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO cases AS c (user_id, workspace_id, title, kind, status, summary, assignee_user_id,
           source, protection_level, closed_at)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::uuid, 'user', $8, {closed})
         RETURNING {CASE_JSON}::text"
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(title)
    .bind(label(kind))
    .bind(status)
    .bind(summary)
    .bind(assignee)
    .bind(protection)
    .fetch_one(state.db()?)
    .await?;
    Ok(Reply::ok(one(Some(text))?.unwrap_or(Value::Null)))
}

/// `GET /api/cases/{id}`: the case with its resolved links.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let s = scope_or_401!(principal);
    let db = state.db()?;
    let Some(mut found) = find_case(db, &s, &id, true).await? else {
        return Ok(not_found("Case not found"));
    };
    let case_id = found["id"].as_str().unwrap_or_default().to_owned();
    found["links"] = Value::Array(case_links(db, &s, &case_id).await?);
    Ok(Reply::ok(found))
}

/// `PATCH /api/cases/{id}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let title = member(&b, "title", 1, 500, false)?.flatten();
    let kind = member(&b, "kind", 0, 100, true)?;
    let status = status_member(&b)?;
    let summary = member(&b, "summary", 0, 20_000, true)?;
    let assignee = member(&b, "assigneeUserId", 0, usize::MAX, true)?;
    let s = scope_or_401!(principal);
    let title = match title.map(js_trim) {
        Some("") => return Ok(bad("title cannot be empty")),
        t => t,
    };
    let db = state.db()?;
    let Some(current) = find_case(db, &s, &id, true).await? else {
        return Ok(not_found("Case not found"));
    };
    if let Some(Some(a)) = assignee
        && Some(a) != current["userId"].as_str()
    {
        return Ok(bad("A personal case can be assigned only to its owner"));
    }
    // Drizzle's `set` skips `undefined`: each member given is written.
    let closed = closed_at(status, !current["closedAt"].is_null())
        .map_or_else(String::new, |c| format!("closed_at = {c}, "));
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE cases c SET title = CASE WHEN $10 THEN $5 ELSE c.title END,
           kind = CASE WHEN $11 THEN $6 ELSE c.kind END,
           status = CASE WHEN $12 THEN $7 ELSE c.status END,
           summary = CASE WHEN $13 THEN $8 ELSE c.summary END,
           assignee_user_id = CASE WHEN $14 THEN $9::uuid ELSE c.assignee_user_id END,
           {closed}updated_at = now()
         WHERE c.id = $4::uuid AND {} RETURNING {CASE_JSON}::text",
        owner("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(s.admin)
    .bind(&id)
    .bind(title)
    .bind(kind.flatten().and_then(|k| label(Some(k))))
    .bind(status)
    .bind(summary.flatten())
    .bind(assignee.flatten())
    .bind(title.is_some())
    .bind(kind.is_some())
    .bind(status.is_some())
    .bind(summary.is_some())
    .bind(assignee.is_some())
    .fetch_optional(db)
    .await?;
    Ok(match one(text)? {
        Some(row) => Reply::ok(row),
        None => not_found("Case not found"),
    })
}

/// `DELETE /api/cases/{id}`: its links go with it.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let s = scope_or_401!(principal);
    if !is_uuid(&id) {
        return Ok(not_found("Case not found"));
    }
    let gone = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM cases c WHERE c.id = $4::uuid AND {}",
        owner("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(s.admin)
    .bind(&id)
    .execute(state.db()?)
    .await?
    .rows_affected();
    Ok(if gone > 0 {
        Reply::ok(json!({ "deleted": true }))
    } else {
        not_found("Case not found")
    })
}

/// `POST /api/cases/{id}/links` (`linkToCase`) for a contact or a record.
pub(crate) async fn link(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let kind = match b.get("entityType") {
        Some(Value::String(t)) if ENTITY_TYPES.contains(&t.as_str()) => t.clone(),
        _ => return Err(invalid()),
    };
    let Some(Some(entity_id)) = member(&b, "entityId", 0, usize::MAX, false)? else {
        return Err(invalid());
    };
    let role = member(&b, "role", 0, 100, false)?.flatten();
    let s = scope_or_401!(principal);
    let db = state.db()?;
    let Some(view) = resolve(db, &s, &kind, entity_id).await? else {
        return Ok(bad(format!("{kind} not found")));
    };
    let Some(found) = find_case(db, &s, &id, true).await? else {
        return Ok(not_found("Case not found"));
    };
    let case_id = found["id"].as_str().unwrap_or_default();
    let text: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO case_links AS l (case_id, entity_type, entity_id, role, created_by_user_id)
         VALUES ($1::uuid, $2, $3::uuid, $4, $5::uuid)
         ON CONFLICT (case_id, entity_type, entity_id) DO UPDATE SET role = EXCLUDED.role
         RETURNING {LINK_JSON}"
    )))
    .bind(case_id)
    .bind(&kind)
    .bind(entity_id)
    .bind(label(role))
    .bind(s.user)
    .fetch_one(db)
    .await?;
    touch(db, case_id).await?;
    let link = one(Some(text))?.unwrap_or(Value::Null);
    Ok(Reply::ok(resolved(&link, &view)))
}

/// `DELETE /api/cases/{id}/links/{linkId}`.
pub(crate) async fn unlink(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((id, link_id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    let s = scope_or_401!(principal);
    let missing = || Ok(not_found("Link not found"));
    if !is_uuid(&link_id) {
        return missing();
    }
    let db = state.db()?;
    let Some(found) = find_case(db, &s, &id, true).await? else {
        return missing();
    };
    let case_id = found["id"].as_str().unwrap_or_default();
    let removed = sqlx::query("DELETE FROM case_links WHERE id = $1::uuid AND case_id = $2::uuid")
        .bind(&link_id)
        .bind(case_id)
        .execute(db)
        .await?
        .rows_affected();
    if removed == 0 {
        return missing();
    }
    touch(db, case_id).await?;
    Ok(Reply::ok(json!({ "deleted": true })))
}

async fn touch(db: &PgPool, case_id: &str) -> Result<(), Failure> {
    sqlx::query("UPDATE cases SET updated_at = now() WHERE id = $1::uuid")
        .bind(case_id)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{closed_at, label, reads_body, repeated};
    use axum::http::Method;

    #[test]
    fn labels_and_closed_at_follow_node() {
        assert_eq!(label(Some(" Claim ")).as_deref(), Some("Claim"));
        assert_eq!(label(Some("  ")), None);
        assert_eq!(closed_at(Some("done"), false), Some("now()"));
        assert_eq!(closed_at(Some("open"), true), Some("NULL"));
        assert_eq!(closed_at(Some("done"), true), None);
        assert_eq!(closed_at(None, false), None);
    }

    #[test]
    fn bodies_and_repeated_keys() {
        assert!(reads_body(&Method::POST, ""));
        assert!(reads_body(&Method::PATCH, "/x"));
        assert!(reads_body(&Method::POST, "/x/links"));
        assert!(!reads_body(&Method::GET, "/x"));
        assert!(repeated("a=1&a=2"));
        assert!(!repeated("a=1&b=2"));
    }
}
