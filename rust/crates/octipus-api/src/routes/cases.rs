//! `/api/cases` (src/api/routes/cases.ts) over `CaseRepo`
//! (src/db/repositories/cases.ts) and the link resolution of
//! src/core/cases/links.ts, through `contentRepos(principal)`
//! ([`Scope`]): personally the owner plus the personal workspace rule (an
//! admin's by-id reads skip the owner); in a space every member's rows of
//! the space, none for a guest, written by a role with `write` while the
//! space is open (`assertSpaceCan`).
//!
//! Links resolve contacts, documents, tasks, notes, artifacts, records and
//! mail through each store's scope rule; an entity type of a module that is
//! off (`isCaseEntityOn`) is neither linked, shown nor pruned. Path
//! parameters decode as Hono decodes them ([`NodePath`]), repeated query
//! keys keep the last value, and a body is read as Node's `parseBody` reads
//! it ([`node_object`]). Native-safe (consistency audit): no Node cache
//! reads `cases` or `case_links`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::notes::{rows, utf16_len};
use super::records::NodePath;
use super::spaces::{self, Membership};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace, js_trim};

const STATUSES: [&str; 4] = ["open", "waiting", "done", "archived"];
const ENTITY_TYPES: [&str; 7] = [
    "contact", "document", "task", "note", "artifact", "record", "mail",
];
/// `caseEntities` of src/modules/*.ts: the module owning a link type; a
/// type not listed is core.
const ENTITY_MODULES: [(&str, &str); 4] = [
    ("contact", "business"),
    ("record", "business"),
    ("artifact", "artifacts"),
    ("mail", "mail"),
];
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
    owned_by(a, "$1::uuid")
}

/// [`owner`] with the user as `user`, of the type of the table's `user_id`.
fn owned_by(a: &str, user: &str) -> String {
    format!(
        "($3 OR {a}.user_id = {user})
         AND ($2::uuid IS NULL OR {a}.workspace_id = $2::uuid OR {a}.workspace_id IS NULL)
         AND ({a}.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = {a}.workspace_id AND pw.kind = 'personal'))"
    )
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

/// The body as Node's `parseBody` gives it, when that is an object:
/// form-encoded as `Object.fromEntries(new URLSearchParams(text))`, JSON
/// when the type names json or the text starts `{`; anything else (no
/// object) is the route schema's 422.
// ponytail: a multipart body is refused (422) where Node builds an object of
// its parts; port the form-data branch when a client sends one here.
pub(crate) fn node_object(
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<Map<String, Value>, Failure> {
    let ty = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let parsed = if ty.contains("multipart/form-data") || bytes.is_empty() {
        None
    } else if ty.contains("application/x-www-form-urlencoded") {
        let text = String::from_utf8_lossy(bytes);
        Some(Value::Object(
            super::notifications::query_map(Some(&text))
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect(),
        ))
    } else if ty.contains("json") || bytes.starts_with(b"{") {
        serde_json::from_slice(bytes).ok().map(js::normalize)
    } else {
        None
    };
    match parsed {
        Some(Value::Object(m)) => Ok(m),
        _ => Err(Failure::Validation("body".into())),
    }
}

// ── scope ────────────────────────────────────────────────────────────────

/// `contentRepos(principal)`'s scope: `$1` user, `$2` workspace, `$3` an
/// admin's by-id bypass (personal only); `space`: the member's role and
/// whether the space is archived.
pub(crate) struct Scope<'a> {
    pub(crate) user: &'a str,
    pub(crate) ws: Option<&'a str>,
    pub(crate) admin: bool,
    pub(crate) space: Option<(&'a str, bool)>,
}

pub(crate) fn scope(p: &Principal) -> Option<Scope<'_>> {
    let user = p.user.as_ref()?;
    let (ws, space) = match &p.workspace {
        Some(Workspace::Personal { id }) => (Some(id.as_str()), None),
        Some(Workspace::Shared { id, role, archived }) => {
            (Some(id.as_str()), Some((role.as_str(), *archived)))
        }
        None => (None, None),
    };
    Some(Scope {
        user: &user.id,
        ws,
        admin: user.is_admin,
        space,
    })
}

