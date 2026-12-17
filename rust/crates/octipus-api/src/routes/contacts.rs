//! `/api/contacts` (`contactRoutes` in src/api/routes/cases.ts) over
//! `ContactRepo` (src/db/repositories/cases.ts) in the personal scope, the
//! way [`super::cases`] serves cases: the owner plus the personal workspace
//! rule; an admin's by-id reads skip the owner.
//!
//! In a space (`spaceScope`) every member's rows of the space, none for a
//! guest; a write needs the role's `write` and an open space
//! (`assertSpaceCan`). Native-safe (consistency audit §2.2: contacts are
//! DB-only CRUD). An `attributes` key of any length passes: `TypeBox`'s
//! `t.Record` ignores the key schema's `maxLength`, as in Node.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{Method, StatusCode};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::cases::{CASE_JSON, owner};
use super::notes::{body_object, rows, utf16_len};
use super::spaces::{self, Membership};
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Principal, Reply, Workspace, js_trim};

/// `CONTACT_KINDS`.
const KINDS: [&str; 2] = ["person", "organization"];
const ADDRESS_KEYS: [(&str, usize); 4] = [
    ("street", 200),
    ("postalCode", 20),
    ("city", 100),
    ("country", 100),
];

/// A contact row as Drizzle selects it (schema order), alias `k`.
const CONTACT_JSON: &str = r#"json_build_object('id', k.id, 'userId', k.user_id,
    'workspaceId', k.workspace_id, 'kind', k.kind, 'name', k.name, 'email', k.email,
    'phone', k.phone, 'address', k.address, 'organizationId', k.organization_id, 'tags', k.tags,
    'notes', k.notes, 'attributes', k.attributes, 'externalKey', k.external_key,
    'createdAt', to_char(k.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(k.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

// ── body ─────────────────────────────────────────────────────────────────

/// Requests whose body the route reads (`rest` follows `/api/contacts`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    match *method {
        Method::POST => rest.is_empty(),
        Method::PATCH => rest.len() > 1 && !rest[1..].contains('/'),
        _ => false,
    }
}

// ── scope ────────────────────────────────────────────────────────────────

/// `$1` user, `$2` workspace, `$3` admin of the scope; `space`: the
/// member's role and whether the space is archived.
struct Scope<'a> {
    user: &'a str,
    ws: Option<&'a str>,
    admin: bool,
    space: Option<(&'a str, bool)>,
}

fn scope(p: &Principal) -> Option<Scope<'_>> {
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
    fn rows(&self, a: &str) -> String {
        match self.space {
            None => owner(a),
            // `$1`/`$3` stay referenced (always true) so the binds line up.
            Some((role, _)) => format!(
                "{a}.workspace_id = $2::uuid AND ($3 OR $1::uuid IS NOT NULL){}",
                if role == "guest" { " AND FALSE" } else { "" }
            ),
        }
    }

    /// `scope.can('write')` (`assertSpaceCan`): its `SpaceError` reply.
    fn refuse_write(&self) -> Result<Option<Reply>, Failure> {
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

macro_rules! scope_or_401 {
    ($p:expr) => {
        match scope(&$p) {
            Some(s) => s,
            None => {
                return Ok(Reply::status(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "Not authenticated" }),
                ));
            }
        }
    };
}

fn bad(message: &str) -> Reply {
    Reply::status(StatusCode::BAD_REQUEST, json!({ "error": message }))
}

fn not_found() -> Reply {
    Reply::status(
        StatusCode::NOT_FOUND,
        json!({ "error": "Contact not found" }),
    )
}

/// `ContactRepo.findById` (`byId`: an admin skips the owner).
async fn find(db: &PgPool, s: &Scope<'_>, id: &str) -> Result<Option<Value>, Failure> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {CONTACT_JSON} FROM contacts k WHERE k.id = $4::uuid AND {} LIMIT 1",
        s.rows("k")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(s.admin)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `checkOrganization`: a person's organisation is an organisation contact
/// of the same scope. The refusal message, if any.
async fn check_organization(
    db: &PgPool,
    s: &Scope<'_>,
    organization: Option<&str>,
    self_id: Option<&str>,
) -> Result<Option<&'static str>, Failure> {
    let Some(org) = organization.filter(|o| !o.is_empty()) else {
        return Ok(None);
    };
    if Some(org) == self_id {
        return Ok(Some("A contact cannot belong to itself"));
    }
    Ok(match find(db, s, org).await? {
        None => Some("Organization not found"),
        Some(o) if o["kind"] != "organization" => {
            Some("organizationId must name a contact of kind \"organization\"")
        }
        Some(_) => None,
    })
}

// ── body ─────────────────────────────────────────────────────────────────

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// An optional string member within `max` UTF-16 units; `Some(None)` is an
/// explicit `null` where `nullable`.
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

