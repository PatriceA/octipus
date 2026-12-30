//! Dark SCIM 2.0 provisioning (src/api/routes/scim.ts), served only when
//! the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `scim` (plan item 3j-3b-8d; the joint
//! cutover c9764a53 flips it).
//!
//! Auth is a per-org bearer, matched against the system vault entry each
//! SCIM-enabled `org_sso_config` row names. Deactivation goes through
//! [`super::admin_lifecycle::set_user_active`], which closes the user's
//! sockets on the Rust gateway and stops their agents in this process.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::admin_lifecycle::{Outcome, set_user_active};
use super::notes::{body_object, rows};
use super::notifications::{js_parse_int, query_map};
use super::spaces::iso;
use crate::AppState;
use crate::pipeline::{Failure, Reply};

const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const LIST_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const ERROR_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
const ADMIN_GROUP_NAME: &str = "org_admin";

/// The `users` columns `scimUser` reads, as one JSON text.
fn user_json(alias: &str) -> String {
    format!(
        "json_build_object('id', {a}.id, 'username', {a}.username, 'email', {a}.email,
           'isActive', {a}.is_active, 'createdAt', {c}, 'updatedAt', {u})::text",
        a = alias,
        c = iso(&format!("{alias}.created_at")),
        u = iso(&format!("{alias}.updated_at")),
    )
}

/// `scimUser(row)`.
fn scim_user(row: &Value, active_override: Option<bool>) -> Value {
    let mut out = json!({
        "schemas": [USER_SCHEMA],
        "id": row["id"],
        "userName": row["username"],
        "active": active_override.map_or_else(|| row["isActive"].clone(), Value::Bool),
        "meta": {
            "resourceType": "User",
            "created": row["createdAt"],
            "lastModified": row["updatedAt"],
        },
    });
    // `row.email ? [...] : undefined`: an empty string is no email either.
    if let Some(email) = row["email"].as_str().filter(|e| !e.is_empty()) {
        out["emails"] = json!([{ "value": email, "primary": true }]);
    }
    out
}

fn scim_error(status: StatusCode, detail: &str) -> Value {
    json!({ "schemas": [ERROR_SCHEMA], "status": status.as_u16().to_string(), "detail": detail })
}

fn refuse(status: StatusCode, detail: &str) -> Reply {
    Reply::status(status, scim_error(status, detail))
}

fn invalid_value(detail: &str) -> Reply {
    let mut body = scim_error(StatusCode::BAD_REQUEST, detail);
    body["scimType"] = json!("invalidValue");
    Reply::status(StatusCode::BAD_REQUEST, body)
}

fn unauthorized() -> Reply {
    refuse(StatusCode::UNAUTHORIZED, "Invalid bearer token")
}

fn not_found() -> Reply {
    refuse(StatusCode::NOT_FOUND, "User not found")
}

/// `assertLocalUsername`: the `InvalidUsernameError` message for a reserved name.
pub(crate) fn local_username_error(username: &str) -> Option<&'static str> {
    username
        .trim_start_matches(js::js_space)
        .starts_with('~')
        .then_some("Usernames may not start with \"~\": it marks members from other installs")
}

/// `String(value)` of a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n
            .as_f64()
            .map_or_else(|| n.to_string(), js::number_to_string),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

// ── body schemas (Elysia `t.Object`, checked before the handler) ────────

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn string_array(v: Option<&Value>) -> Result<(), Failure> {
    match v {
        Some(Value::Array(a)) if a.iter().all(Value::is_string) => Ok(()),
        _ => Err(invalid()),
    }
}

/// The `POST /Users` body: `(userName, active, emails)`.
type NewUser<'a> = (&'a str, Option<bool>, Option<&'a Vec<Value>>);

fn new_user(b: &Map<String, Value>) -> Result<NewUser<'_>, Failure> {
    string_array(b.get("schemas"))?;
    let user_name = match b.get("userName") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return Err(invalid()),
    };
    let active = match b.get("active") {
        None => None,
        Some(Value::Bool(v)) => Some(*v),
        Some(_) => return Err(invalid()),
    };
    let emails = match b.get("emails") {
        None => None,
        Some(Value::Array(a)) => {
            let ok = a.iter().all(|e| {
                e.as_object().is_some_and(|o| {
                    o.get("value").is_some_and(Value::is_string)
                        && o.get("primary").is_none_or(Value::is_boolean)
                })
            });
            if !ok {
                return Err(invalid());
            }
            Some(a)
        }
        Some(_) => return Err(invalid()),
    };
    Ok((user_name, active, emails))
}