impl Scope<'_> {
    /// `scope.shared(t)` on alias `a` over `$1`..`$3`: the personal owner
    /// rule, or the space's rows (none for a guest).
    pub(crate) fn rows(&self, a: &str) -> String {
        match self.space {
            None => owner(a),
            // `$1`/`$3` stay referenced (always true) so the binds line up.
            Some((role, _)) => format!(
                "{a}.workspace_id = $2::uuid AND ($3 OR $1::uuid IS NOT NULL){}",
                if role == "guest" { " AND FALSE" } else { "" }
            ),
        }
    }

    fn guest(&self) -> bool {
        matches!(self.space, Some(("guest", _)))
    }

    /// `scope.can('write')` (`assertSpaceCan`): its `SpaceError` reply.
    pub(crate) fn refuse_write(&self) -> Result<Option<Reply>, Failure> {
        let Some((role, archived)) = self.space else {
            return Ok(None);
        };
        let out = if archived {
            spaces::refuse("archived", "This space is archived")
        } else {
            spaces::require_can(
                Some(Membership {
                    role: role.to_owned(),
                    scope: None,
                    remote: None,
                }),
                "write",
            )
            .map(|_| ())
        };
        match out {
            Ok(()) => Ok(None),
            Err(e) => spaces::done(Err(e)).map(Some),
        }
    }
}

/// `scope.can('write')` as an early return.
macro_rules! write_or_refuse {
    ($s:expr) => {
        if let Some(reply) = $s.refuse_write()? {
            return Ok(reply);
        }
    };
}
pub(crate) use write_or_refuse;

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

/// `checkAssignee`: personally only `owner`; in a space a member who is
/// not a guest. An empty id passes, as in Node, and fails at the uuid cast.
async fn check_assignee(
    state: &AppState,
    s: &Scope<'_>,
    assignee: Option<&str>,
    owner: &str,
) -> Result<Option<Reply>, Failure> {
    let Some(a) = assignee.filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    if s.space.is_none() {
        return Ok((a != owner).then(|| bad("A personal case can be assigned only to its owner")));
    }
    let member = match spaces::Sp::new(state).await {
        Ok(sp) => spaces::membership_of(&sp, a, s.ws.unwrap_or_default()).await,
        Err(e) => Err(e),
    };
    match member {
        Ok(Some(m)) if m.role != "guest" => Ok(None),
        Ok(_) => spaces::done(spaces::refuse(
            "invalid_input",
            "The assignee is not a member of this space",
        ))
        .map(Some),
        Err(e) => spaces::done(Err(e)).map(Some),
    }
}

/// An empty assignee reaching Postgres's uuid cast, which Node's `refused`
/// answers as a 400.
// ponytail: Node's text is Drizzle's `Failed query: <sql>\nparams: …`, which
// embeds the request's timestamps, so only status and cause are kept.
fn empty_assignee() -> Reply {
    bad("invalid input syntax for type uuid: \"\"")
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
        s.rows("c")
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

/// The modules that are on (`isModuleOn`).
async fn modules_on(state: &AppState) -> HashSet<&'static str> {
    match state.native.as_ref() {
        Some(n) => super::tool_registry::enabled_modules(n).await,
        None => HashSet::new(),
    }
}

/// `isCaseEntityOn`.
fn entity_on(on: &HashSet<&str>, kind: &str) -> bool {
    ENTITY_MODULES
        .iter()
        .find(|(k, _)| *k == kind)
        .is_none_or(|(_, m)| on.contains(m))
}

/// The link entity types whose module is on, for the `cases` tool's schema.
pub(crate) fn entity_types_on(on: &HashSet<&str>) -> Vec<&'static str> {
    ENTITY_TYPES
        .into_iter()
        .filter(|k| entity_on(on, k))
        .collect()
}