fn kind_member(b: &Map<String, Value>) -> Result<Option<&str>, Failure> {
    match b.get("kind") {
        None => Ok(None),
        Some(Value::String(k)) if KINDS.contains(&k.as_str()) => Ok(Some(k)),
        Some(_) => Err(invalid()),
    }
}

/// `ADDRESS` (`nullable` on a patch), already through `normalizeAddress`:
/// `Some(None)` writes `null`.
#[allow(clippy::option_option)]
fn address_member(
    b: &Map<String, Value>,
    nullable: bool,
) -> Result<Option<Option<Value>>, Failure> {
    let a = match b.get("address") {
        None => return Ok(None),
        Some(Value::Null) if nullable => return Ok(Some(None)),
        Some(Value::Object(a)) => a,
        Some(_) => return Err(invalid()),
    };
    let mut out = Map::new();
    for (key, max) in ADDRESS_KEYS {
        match a.get(key) {
            None => {}
            Some(Value::String(v)) if utf16_len(v) <= max => {
                let v = js_trim(v);
                if !v.is_empty() {
                    out.insert(key.into(), json!(v));
                }
            }
            Some(_) => return Err(invalid()),
        }
    }
    Ok(Some((!out.is_empty()).then_some(Value::Object(out))))
}

/// `tags` (at most 20 strings of at most 50), through `normalizeTags`.
fn tags_member(b: &Map<String, Value>) -> Result<Option<Vec<String>>, Failure> {
    let Some(v) = b.get("tags") else {
        return Ok(None);
    };
    let items = v.as_array().filter(|a| a.len() <= 20).ok_or_else(invalid)?;
    let mut out: Vec<String> = vec![];
    for item in items {
        let t = item
            .as_str()
            .filter(|t| utf16_len(t) <= 50)
            .ok_or_else(invalid)?;
        let units: Vec<u16> = js_trim(t).to_lowercase().encode_utf16().take(50).collect();
        let t = String::from_utf16_lossy(&units);
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(Some(out))
}

/// `ATTRIBUTES`: string values of at most 2000 UTF-16 units.
fn attributes_member(b: &Map<String, Value>) -> Result<Option<&Value>, Failure> {
    match b.get("attributes") {
        None => Ok(None),
        Some(v @ Value::Object(a))
            if a.values()
                .all(|x| x.as_str().is_some_and(|s| utf16_len(s) <= 2000)) =>
        {
            Ok(Some(v))
        }
        Some(_) => Err(invalid()),
    }
}

/// `value?.trim() || null`.
fn trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(js_trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `GET /api/contacts?kind&tag&q&organizationId&limit`.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = super::notifications::query_map(raw.as_deref());
    let bad_query = q.get("kind").is_some_and(|k| !KINDS.contains(&k.as_str()))
        || q.get("tag").is_some_and(|t| utf16_len(t) > 50)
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
    let org = q.get("organizationId").filter(|v| !v.is_empty());
    if org.is_some_and(|o| !is_uuid(o)) {
        return Ok(Reply::ok(json!([])));
    }
    let tag = q
        .get("tag")
        .filter(|t| !t.is_empty())
        .map(|t| js_trim(t).to_lowercase());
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
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {CONTACT_JSON} FROM contacts k WHERE {}
           AND ($4::text IS NULL OR k.kind = $4)
           AND ($5::text IS NULL OR k.tags @> ARRAY[$5]::text[])
           AND ($6::uuid IS NULL OR k.organization_id = $6::uuid)
           AND ($7::text IS NULL OR k.name ILIKE $7 OR k.email ILIKE $7 OR k.phone ILIKE $7)
         ORDER BY k.name LIMIT $8",
        s.rows("k")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(q.get("kind").filter(|v| !v.is_empty()))
    .bind(tag)
    .bind(org)
    .bind(pattern)
    .bind(limit)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(Value::Array(rows(&texts)?)))
}