/// The `PATCH /Users/{id}` body's `Operations`.
fn operations(b: &Map<String, Value>) -> Result<&Vec<Value>, Failure> {
    string_array(b.get("schemas"))?;
    let Some(Value::Array(ops)) = b.get("Operations") else {
        return Err(invalid());
    };
    let ok = ops.iter().all(|op| {
        op.as_object().is_some_and(|o| {
            o.get("op").is_some_and(Value::is_string) && o.get("path").is_none_or(Value::is_string)
        })
    });
    if ok { Ok(ops) } else { Err(invalid()) }
}

// ── the bearer and the org ───────────────────────────────────────────────

/// `resolveOrgFromBearer`: the org whose SCIM vault entry equals the bearer.
async fn org_of(state: &AppState, headers: &HeaderMap) -> Result<Option<String>, Failure> {
    let Some(token) = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(js::trim)
        .filter(|t| !t.is_empty())
    else {
        return Ok(None);
    };
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let enabled: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT org_id::text, scim_token_vault_ref FROM org_sso_config WHERE scim_enabled = true",
    )
    .fetch_all(&native.db)
    .await?;
    let keys = native.vault_keys().await?;
    for (org_id, reference) in enabled {
        let Some(reference) = reference.filter(|r| !r.is_empty()) else {
            continue;
        };
        // `.catch(() => null)`: an unreadable entry matches nothing.
        let stored = super::vault::get_by_name(&native.db, &keys, "system", &reference)
            .await
            .ok()
            .flatten();
        if stored
            .is_some_and(|s| subtle::ConstantTimeEq::ct_eq(s.as_bytes(), token.as_bytes()).into())
        {
            return Ok(Some(org_id));
        }
    }
    Ok(None)
}

/// A local member of `org` (`isOrgMember`).
async fn is_org_member(db: &PgPool, org: &str, user: &str) -> Result<bool, Failure> {
    let row: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM org_members m INNER JOIN users u ON (u.id = m.user_id AND u.kind = 'local')
         WHERE m.org_id = $1::uuid AND m.user_id = $2::uuid LIMIT 1",
    )
    .bind(org)
    .bind(user)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// Whether `user` belongs to another org than `org`.
async fn in_other_org(db: &PgPool, org: &str, user: &str) -> Result<bool, Failure> {
    let row: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM org_members WHERE user_id = $1::uuid AND org_id <> $2::uuid LIMIT 1",
    )
    .bind(user)
    .bind(org)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

/// `deprovision`: deactivate the account unless another org still holds it;
/// DELETE (or another org) drops this org's membership. Returns whether only
/// the membership went.
async fn deprovision(
    state: &Arc<AppState>,
    db: &PgPool,
    org: &str,
    user: &str,
    delete: bool,
) -> Result<bool, Failure> {
    let other = in_other_org(db, org, user).await?;
    if !other {
        set_user_active(state, db, user, false, None, &format!("scim:{org}")).await?;
    }
    if other || delete {
        let mut tx = db.begin().await?;
        let left: Option<String> = sqlx::query_scalar(
            "DELETE FROM org_members WHERE org_id = $1::uuid AND user_id = $2::uuid
             RETURNING user_id::text",
        )
        .bind(org)
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(left) = left {
            crate::selected_skills::left_org(&mut tx, org, &left).await?;
        }
        tx.commit().await?;
    }
    Ok(other)
}

/// One local member of `org` by id, as `user_json` text.
async fn member_row(db: &PgPool, org: &str, id: &str) -> Result<Option<Value>, Failure> {
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM users u INNER JOIN org_members m
           ON (m.user_id = u.id AND m.org_id = $1::uuid AND u.kind = 'local')
         WHERE u.id = $2::uuid LIMIT 1",
        user_json("u")
    )))
    .bind(org)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&row.into_iter().collect::<Vec<_>>())?.pop())
}

async fn user_row(db: &PgPool, id: &str) -> Result<Option<Value>, Failure> {
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM users u WHERE u.id = $1::uuid LIMIT 1",
        user_json("u")
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(rows(&row.into_iter().collect::<Vec<_>>())?.pop())
}

// ── handlers ─────────────────────────────────────────────────────────────