/// A guest's reach (S6): room ids and note folders in slug form.
#[derive(Default)]
struct GuestReach {
    rooms: Vec<String>,
    folders: Vec<String>,
}

/// The guest's reach from their membership (none when it is gone: fail
/// closed); `None` for a member.
async fn guest_reach(state: &AppState, s: &Scope<'_>) -> Result<Option<GuestReach>, Failure> {
    if !s.guest() {
        return Ok(None);
    }
    let member = match spaces::Sp::new(state).await {
        Ok(sp) => spaces::membership_of(&sp, s.user, s.ws.unwrap_or_default()).await,
        Err(e) => Err(e),
    };
    let scope = match member {
        Ok(m) => m.and_then(|m| m.scope).unwrap_or_default(),
        Err(spaces::Refusal::Fail(f)) => return Err(f),
        Err(_) => spaces::GuestScope::default(),
    };
    let mut folders: Vec<String> = vec![];
    for f in scope.folders {
        let f = octipus_rag::slugify(&f);
        if !f.is_empty() && !folders.contains(&f) {
            folders.push(f);
        }
    }
    Ok(Some(GuestReach {
        rooms: scope.rooms.into_iter().filter(|r| is_uuid(r)).collect(),
        folders,
    }))
}

/// A SQL string literal.
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The alias of a kind's table in [`resolve_many`] (`pg_stat_statements`
/// checks in `tests/pipeline_pg.rs` match the contact and record queries).
fn alias(kind: &str) -> &'static str {
    match kind {
        "contact" => "c",
        "record" => "r",
        _ => "e",
    }
}

/// One kind's scope rule on alias `a` and whether an admin's by-id read
/// skips the owner (`$3`): each store's `findById`/`findByIds`.
fn entity_rule(s: &Scope<'_>, guest: Option<&GuestReach>, kind: &str, a: &str) -> (String, bool) {
    let space = format!("{a}.workspace_id = $2::uuid AND ($3 OR $1::uuid IS NOT NULL)");
    match (kind, s.space, guest) {
        // `guestTaskFilter`: tasks raised from one of the guest's rooms.
        ("task", Some(_), Some(g)) => {
            let rooms: Vec<String> = g.rooms.iter().map(|r| lit(r)).collect();
            let rule = if rooms.is_empty() {
                "FALSE".to_owned()
            } else {
                format!("({a}.source_ref ->> 'sessionId') IN ({})", rooms.join(", "))
            };
            (format!("{space} AND {rule}"), false)
        }
        // `slugInFolders`: a note whose slug is, or lies under, a folder.
        ("note", Some(_), Some(g)) => {
            let ors: Vec<String> = g
                .folders
                .iter()
                .map(|f| {
                    let (slug, under) = (lit(f), lit(&format!("{f}/")));
                    format!("({a}.slug = {slug} OR starts_with({a}.slug, {under}))")
                })
                .collect();
            let rule = if ors.is_empty() {
                "FALSE".to_owned()
            } else {
                format!("({})", ors.join(" OR "))
            };
            (format!("{space} AND {rule}"), false)
        }
        // `ArtifactStore.visible()`: live rows of the workspace, `private`
        // for their creator only; never a guest's.
        ("artifact", _, _) => (
            format!(
                "{a}.workspace_id = $2::uuid AND {a}.deleted_at IS NULL
                 AND ({a}.visibility::text IN ('workspace', 'signed', 'public') OR {a}.created_by_user_id = $1::uuid)
                 AND ($3 OR TRUE){}",
                if s.guest() { " AND FALSE" } else { "" }
            ),
            false,
        ),
        // `documents.user_id` is text.
        ("document", None, _) => (owned_by(a, "$1::uuid::text"), true),
        // Notes, mail and records have no by-id bypass.
        ("note" | "mail" | "record", _, _) => (s.rows(a), false),
        _ => (s.rows(a), true),
    }
}