/// `POST /api/contacts`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let kind = kind_member(&b)?.unwrap_or("person");
    let Some(Some(name)) = member(&b, "name", 1, 300, false)? else {
        return Err(invalid());
    };
    let email = member(&b, "email", 0, 320, false)?.flatten();
    let phone = member(&b, "phone", 0, 50, false)?.flatten();
    let address = address_member(&b, false)?.flatten();
    let organization = member(&b, "organizationId", 0, usize::MAX, false)?.flatten();
    let tags = tags_member(&b)?.unwrap_or_default();
    let notes = member(&b, "notes", 0, 20_000, false)?.flatten();
    let attributes = attributes_member(&b)?.cloned().unwrap_or_else(|| json!({}));
    let s = scope_or_401!(principal);
    let name = js_trim(name);
    if name.is_empty() {
        return Ok(bad("name cannot be empty"));
    }
    if let Some(refusal) = s.refuse_write()? {
        return Ok(refusal);
    }
    let db = state.db()?;
    let organization = organization.filter(|o| !o.is_empty());
    if let Some(refusal) = check_organization(db, &s, organization, None).await? {
        return Ok(bad(refusal));
    }
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO contacts AS k (user_id, workspace_id, kind, name, email, phone, address,
           organization_id, tags, notes, attributes)
         VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8::uuid, $9, $10, $11::jsonb)
         RETURNING {CONTACT_JSON}"
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(kind)
    .bind(name)
    .bind(trimmed(email))
    .bind(trimmed(phone))
    .bind(address.map(|a| a.to_string()))
    .bind(organization)
    .bind(&tags)
    .bind(notes)
    .bind(attributes.to_string())
    .fetch_one(db)
    .await?;
    Ok(Reply::ok(rows(&[text])?.remove(0)))
}

/// `GET /api/contacts/{id}`: the contact with the cases linked to it.
pub(crate) async fn get(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let s = scope_or_401!(principal);
    let db = state.db()?;
    let Some(mut contact) = find(db, &s, &id).await? else {
        return Ok(not_found());
    };
    // `casesLinkedTo('contact', id)`: the scope's own cases, no by-id skip.
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT ({CASE_JSON}::jsonb || jsonb_build_object('role', l.role))::text
         FROM case_links l JOIN cases c ON c.id = l.case_id
         WHERE l.entity_type = 'contact' AND l.entity_id = $4::uuid AND {}
         ORDER BY c.updated_at DESC LIMIT 200",
        s.rows("c")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(false)
    .bind(contact["id"].as_str().unwrap_or_default())
    .fetch_all(db)
    .await?;
    contact["cases"] = Value::Array(rows(&texts)?);
    Ok(Reply::ok(contact))
}

/// `PATCH /api/contacts/{id}`.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let kind = kind_member(&b)?;
    let name = member(&b, "name", 1, 300, false)?.flatten();
    let email = member(&b, "email", 0, 320, true)?;
    let phone = member(&b, "phone", 0, 50, true)?;
    let address = address_member(&b, true)?;
    let organization = member(&b, "organizationId", 0, usize::MAX, true)?;
    let tags = tags_member(&b)?;
    let notes = member(&b, "notes", 0, 20_000, true)?;
    let attributes = attributes_member(&b)?;
    let s = scope_or_401!(principal);
    let name = match name.map(js_trim) {
        Some("") => return Ok(bad("name cannot be empty")),
        other => other,
    };
    if !is_uuid(&id) {
        return Ok(not_found());
    }
    if let Some(refusal) = s.refuse_write()? {
        return Ok(refusal);
    }
    let db = state.db()?;
    // `body.organizationId || null`.
    let organization = organization.map(|o| o.filter(|o| !o.is_empty()));
    if let Some(org) = organization
        && let Some(refusal) = check_organization(db, &s, org, Some(&id)).await?
    {
        return Ok(bad(refusal));
    }
    if kind.is_some_and(|k| k != "organization") {
        let member: Option<i32> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT 1 FROM contacts k WHERE k.organization_id = $4::uuid AND {} LIMIT 1",
            s.rows("k")
        )))
        .bind(s.user)
        .bind(s.ws)
        .bind(false)
        .bind(&id)
        .fetch_optional(db)
        .await?;
        if member.is_some() {
            return Ok(bad("This organization still has people; move them first"));
        }
    }
    // Each `$n` with its "given" flag: Drizzle skips an `undefined` member.
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE contacts AS k SET
           kind = CASE WHEN $5 THEN $6 ELSE k.kind END,
           name = CASE WHEN $7 THEN $8 ELSE k.name END,
           email = CASE WHEN $9 THEN $10 ELSE k.email END,
           phone = CASE WHEN $11 THEN $12 ELSE k.phone END,
           address = CASE WHEN $13 THEN $14::jsonb ELSE k.address END,
           organization_id = CASE WHEN $15 THEN $16::uuid ELSE k.organization_id END,
           tags = CASE WHEN $17 THEN $18::text[] ELSE k.tags END,
           notes = CASE WHEN $19 THEN $20 ELSE k.notes END,
           attributes = CASE WHEN $21 THEN $22::jsonb ELSE k.attributes END,
           updated_at = date_trunc('milliseconds', clock_timestamp())
         WHERE k.id = $4::uuid AND {} RETURNING {CONTACT_JSON}",
        s.rows("k")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(s.admin)
    .bind(&id)
    .bind(kind.is_some())
    .bind(kind)
    .bind(name.is_some())
    .bind(name)
    .bind(email.is_some())
    .bind(email.and_then(trimmed))
    .bind(phone.is_some())
    .bind(phone.and_then(trimmed))
    .bind(address.is_some())
    .bind(address.clone().flatten().map(|a| a.to_string()))
    .bind(organization.is_some())
    .bind(organization.flatten())
    .bind(tags.is_some())
    .bind(tags.clone().unwrap_or_default())
    .bind(notes.is_some())
    .bind(notes.flatten())
    .bind(attributes.is_some())
    .bind(attributes.map(Value::to_string))
    .fetch_optional(db)
    .await?;
    Ok(match text {
        Some(t) => Reply::ok(rows(&[t])?.remove(0)),
        None => not_found(),
    })
}