/// `startIndex` / `count` as a SQL bound: `NaN` or out of range is the 500
/// Postgres gives Node for it.
fn bound(n: f64) -> Result<i64, Failure> {
    if n.is_finite() && n.abs() < 9.2e18 {
        // `n` is integral (parseInt) and within i64.
        #[allow(clippy::cast_possible_truncation)]
        Ok(n as i64)
    } else {
        Err(Failure::internal(format!("invalid SQL bound {n}")))
    }
}

/// `GET /api/scim/v2/Users?startIndex&count&filter` (`filter` is ignored).
pub(crate) async fn list_users(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let Some(org) = org_of(&state, &headers).await? else {
        return Ok(unauthorized());
    };
    let db = state.db()?;
    let q = query_map(raw.as_deref());
    let given = |k: &str| q.get(k).filter(|v| !v.is_empty());
    let start = given("startIndex").map_or(Some(1.0), |v| js_parse_int(v).map(|n| n.max(1.0)));
    let count = given("count").map_or(Some(100.0), |v| {
        js_parse_int(v).map(|n| n.clamp(0.0, 200.0))
    });
    let start = bound(start.unwrap_or(f64::NAN))?;
    let count = bound(count.unwrap_or(f64::NAN))?;
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM users u INNER JOIN org_members m
           ON (m.user_id = u.id AND m.org_id = $1::uuid AND u.kind = 'local')
         ORDER BY m.joined_at, m.user_id
         LIMIT $2 OFFSET $3",
        user_json("u")
    )))
    .bind(&org)
    .bind(count)
    .bind(start - 1)
    .fetch_all(db)
    .await?;
    let resources: Vec<Value> = rows(&texts)?.iter().map(|r| scim_user(r, None)).collect();
    Ok(Reply::ok(json!({
        "schemas": [LIST_SCHEMA],
        "totalResults": resources.len(),
        "startIndex": start,
        "itemsPerPage": resources.len(),
        "Resources": resources,
    })))
}

/// `GET /api/scim/v2/Users/{id}`.
pub(crate) async fn get_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(org) = org_of(&state, &headers).await? else {
        return Ok(unauthorized());
    };
    Ok(match member_row(state.db()?, &org, &id).await? {
        Some(row) => Reply::ok(scim_user(&row, None)),
        None => not_found(),
    })
}

/// `POST /api/scim/v2/Users`: upsert by `userName` within the token's org.
pub(crate) async fn create_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let (user_name, active, emails) = new_user(&body)?;
    let Some(org) = org_of(&state, &headers).await? else {
        return Ok(unauthorized());
    };
    let db = state.db()?;
    let email = emails.and_then(|list| {
        list.iter()
            .find(|e| e["primary"] == Value::Bool(true))
            .or_else(|| list.first())
            .and_then(|e| e["value"].as_str())
    });
    if let Some(message) = local_username_error(user_name) {
        return Ok(invalid_value(message));
    }
    let existing: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM users u WHERE u.username = $1 LIMIT 1",
        user_json("u")
    )))
    .bind(user_name)
    .fetch_optional(db)
    .await?;
    if let Some(text) = existing {
        let row = rows(&[text])?.pop().unwrap_or(Value::Null);
        let id = row["id"].as_str().unwrap_or_default().to_owned();
        if !is_org_member(db, &org, &id).await? {
            let mut body = scim_error(StatusCode::CONFLICT, "userName is already taken");
            body["scimType"] = json!("uniqueness");
            return Ok(Reply::status(StatusCode::CONFLICT, body));
        }
        return Ok(Reply::status(StatusCode::OK, scim_user(&row, None)));
    }
    // One transaction: no user without its membership.
    let mut tx = db.begin().await?;
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO users AS u (username, email, is_active, deactivated_by, is_admin, password_hash)
         VALUES ($1, $2, $3, $4, false, NULL) RETURNING {}",
        user_json("u")
    )))
    .bind(user_name)
    .bind(email)
    .bind(active.unwrap_or(true))
    .bind((active == Some(false)).then(|| format!("scim:{org}")))
    .fetch_one(&mut *tx)
    .await?;
    let row = rows(&[text])?.pop().unwrap_or(Value::Null);
    sqlx::query(
        "INSERT INTO org_members (org_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'member')
         ON CONFLICT DO NOTHING",
    )
    .bind(&org)
    .bind(row["id"].as_str())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Reply::status(StatusCode::CREATED, scim_user(&row, None)))
}