/// `resolveEntity` for one entity: its view, `None` when gone or out of
/// reach.
async fn resolve(
    db: &PgPool,
    s: &Scope<'_>,
    guest: Option<&GuestReach>,
    kind: &str,
    id: &str,
) -> Result<Option<Value>, Failure> {
    Ok(resolve_many(db, s, guest, kind, &[id]).await?.remove(id))
}

/// [`resolve`] for many ids of one kind in one query: id to view
/// (`{label, detail}`), entries gone or out of reach absent.
async fn resolve_many(
    db: &PgPool,
    s: &Scope<'_>,
    guest: Option<&GuestReach>,
    kind: &str,
    ids: &[&str],
) -> Result<HashMap<String, Value>, Failure> {
    let ids: Vec<&str> = ids.iter().copied().filter(|id| is_uuid(id)).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let a = alias(kind);
    let (rule, by_id) = entity_rule(s, guest, kind, a);
    let (table, label, detail) = match kind {
        "contact" => ("contacts", format!("{a}.name"), format!("{a}.kind")),
        "task" => ("tasks", format!("{a}.title"), format!("{a}.status")),
        "document" => (
            "documents",
            format!("{a}.original_name"),
            format!("{a}.category"),
        ),
        "note" => ("notes", format!("{a}.title"), format!("{a}.note_kind")),
        "artifact" => ("artifacts", format!("{a}.title"), "NULL".to_owned()),
        // `mailView`: the subject, and who it is from (received) or to.
        "mail" => (
            "mail_messages",
            format!("coalesce(nullif({a}.subject, ''), '(no subject)')"),
            format!(
                "(SELECT CASE WHEN o IS NULL OR jsonb_typeof(o) = 'null' THEN to_jsonb({a}.status)
                   ELSE coalesce(nullif(o -> 'name', 'null'::jsonb), o -> 'address') END
                 FROM (SELECT CASE WHEN {a}.status = 'received' THEN {a}.from_address
                   ELSE {a}.to_addresses -> 0 END AS o) x)"
            ),
        ),
        // `records.findById` then `recordTypes.findById` (no by-id bypass):
        // `row.title ?? type?.name ?? 'Record'`, `type?.key ?? null`.
        _ => (
            "records",
            format!("coalesce({a}.title, t.name, 'Record')"),
            "t.key".to_owned(),
        ),
    };
    let join = if kind == "record" {
        format!(
            " LEFT JOIN record_types t ON t.id = {a}.type_id AND {}",
            s.rows("t")
        )
    } else {
        String::new()
    };
    let found: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {a}.id::text, json_build_object('label', {label}, 'detail', {detail})::text
         FROM {table} {a}{join} WHERE {a}.id = ANY($4::uuid[]) AND {rule}"
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(by_id && s.admin)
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

/// `ENTITY_TABLES`: where each linkable entity lives, and what keeps a row
/// of it live.
fn entity_table(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "contact" => "contacts",
        "document" => "documents",
        "task" => "tasks",
        "note" => "notes",
        "artifact" => "artifacts WHERE deleted_at IS NULL AND",
        "record" => "records",
        "mail" => "mail_messages",
        _ => return None,
    })
}