/// `DELETE /api/contacts/{id}`: its people lose the organisation, the case
/// links to it go with it.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let s = scope_or_401!(principal);
    if !is_uuid(&id) {
        return Ok(not_found());
    }
    if let Some(refusal) = s.refuse_write()? {
        return Ok(refusal);
    }
    let mut tx = state.db()?.begin().await?;
    let deleted: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "DELETE FROM contacts k WHERE k.id = $4::uuid AND {} RETURNING k.id::text",
        s.rows("k")
    )))
    .bind(s.user)
    .bind(s.ws)
    .bind(s.admin)
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(deleted) = deleted else {
        return Ok(not_found());
    };
    sqlx::query(
        "UPDATE contacts SET organization_id = NULL, updated_at = date_trunc('milliseconds', clock_timestamp())
          WHERE organization_id = $1::uuid",
    )
    .bind(&deleted)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM case_links WHERE entity_type = 'contact' AND entity_id = $1::uuid")
        .bind(&deleted)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Reply::ok(json!({ "deleted": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => unreachable!(),
        }
    }

    #[test]
    fn tag_limits_apply_before_normalisation() {
        let tag = "😀".repeat(25);
        let valid = obj(json!({ "tags": vec![&tag; 20] }));
        assert_eq!(tags_member(&valid).unwrap(), Some(vec![tag.clone()]));
        for tags in [json!(vec!["x"; 21]), json!([format!("{tag} ")])] {
            assert!(tags_member(&obj(json!({ "tags": tags }))).is_err());
        }
    }

    #[test]
    fn bodies_normalise_like_node() {
        let b = obj(json!({ "tags": [" Client ", "client", "", "VIP"] }));
        assert_eq!(
            tags_member(&b).unwrap(),
            Some(vec!["client".into(), "vip".into()])
        );
        assert!(tags_member(&obj(json!({ "tags": [1] }))).is_err());
        let b = obj(json!({ "address": { "street": " ", "city": " Berlin " } }));
        assert_eq!(
            address_member(&b, false).unwrap(),
            Some(Some(json!({ "city": "Berlin" })))
        );
        let b = obj(json!({ "address": { "street": "  " } }));
        assert_eq!(address_member(&b, false).unwrap(), Some(None));
        assert!(address_member(&obj(json!({ "address": null })), false).is_err());
        assert_eq!(
            address_member(&obj(json!({ "address": null })), true).unwrap(),
            Some(None)
        );
        assert!(attributes_member(&obj(json!({ "attributes": { "a": 1 } }))).is_err());
        assert_eq!(trimmed(Some("  ")), None);
    }

    #[test]
    fn attribute_keys_of_any_length_pass_like_typebox_record() {
        // `t.Record(t.String({ maxLength: 100 }), …)`: TypeBox checks only
        // the values (`patternProperties: { "^(.*)$": … }`).
        let key = format!("{}x", "😀".repeat(50));
        let b = obj(json!({ "attributes": { (key): "v" } }));
        assert!(attributes_member(&b).unwrap().is_some());
    }

    #[test]
    fn space_scope_reads_the_space_and_checks_the_role() {
        let space = |role, archived| Scope {
            user: "u",
            ws: Some("s"),
            admin: true,
            space: Some((role, archived)),
        };
        assert_eq!(
            space("editor", false).rows("k"),
            "k.workspace_id = $2::uuid AND ($3 OR $1::uuid IS NOT NULL)"
        );
        assert!(space("guest", false).rows("k").ends_with(" AND FALSE"));
        assert!(space("editor", false).refuse_write().unwrap().is_none());
        for (role, archived, status) in [("viewer", false, 403), ("editor", true, 409)] {
            let r = space(role, archived).refuse_write().unwrap().unwrap();
            let res = axum::response::IntoResponse::into_response(r);
            assert_eq!(res.status().as_u16(), status, "{role}");
        }
        let personal = Scope {
            space: None,
            ..space("editor", false)
        };
        assert!(personal.rows("k").contains("k.user_id = $1::uuid"));
        assert!(personal.refuse_write().unwrap().is_none());
    }
}