/// `PATCH /api/scim/v2/Users/{id}`: `active`, `userName`, `emails`.
pub(crate) async fn patch_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let body = body_object(&bytes)?;
    let ops = operations(&body)?;
    let Some(org) = org_of(&state, &headers).await? else {
        return Ok(unauthorized());
    };
    let db = state.db()?;
    let member: Option<(bool, Option<String>)> = sqlx::query_as(
        "SELECT u.is_admin, u.password_hash FROM users u INNER JOIN org_members m
           ON (m.user_id = u.id AND m.org_id = $1::uuid AND u.kind = 'local')
         WHERE u.id = $2::uuid LIMIT 1",
    )
    .bind(&org)
    .bind(&id)
    .fetch_optional(db)
    .await?;
    let Some((is_admin, password_hash)) = member else {
        return Ok(not_found());
    };

    // Every op collapses to a field → value set, then one UPDATE: replaying
    // the same Operations gives the same end state.
    let mut username: Option<String> = None;
    let mut email: Option<Option<String>> = None;
    let mut active: Option<bool> = None;
    for op in ops {
        let kind = op["op"].as_str().unwrap_or_default().to_lowercase();
        if kind != "replace" && kind != "add" {
            continue;
        }
        let value = &op["value"];
        match op["path"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "active" => active = Some(js::truthy(value)),
            "username" => {
                let name = if op.get("value").is_some() {
                    js_string(value)
                } else {
                    "undefined".to_owned()
                };
                if let Some(message) = local_username_error(&name) {
                    return Ok(invalid_value(message));
                }
                username = Some(name);
            }
            "emails" => {
                if let Value::Array(list) = value {
                    email = Some(patched_email(list)?);
                }
            }
            _ => {}
        }
    }
    let patching = username.is_some() || email.is_some();

    // userName and email identify the account install-wide: only an account
    // that is this org's alone (`isOrgOwned`) may be rewritten. Checked
    // before any write.
    if patching && (is_admin || password_hash.is_some() || in_other_org(db, &org, &id).await?) {
        return Ok(refuse(
            StatusCode::FORBIDDEN,
            "userName and emails of an account managed outside this organization cannot be changed",
        ));
    }

    let source = format!("scim:{org}");
    let mut left_org = false;
    match active {
        Some(true) => {
            if set_user_active(&state, db, &id, true, None, &source).await? == Outcome::Refused {
                return Ok(refuse(
                    StatusCode::CONFLICT,
                    "User was deactivated outside this organization and cannot be re-activated by SCIM",
                ));
            }
        }
        Some(false) => left_org = deprovision(&state, db, &org, &id, false).await?,
        None => {}
    }

    if patching {
        sqlx::query(
            "UPDATE users SET username = coalesce($2, username),
               email = CASE WHEN $3 THEN $4 ELSE email END, updated_at = now()
             WHERE id = $1::uuid",
        )
        .bind(&id)
        .bind(&username)
        .bind(email.is_some())
        .bind(email.flatten())
        .execute(db)
        .await?;
    }

    let refreshed = user_row(db, &id)
        .await?
        .ok_or_else(|| Failure::internal("SCIM user vanished during PATCH"))?;
    // A user who still belongs to another org is only removed from this one;
    // to this org's IdP they are deactivated all the same.
    Ok(Reply::ok(scim_user(&refreshed, left_org.then_some(false))))
}

/// `v.find((e) => e.primary)?.value ?? v[0]?.value ?? null`.
fn patched_email(list: &[Value]) -> Result<Option<String>, Failure> {
    // `e.primary` of a null element is Node's TypeError (500).
    if list.iter().any(Value::is_null) {
        return Err(Failure::internal(
            "Cannot read properties of null (reading 'primary')",
        ));
    }
    let value_of = |e: &Value| match &e["value"] {
        Value::Null => None,
        v => Some(v.clone()),
    };
    let picked = list
        .iter()
        .find(|e| js::truthy(&e["primary"]))
        .and_then(value_of)
        .or_else(|| list.first().and_then(value_of));
    match picked {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        // ponytail: a number or boolean is written as Postgres casts the
        // parameter; an object or array never reaches a real IdP's PATCH.
        Some(v @ (Value::Number(_) | Value::Bool(_))) => Ok(Some(js_string(&v))),
        Some(_) => Err(Failure::internal("unsupported SCIM email value")),
    }
}