/// `caseLinks`: the case's links resolved, oldest first. Links to a type
/// whose module is off are left out and kept; links whose entity row is
/// gone are deleted on the way (`pruneDangling`).
async fn case_links(
    db: &PgPool,
    s: &Scope<'_>,
    on: &HashSet<&str>,
    case_id: &str,
) -> Result<Vec<Value>, Failure> {
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {LINK_JSON} FROM case_links l WHERE l.case_id = $1::uuid ORDER BY l.created_at LIMIT $2"
    )))
    .bind(case_id)
    .bind(MAX_LINKS)
    .fetch_all(db)
    .await?;
    let links: Vec<Value> = rows(&texts)?
        .into_iter()
        .filter(|l| l["entityType"].as_str().is_some_and(|k| entity_on(on, k)))
        .collect();
    // One query per entity kind, not per link. A case is never a guest's,
    // so no guest rule applies here.
    let mut views = HashMap::new();
    for kind in ENTITY_TYPES {
        let ids: Vec<&str> = links
            .iter()
            .filter(|l| l["entityType"] == kind)
            .filter_map(|l| l["entityId"].as_str())
            .collect();
        if !ids.is_empty() {
            views.insert(kind, resolve_many(db, s, None, kind, &ids).await?);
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
    let mut gone: Vec<String> = vec![];
    for kind in ENTITY_TYPES {
        let Some(table) = entity_table(kind) else {
            continue;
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
        let filter = if table.contains(" WHERE ") {
            ""
        } else {
            " WHERE"
        };
        let found: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT id::text FROM {table}{filter} id = ANY($1::uuid[])"
        )))
        .bind(&ids)
        .fetch_all(db)
        .await?;
        gone.extend(
            links
                .iter()
                .filter(|l| !found.iter().any(|f| l["entityId"].as_str() == Some(f)))
                .filter_map(|l| l["id"].as_str().map(str::to_owned)),
        );
    }
    if !gone.is_empty() {
        sqlx::query("DELETE FROM case_links WHERE case_id = $1::uuid AND id = ANY($2::uuid[])")
            .bind(case_id)
            .bind(&gone)
            .execute(db)
            .await?;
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
        s.rows("c")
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

/// `GET /api/cases/linked?entityType&entityId`: none for an entity the
/// caller cannot see, or of a module that is off.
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
    // A guest reaches no case, whatever the entity.
    if s.guest() || !entity_on(&modules_on(&state).await, kind) {
        return Ok(Reply::ok(json!([])));
    }
    let db = state.db()?;
    if resolve(db, &s, None, kind, id).await?.is_none() {
        return Ok(Reply::ok(json!([])));
    }
    let texts: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT json_build_object('case', {CASE_JSON}, 'role', l.role)::text
         FROM case_links l JOIN cases c ON c.id = l.case_id
         WHERE l.entity_type = $4 AND l.entity_id = $5::uuid AND {}
         ORDER BY c.updated_at DESC LIMIT 200",
        s.rows("c")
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
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = node_object(&headers, &bytes)?;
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
    write_or_refuse!(s);
    if let Some(reply) = check_assignee(&state, &s, assignee, s.user).await? {
        return Ok(reply);
    }
    if assignee == Some("") {
        return Ok(empty_assignee());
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
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    let db = state.db()?;
    let Some(mut found) = find_case(db, &s, &id, true).await? else {
        return Ok(not_found("Case not found"));
    };
    let case_id = found["id"].as_str().unwrap_or_default().to_owned();
    let on = modules_on(&state).await;
    found["links"] = Value::Array(case_links(db, &s, &on, &case_id).await?);
    Ok(Reply::ok(found))
}

/// `PATCH /api/cases/{id}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = node_object(&headers, &bytes)?;
    let title = member(&b, "title", 1, 500, false)?.flatten();
    let kind = member(&b, "kind", 0, 100, true)?;
    let status = status_member(&b)?;
    let summary = member(&b, "summary", 0, 20_000, true)?;
    let assignee = member(&b, "assigneeUserId", 0, usize::MAX, true)?;
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    let title = match title.map(js_trim) {
        Some("") => return Ok(bad("title cannot be empty")),
        t => t,
    };
    if !is_uuid(&id) {
        return Ok(not_found("Case not found"));
    }
    write_or_refuse!(s);
    let db = state.db()?;
    let Some(current) = find_case(db, &s, &id, true).await? else {
        return Ok(not_found("Case not found"));
    };
    let owner = current["userId"].as_str().unwrap_or_default();
    if let Some(reply) = check_assignee(&state, &s, assignee.flatten(), owner).await? {
        return Ok(reply);
    }
    if assignee == Some(Some("")) {
        return Ok(empty_assignee());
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
        s.rows("c")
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
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    if !is_uuid(&id) {
        return Ok(not_found("Case not found"));
    }
    write_or_refuse!(s);
    let gone = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM cases c WHERE c.id = $4::uuid AND {}",
        s.rows("c")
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

/// `POST /api/cases/{id}/links` (`linkToCase`): an entity the scope
/// reaches, of a module that is on; the reach is checked before the role.
pub(crate) async fn link(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = node_object(&headers, &bytes)?;
    let kind = match b.get("entityType") {
        Some(Value::String(t)) if ENTITY_TYPES.contains(&t.as_str()) => t.clone(),
        _ => return Err(invalid()),
    };
    let Some(Some(entity_id)) = member(&b, "entityId", 0, usize::MAX, false)? else {
        return Err(invalid());
    };
    let role = member(&b, "role", 0, 100, false)?.flatten();
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    if !entity_on(&modules_on(&state).await, &kind) {
        return Ok(bad(format!("Unknown entity type: {kind}")));
    }
    let db = state.db()?;
    let guest = guest_reach(&state, &s).await?;
    let Some(view) = resolve(db, &s, guest.as_ref(), &kind, entity_id).await? else {
        return Ok(bad(format!("{kind} not found")));
    };
    write_or_refuse!(s);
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
    NodePath(params): NodePath,
) -> Result<Reply, Failure> {
    let mut params = params.into_iter();
    let (id, link_id) = (
        params.next().unwrap_or_default(),
        params.next().unwrap_or_default(),
    );
    let s = scope_or_401!(principal);
    let missing = || Ok(not_found("Link not found"));
    if !is_uuid(&link_id) {
        return missing();
    }
    write_or_refuse!(s);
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

/// `POST /api/cases/{id}/follow-ups`.
pub(crate) async fn follow_up(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    NodePath(params): NodePath,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = node_object(&headers, &bytes)?;
    let title = member(&b, "title", 1, 500, false)?
        .flatten()
        .ok_or_else(invalid)?;
    let remind = member(&b, "remindAt", 0, usize::MAX, false)?
        .flatten()
        .ok_or_else(invalid)?;
    let due = member(&b, "dueAt", 0, usize::MAX, false)?
        .flatten()
        .filter(|v| !v.is_empty());
    let notes = member(&b, "notes", 0, 10_000, false)?.flatten();
    let assignee = member(&b, "assigneeUserId", 0, usize::MAX, true)?;
    let zone = member(&b, "tz", 0, 64, false)?.flatten();
    let id = params.into_iter().next().unwrap_or_default();
    let s = scope_or_401!(principal);
    let title = js_trim(title);
    if title.is_empty() {
        return Ok(bad("title cannot be empty"));
    }
    let task = super::tasks::FollowUpTask::new(&state, &principal, zone).await?;
    let remind = match task.date(remind, "remindAt").await? {
        Ok(value) => value,
        Err(message) => return Ok(bad(message)),
    };
    let due = if let Some(value) = due {
        match task.date(value, "dueAt").await? {
            Ok(value) => value,
            Err(message) => return Ok(bad(message)),
        }
    } else {
        Value::Null
    };
    super::spaces::done(
        save_follow_up(
            &state,
            &principal,
            &s,
            &task,
            &id,
            (title, notes, assignee, remind, due),
        )
        .await,
    )
}

type FollowUpInput<'a> = (
    &'a str,
    Option<&'a str>,
    Option<Option<&'a str>>,
    Value,
    Value,
);

// Keep authorization, task creation and case linking in one transaction.
#[allow(clippy::too_many_lines)]
async fn save_follow_up(
    state: &AppState,
    principal: &Principal,
    scope: &Scope<'_>,
    task: &super::tasks::FollowUpTask<'_>,
    id: &str,
    (title, notes, assignee, remind, due): FollowUpInput<'_>,
) -> super::spaces::Out<Reply> {
    use super::spaces::{self, Membership};

    if !is_uuid(id) {
        return Ok(not_found("Case not found"));
    }
    let shared = if let Some(Workspace::Shared { role, archived, .. }) = &principal.workspace {
        if *archived {
            return spaces::refuse("archived", "This space is archived");
        }
        spaces::require_can(
            Some(Membership {
                role: role.clone(),
                scope: None,
                remote: None,
            }),
            "write",
        )?;
        true
    } else {
        false
    };
    let db = state.db()?;
    let predicate = if shared {
        "c.workspace_id = $2::uuid".to_owned()
    } else {
        owner("c")
    };
    let mut tx = db.begin().await?;
    let parent: Option<(Option<String>,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT c.assignee_user_id::text FROM cases c
         WHERE c.id = $4::uuid AND {predicate} AND $1::uuid IS NOT NULL AND $3::bool IS NOT NULL
         FOR UPDATE"
    )))
    .bind(scope.user)
    .bind(scope.ws)
    .bind(scope.admin)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((default_assignee,)) = parent else {
        return Ok(not_found("Case not found"));
    };
    let explicit = assignee.is_some();
    let assignee = assignee
        .unwrap_or(default_assignee.as_deref())
        .filter(|v| !v.is_empty());
    let assignable = match (assignee, shared) {
        (Some(user), true) => {
            let context = spaces::Sp::new(state).await?;
            spaces::membership(
                &mut tx,
                context.hosts(),
                user,
                scope.ws.unwrap_or_default(),
                spaces::Read::default(),
            )
            .await?
            .is_some_and(|member| member.role != "guest")
        }
        (Some(user), false) => user == scope.user,
        (None, _) => true,
    };
    if explicit && !assignable {
        return if shared {
            spaces::refuse(
                "invalid_input",
                "The assignee is not a member of this space",
            )
        } else {
            Ok(bad("A personal task can be assigned only to its owner"))
        };
    }
    let assignee = assignee.filter(|_| assignable);
    let row: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO tasks AS t (user_id, workspace_id, title, notes, remind_at, due_at, assignee_kind, assignee_ref)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5::timestamptz, $6::timestamptz,
            CASE WHEN $7::text IS NULL THEN NULL ELSE 'user' END, $7)
         RETURNING {}", super::tasks::ROW_JSON
    )))
    .bind(scope.user).bind(scope.ws).bind(title).bind(notes).bind(remind.as_str()).bind(due.as_str()).bind(assignee)
    .fetch_one(&mut *tx).await?;
    let row =
        one(Some(row))?.ok_or_else(|| Failure::internal("Follow-up insert returned no row"))?;
    let link: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "INSERT INTO case_links AS l (case_id, entity_type, entity_id, role, created_by_user_id)
         VALUES ($1::uuid, 'task', $2::uuid, 'follow_up', $3::uuid) RETURNING {LINK_JSON}"
    )))
    .bind(id)
    .bind(row["id"].as_str())
    .bind(scope.user)
    .fetch_one(&mut *tx)
    .await?;
    let link =
        one(Some(link))?.ok_or_else(|| Failure::internal("Follow-up link returned no row"))?;
    sqlx::query("UPDATE cases SET updated_at = clock_timestamp() WHERE id = $1::uuid")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Err(err) = task.publish(&row).await {
        tracing::warn!(%err, "Could not publish case follow-up");
    }
    Ok(Reply::ok(json!({
        "task": row,
        "link": resolved(&link, &json!({ "label": row["title"], "detail": row["status"] })),
    })))
}

async fn touch(db: &PgPool, case_id: &str) -> Result<(), Failure> {
    sqlx::query("UPDATE cases SET updated_at = now() WHERE id = $1::uuid")
        .bind(case_id)
        .execute(db)
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "cases_pg_tests.rs"]
mod pg_tests;

#[cfg(test)]
mod tests {
    use super::{
        GuestReach, Scope, closed_at, entity_on, entity_rule, label, node_object, reads_body,
    };
    use axum::http::{HeaderMap, HeaderValue, Method, header};
    use std::collections::HashSet;

    fn space(role: &'static str, archived: bool) -> Scope<'static> {
        Scope {
            user: "u",
            ws: Some("w"),
            admin: false,
            space: Some((role, archived)),
        }
    }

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
    fn bodies_read_as_node_parses_them() {
        assert!(reads_body(&Method::POST, ""));
        assert!(reads_body(&Method::PATCH, "/x"));
        assert!(reads_body(&Method::POST, "/x/links"));
        assert!(!reads_body(&Method::GET, "/x"));
        let mut h = HeaderMap::new();
        // No type: JSON only when the text starts `{`.
        assert_eq!(node_object(&h, br#"{"title":"a"}"#).unwrap()["title"], "a");
        assert!(node_object(&h, br#" {"title":"a"}"#).is_err());
        assert!(node_object(&h, b"title=a").is_err());
        assert!(node_object(&h, b"[1]").is_err());
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        let form = node_object(&h, b"title=a%20b&title=c").unwrap();
        assert_eq!(form["title"], "c", "the last value, as Object.fromEntries");
        assert!(node_object(&h, b"").is_err());
    }

    #[test]
    fn scope_rows_and_write_refusals() {
        let personal = Scope {
            space: None,
            ..space("editor", false)
        };
        assert!(personal.rows("c").contains("c.user_id = $1::uuid"));
        assert!(personal.refuse_write().unwrap().is_none());
        assert_eq!(
            space("viewer", false).rows("c"),
            "c.workspace_id = $2::uuid AND ($3 OR $1::uuid IS NOT NULL)"
        );
        assert!(space("guest", false).rows("c").ends_with(" AND FALSE"));
        assert!(space("editor", false).refuse_write().unwrap().is_none());
        for (role, archived, status) in [
            ("viewer", false, 403),
            ("guest", false, 403),
            ("owner", true, 409),
        ] {
            let r = space(role, archived).refuse_write().unwrap().unwrap();
            let res = axum::response::IntoResponse::into_response(r);
            assert_eq!(res.status().as_u16(), status, "{role} archived={archived}");
        }
    }

    #[test]
    fn entity_rules_follow_each_store() {
        let member = space("editor", false);
        let guest = space("guest", false);
        let reach = GuestReach {
            rooms: vec!["00000000-0000-0000-0000-000000000001".into()],
            folders: vec!["it's".into()],
        };
        // Admin by-id bypass: contacts, tasks, documents; not notes, mail, records, artifacts.
        for (kind, by_id) in [
            ("contact", true),
            ("document", true),
            ("note", false),
            ("mail", false),
            ("record", false),
            ("artifact", false),
        ] {
            let personal = Scope {
                space: None,
                ..space("editor", false)
            };
            assert_eq!(entity_rule(&personal, None, kind, "e").1, by_id, "{kind}");
        }
        let (task, _) = entity_rule(&guest, Some(&reach), "task", "e");
        assert!(task.contains("'sessionId') IN ('00000000-0000-0000-0000-000000000001')"));
        let (note, _) = entity_rule(&guest, Some(&reach), "note", "e");
        assert!(
            note.contains("e.slug = 'it''s' OR starts_with(e.slug, 'it''s/')"),
            "{note}"
        );
        assert!(
            entity_rule(&guest, Some(&GuestReach::default()), "task", "e")
                .0
                .ends_with("FALSE")
        );
        // A guest without a loaded reach, and on every other store, reaches nothing.
        for kind in [
            "task", "note", "contact", "document", "mail", "record", "artifact",
        ] {
            assert!(
                entity_rule(&guest, None, kind, "e").0.contains("FALSE"),
                "{kind}"
            );
            assert!(
                !entity_rule(&member, None, kind, "e").0.contains("FALSE"),
                "{kind}"
            );
        }
        assert!(
            entity_rule(&member, None, "artifact", "e")
                .0
                .contains("deleted_at IS NULL")
        );
    }

    #[test]
    fn link_types_follow_their_module() {
        let on: HashSet<&str> = ["artifacts"].into();
        assert!(entity_on(&on, "task") && entity_on(&on, "note") && entity_on(&on, "document"));
        assert!(entity_on(&on, "artifact"));
        assert!(!entity_on(&on, "mail") && !entity_on(&on, "contact") && !entity_on(&on, "record"));
    }
}