/// `DELETE /api/scim/v2/Users/{id}`: deprovision; the user row stays.
pub(crate) async fn delete_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(org) = org_of(&state, &headers).await? else {
        return Ok(unauthorized());
    };
    let db = state.db()?;
    if !is_org_member(db, &org, &id).await? {
        return Ok(not_found());
    }
    deprovision(&state, db, &org, &id, true).await?;
    Ok(Reply::status(StatusCode::NO_CONTENT, Value::Null))
}

/// `GET /api/scim/v2/Groups`: the org's `org_admin` group.
pub(crate) async fn list_groups(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    let Some(org) = org_of(&state, &headers).await? else {
        return Ok(unauthorized());
    };
    let db = state.db()?;
    let exists: Option<String> =
        sqlx::query_scalar("SELECT id::text FROM organizations WHERE id = $1::uuid LIMIT 1")
            .bind(&org)
            .fetch_optional(db)
            .await?;
    let Some(org_id) = exists else {
        return Ok(refuse(StatusCode::NOT_FOUND, "Org not found"));
    };
    let admins: Vec<(String, String)> = sqlx::query_as(
        "SELECT u.id::text, u.username FROM org_members m INNER JOIN users u ON u.id = m.user_id
         WHERE (m.org_id = $1::uuid AND m.role = 'org_admin')",
    )
    .bind(&org)
    .fetch_all(db)
    .await?;
    Ok(Reply::ok(json!({
        "schemas": [LIST_SCHEMA],
        "totalResults": 1,
        "Resources": [{
            "schemas": [GROUP_SCHEMA],
            "id": format!("{org_id}:{ADMIN_GROUP_NAME}"),
            "displayName": ADMIN_GROUP_NAME,
            "members": admins.iter().map(|(id, name)| json!({ "value": id, "display": name })).collect::<Vec<_>>(),
            "meta": { "resourceType": "Group" },
        }],
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_follow_the_route_schemas() {
        let obj = |v: Value| v.as_object().cloned().unwrap();
        let ok = obj(
            json!({ "schemas": [USER_SCHEMA], "userName": "x", "emails": [{ "value": "a@b" }] }),
        );
        assert_eq!(new_user(&ok).unwrap().0, "x");
        for bad in [
            json!({ "schemas": [USER_SCHEMA], "active": true }),
            json!({ "schemas": [USER_SCHEMA], "userName": "" }),
            json!({ "userName": "x" }),
            json!({ "schemas": [USER_SCHEMA], "userName": "x", "active": null }),
            json!({ "schemas": [USER_SCHEMA], "userName": "x", "emails": [{ "primary": true }] }),
        ] {
            assert!(new_user(&obj(bad)).is_err());
        }
        assert!(operations(&obj(json!({ "Operations": "x" }))).is_err());
        assert!(
            operations(&obj(
                json!({ "schemas": [], "Operations": [{ "path": "active" }] })
            ))
            .is_err()
        );
        assert!(
            operations(&obj(
                json!({ "schemas": [], "Operations": [{ "op": "add" }] })
            ))
            .is_ok()
        );
    }

    #[test]
    fn email_patch_falls_back_and_clears_like_node() {
        assert_eq!(patched_email(&[]).unwrap(), None);
        assert_eq!(
            patched_email(&[
                json!({ "value": "first@example.test" }),
                json!({ "primary": true, "value": null }),
            ])
            .unwrap(),
            Some("first@example.test".to_owned())
        );
        for value in [json!(false), json!(0), json!("")] {
            assert_eq!(
                patched_email(&[
                    json!({ "value": "fallback" }),
                    json!({ "primary": true, "value": value })
                ])
                .unwrap(),
                Some(js_string(&value)),
                "false, zero and empty string are values, not nullish fallbacks"
            );
        }
        assert!(patched_email(&[json!({ "value": "valid" }), Value::Null]).is_err());
    }

    #[test]
    fn values_convert_like_javascript() {
        assert!(local_username_error(" \u{feff}~bob").is_some());
        assert!(local_username_error("bob~").is_none());
        assert_eq!(js_string(&json!(1.0)), "1");
        assert_eq!(js_string(&json!([1, null, "a"])), "1,,a");
        assert_eq!(
            patched_email(&[
                json!({ "value": "a" }),
                json!({ "value": "b", "primary": 1 })
            ])
            .unwrap(),
            Some("b".into())
        );
        assert_eq!(patched_email(&[json!({ "primary": true })]).unwrap(), None);
        assert!(patched_email(&[Value::Null]).is_err());
        assert!(bound(f64::NAN).is_err());
        assert_eq!(bound(5.0).unwrap(), 5);
    }
}
