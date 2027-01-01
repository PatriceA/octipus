//! `/api/admin/orgs/**` (`orgAdminRoutes`, src/api/routes/orgs.ts) over the
//! org operations of `OrgWorkspaceManager` (src/security/orgs.ts): orgs,
//! members, the org's models and skills, SSO settings and usage. Admins
//! only.
//!
//! Native-safe (consistency audit, docs/handoffs/90cc9997.md, MOVE-WITH-3j
//! done): no Node cache holds these rows; SCIM and SAML read them from the
//! database on each request. A non-uuid id reaches Postgres as a uuid cast
//! and answers its 500, as Node's queries do.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::rows;
use super::notifications::query_map;
use super::spaces::iso;
use super::workspaces::{body, checked_name, coded, slug_ok, string};
use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn denied(principal: &Principal) -> Option<Reply> {
    admin_denied(principal).map(|(status, body)| Reply::status(status, body))
}

fn admin_id(principal: &Principal) -> &str {
    principal.user.as_ref().map_or("", |u| u.id.as_str())
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn one(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// An `organizations` row on alias `o` as Drizzle returns it.
fn org_json() -> String {
    format!(
        "json_build_object('id', o.id, 'slug', o.slug, 'name', o.name, 'createdBy', o.created_by,
           'metadata', o.metadata, 'createdAt', {}, 'updatedAt', {})::text",
        iso("o.created_at"),
        iso("o.updated_at")
    )
}

/// A `model_config` row on alias `m` (every column, Drizzle's keys).
fn model_json() -> String {
    format!(
        "json_build_object('id', m.id, 'name', m.name, 'provider', m.provider, 'modelId', m.model_id,
           'endpoint', m.endpoint, 'apiKeyRef', m.api_key_ref, 'orgId', m.org_id,
           'ownerUserId', m.owner_user_id, 'maxTokens', m.max_tokens, 'contextWindow', m.context_window,
           'supportsVision', m.supports_vision, 'supportsAudioInput', m.supports_audio_input,
           'supportsTools', m.supports_tools, 'supportsStreaming', m.supports_streaming,
           'defaultTemperature', m.default_temperature, 'defaultTopP', m.default_top_p,
           'defaultMaxTokens', m.default_max_tokens, 'topics', m.topics, 'priority', m.priority,
           'topicRoles', m.topic_roles, 'costPerInputToken', m.cost_per_input_token,
           'costPerOutputToken', m.cost_per_output_token, 'isEnabled', m.is_enabled,
           'isDefault', m.is_default, 'metadata', m.metadata,
           'createdAt', {}, 'updatedAt', {})::text",
        iso("m.created_at"),
        iso("m.updated_at")
    )
}

/// A `skills` row on alias `s` (every column, Drizzle's keys; the vector
/// as its number array).
fn skill_json() -> String {
    format!(
        "json_build_object('id', s.id, 'name', s.name, 'category', s.category,
           'description', s.description, 'content', s.content, 'principles', s.principles,
           'bestPractices', s.best_practices, 'antiPatterns', s.anti_patterns,
           'frameworks', s.frameworks, 'isSystem', s.is_system, 'userId', s.user_id,
           'orgId', s.org_id, 'workspaceId', s.workspace_id, 'triggers', s.triggers,
           'descriptionEmbedding', (s.description_embedding::text)::json,
           'descriptionHash', s.description_hash, 'alwaysInject', s.always_inject,
           'lastUsedAt', {}, 'usageCount', s.usage_count, 'archivedAt', {},
           'curationNotes', s.curation_notes, 'ownerEditedAt', {},
           'createdAt', {}, 'updatedAt', {})::text",
        iso("s.last_used_at"),
        iso("s.archived_at"),
        iso("s.owner_edited_at"),
        iso("s.created_at"),
        iso("s.updated_at")
    )
}

/// An `org_sso_config` row on alias `c`.
fn sso_json() -> String {
    format!(
        "json_build_object('orgId', c.org_id, 'samlEnabled', c.saml_enabled,
           'samlEntityId', c.saml_entity_id, 'samlSsoUrl', c.saml_sso_url,
           'samlX509Cert', c.saml_x509_cert, 'samlAttributeMap', c.saml_attribute_map,
           'scimEnabled', c.scim_enabled, 'scimTokenVaultRef', c.scim_token_vault_ref,
           'metadata', c.metadata, 'createdAt', {}, 'updatedAt', {})::text",
        iso("c.created_at"),
        iso("c.updated_at")
    )
}

/// `auditRepository.log` of an org change (`settings_changed`).
async fn audit(db: &PgPool, actor: &str, org: &str, details: &Value) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'settings_changed', 'organization', $2, $3::jsonb)",
    )
    .bind(actor)
    .bind(org)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

// ── Orgs ─────────────────────────────────────────────────────────────────

/// `GET /api/admin/orgs`: `listAllAdmin` (no `ORDER BY`, as Node).
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM organizations o",
        org_json()
    )))
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "orgs": rows(&texts)? })))
}

/// `POST /api/admin/orgs`: `createOrg`, the creator its first `org_admin`.
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let slug = string(&b, "slug", 1, 32, true)?.unwrap_or_default();
    let name = string(&b, "name", 1, 120, true)?.unwrap_or_default();
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    if !slug_ok(slug) {
        return Ok(coded(
            StatusCode::BAD_REQUEST,
            "slug must be lowercase alphanumerics + hyphens (max 32 chars)",
            "invalid_slug",
        ));
    }
    let name = match checked_name(name) {
        Ok(n) => n,
        Err(reply) => return Ok(reply),
    };
    let actor = admin_id(&principal);
    let db = state.db()?;
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM organizations WHERE slug = $1)")
            .bind(slug)
            .fetch_one(db)
            .await?;
    if taken {
        return Ok(coded(
            StatusCode::CONFLICT,
            &format!("organization slug \"{slug}\" already exists"),
            "slug_conflict",
        ));
    }
    // One transaction: a failed member insert must not leave an org with no
    // admin. A concurrent create of the same slug loses at the unique index
    // and gets the same 409 as the pre-check (Node answers that race 500).
    let mut tx = db.begin().await?;
    let inserted = sqlx::query_as::<_, (String, String)>(AssertSqlSafe(format!(
        "INSERT INTO organizations AS o (slug, name, created_by) VALUES ($1, $2, $3::uuid)
         RETURNING o.id::text, {}",
        org_json()
    )))
    .bind(slug)
    .bind(name)
    .bind(actor)
    .fetch_one(&mut *tx)
    .await;
    let (id, text) = match inserted {
        Ok(row) => row,
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Ok(coded(
                StatusCode::CONFLICT,
                &format!("organization slug \"{slug}\" already exists"),
                "slug_conflict",
            ));
        }
        Err(e) => return Err(e.into()),
    };
    sqlx::query(
        "INSERT INTO org_members (org_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'org_admin')",
    )
    .bind(&id)
    .bind(actor)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    audit(
        db,
        actor,
        &id,
        &json!({ "event": "org_created", "slug": slug, "name": name }),
    )
    .await?;
    let org = one(Some(text))?.unwrap_or(Value::Null);
    Ok(Reply::status(StatusCode::CREATED, org))
}

// ── Members ──────────────────────────────────────────────────────────────

/// `GET /api/admin/orgs/{id}/members`: `listMembers` with usernames.
pub(crate) async fn members(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('orgId', m.org_id, 'userId', m.user_id, 'role', m.role,
             'joinedAt', {},
             'username', COALESCE(u.username, '(unknown:' || left(m.user_id::text, 8) || ')'))::text
         FROM org_members m LEFT JOIN users u ON u.id = m.user_id WHERE m.org_id = $1::uuid",
        iso("m.joined_at")
    )))
    .bind(&org)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "members": rows(&texts)? })))
}

fn member_json() -> String {
    format!(
        "json_build_object('orgId', m.org_id, 'userId', m.user_id, 'role', m.role, 'joinedAt', {})::text",
        iso("m.joined_at")
    )
}

/// `POST /api/admin/orgs/{id}/members`: `addMember`, idempotent.
pub(crate) async fn add_member(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let user = string(&b, "userId", 0, usize::MAX, true)?.unwrap_or_default();
    let role = match b.get("role") {
        None => "member",
        Some(Value::String(r)) if r == "member" || r == "org_admin" => r.as_str(),
        Some(_) => return Err(invalid()),
    };
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let known: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM organizations WHERE id = $1::uuid)")
            .bind(&org)
            .fetch_one(db)
            .await?;
    if !known {
        return Ok(coded(
            StatusCode::NOT_FOUND,
            &format!("organization {org} not found"),
            "org_not_found",
        ));
    }
    // Only a local account joins an org (S7).
    let local: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1::uuid AND kind = 'local')",
    )
    .bind(user)
    .fetch_one(db)
    .await?;
    if !local {
        return Ok(coded(
            StatusCode::NOT_FOUND,
            &format!("user {user} not found"),
            "user_not_found",
        ));
    }
    // Idempotent under concurrency too: the primary key decides who adds the
    // row; a lost race returns the winner's row, without a second audit row.
    let inserted: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO org_members AS m (org_id, user_id, role) VALUES ($1::uuid, $2::uuid, $3)
         ON CONFLICT (org_id, user_id) DO NOTHING RETURNING {}",
        member_json()
    )))
    .bind(&org)
    .bind(user)
    .bind(role)
    .fetch_optional(db)
    .await?;
    let Some(row) = inserted else {
        let existing: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {} FROM org_members m WHERE m.org_id = $1::uuid AND m.user_id = $2::uuid LIMIT 1",
            member_json()
        )))
        .bind(&org)
        .bind(user)
        .fetch_optional(db)
        .await?;
        return Ok(Reply::status(
            StatusCode::CREATED,
            one(existing)?.unwrap_or(Value::Null),
        ));
    };
    audit(
        db,
        admin_id(&principal),
        &org,
        &json!({ "event": "member_added", "targetUserId": user, "role": role }),
    )
    .await?;
    Ok(Reply::status(
        StatusCode::CREATED,
        one(Some(row))?.unwrap_or(Value::Null),
    ))
}

/// `DELETE /api/admin/orgs/{id}/members/{userId}`: `removeMember`.
pub(crate) async fn remove_member(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((org, user)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let db = state.db()?;
    let mut tx = db.begin().await?;
    let removed: Option<String> = sqlx::query_scalar(
        "DELETE FROM org_members WHERE org_id = $1::uuid AND user_id = $2::uuid
         RETURNING user_id::text",
    )
    .bind(&org)
    .bind(&user)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(left) = removed else {
        return Ok(error(StatusCode::NOT_FOUND, "Membership not found"));
    };
    crate::selected_skills::left_org(&mut tx, &org, &left).await?;
    tx.commit().await?;
    audit(
        db,
        admin_id(&principal),
        &org,
        &json!({ "event": "member_removed", "targetUserId": user }),
    )
    .await?;
    Ok(Reply::ok(json!({ "removed": true })))
}

// ── Models and skills ────────────────────────────────────────────────────

/// `(table, alias, row json, missing message)` of an org-shared resource.
struct Shared {
    table: &'static str,
    alias: &'static str,
    json: fn() -> String,
    missing: &'static str,
    /// `skills.id` is text; `model_config.id` a uuid.
    cast: &'static str,
}

const MODELS: Shared = Shared {
    table: "model_config",
    alias: "m",
    json: model_json,
    missing: "Model not found",
    cast: "::uuid",
};

const SKILLS: Shared = Shared {
    table: "skills",
    alias: "s",
    json: skill_json,
    missing: "Skill not found",
    cast: "",
};

/// Set (`Some(org)`) or clear the org of one row; its view when it exists. Who
/// no longer has a skill by it loses their choices of it.
async fn set_org(
    db: &PgPool,
    r: &Shared,
    id: &str,
    org: Option<&str>,
) -> Result<Option<String>, Failure> {
    let mut tx = db.begin().await?;
    let had: Option<crate::selected_skills::Had> = if r.table == SKILLS.table {
        sqlx::query_as(
            "SELECT id, name, user_id::text AS owner, org_id::text AS org FROM skills
              WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
    } else {
        None
    };
    let view: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE {} AS {} SET org_id = $2::uuid WHERE {}.id = $1{} RETURNING {}",
        r.table,
        r.alias,
        r.alias,
        r.cast,
        (r.json)()
    )))
    .bind(id)
    .bind(org)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(view) = view else {
        return Ok(None);
    };
    if let Some(had) = had {
        crate::selected_skills::drop_lost(&mut tx, &[had], None, None).await?;
    }
    tx.commit().await?;
    Ok(Some(view))
}

async fn assign(
    state: &AppState,
    principal: &Principal,
    r: &Shared,
    key: &str,
    org: &str,
    bytes: &Bytes,
) -> Result<Reply, Failure> {
    let b = body(bytes)?;
    let id = string(&b, key, 0, usize::MAX, true)?.unwrap_or_default();
    if let Some(reply) = denied(principal) {
        return Ok(reply);
    }
    match set_org(state.db()?, r, id, Some(org)).await? {
        Some(text) => Ok(Reply::ok(one(Some(text))?.unwrap_or(Value::Null))),
        None => Ok(error(StatusCode::NOT_FOUND, r.missing)),
    }
}

async fn unassign(
    state: &AppState,
    principal: &Principal,
    r: &Shared,
    id: &str,
) -> Result<Reply, Failure> {
    if let Some(reply) = denied(principal) {
        return Ok(reply);
    }
    match set_org(state.db()?, r, id, None).await? {
        Some(_) => Ok(Reply::ok(json!({ "removed": true }))),
        None => Ok(error(StatusCode::NOT_FOUND, r.missing)),
    }
}

/// `POST /api/admin/orgs/{id}/models`.
pub(crate) async fn add_model(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    assign(&state, &principal, &MODELS, "modelId", &org, &bytes).await
}

/// `DELETE /api/admin/orgs/{id}/models/{modelId}`.
pub(crate) async fn remove_model(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((_org, id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    unassign(&state, &principal, &MODELS, &id).await
}

/// `POST /api/admin/orgs/{id}/skills`.
pub(crate) async fn add_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let id = string(&b, "skillId", 0, usize::MAX, true)?.unwrap_or_default();
    if let Some(reply) = denied(&principal) {
        return Ok(reply);
    }
    let of_workspace: Option<bool> =
        sqlx::query_scalar("SELECT workspace_id IS NOT NULL FROM skills WHERE id = $1")
            .bind(id)
            .fetch_optional(state.db()?)
            .await?;
    if of_workspace == Some(true) {
        return Ok(error(
            StatusCode::CONFLICT,
            "This skill applies to one workspace. Make it apply to every workspace before sharing it.",
        ));
    }
    assign(&state, &principal, &SKILLS, "skillId", &org, &bytes).await
}

/// `DELETE /api/admin/orgs/{id}/skills/{skillId}`.
pub(crate) async fn remove_skill(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((_org, id)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    unassign(&state, &principal, &SKILLS, &id).await
}

// ── SSO ──────────────────────────────────────────────────────────────────

/// `GET /api/admin/orgs/{id}/sso`: the row, or the disabled defaults.
pub(crate) async fn sso(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM org_sso_config c WHERE c.org_id = $1::uuid LIMIT 1",
        sso_json()
    )))
    .bind(&org)
    .fetch_optional(state.db()?)
    .await?;
    Ok(Reply::ok(one(row)?.unwrap_or_else(|| {
        json!({
            "orgId": org,
            "samlEnabled": false,
            "samlEntityId": null,
            "samlSsoUrl": null,
            "samlX509Cert": null,
            "samlAttributeMap": {},
            "scimEnabled": false,
            "scimTokenVaultRef": null,
        })
    })))
}

/// `PATCH /api/admin/orgs/{id}/sso`: upsert; an omitted optional is null.
pub(crate) async fn set_sso(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body(&bytes)?;
    let flag = |key: &str| b.get(key).and_then(Value::as_bool).ok_or_else(invalid);
    let saml_enabled = flag("samlEnabled")?;
    let scim_enabled = flag("scimEnabled")?;
    let text = |key: &str| string(&b, key, 0, usize::MAX, false);
    let entity = text("samlEntityId")?;
    let sso_url = text("samlSsoUrl")?;
    let cert = text("samlX509Cert")?;
    let token_ref = text("scimTokenVaultRef")?;
    let map = match b.get("samlAttributeMap") {
        None => Value::Object(Map::new()),
        Some(Value::Object(m)) if m.values().all(Value::is_string) => Value::Object(m.clone()),
        Some(_) => return Err(invalid()),
    };
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let row: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO org_sso_config AS c (org_id, saml_enabled, saml_entity_id, saml_sso_url,
             saml_x509_cert, saml_attribute_map, scim_enabled, scim_token_vault_ref, updated_at)
         VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb, $7, $8, now())
         ON CONFLICT (org_id) DO UPDATE SET saml_enabled = EXCLUDED.saml_enabled,
             saml_entity_id = EXCLUDED.saml_entity_id, saml_sso_url = EXCLUDED.saml_sso_url,
             saml_x509_cert = EXCLUDED.saml_x509_cert, saml_attribute_map = EXCLUDED.saml_attribute_map,
             scim_enabled = EXCLUDED.scim_enabled, scim_token_vault_ref = EXCLUDED.scim_token_vault_ref,
             updated_at = EXCLUDED.updated_at
         RETURNING {}",
        sso_json()
    )))
    .bind(&org)
    .bind(saml_enabled)
    .bind(entity)
    .bind(sso_url)
    .bind(cert)
    .bind(map.to_string())
    .bind(scim_enabled)
    .bind(token_ref)
    .fetch_one(state.db()?)
    .await?;
    Ok(Reply::ok(one(Some(row))?.unwrap_or(Value::Null)))
}

// ── Usage ────────────────────────────────────────────────────────────────

/// `(model, input tokens, output tokens, cost, requests)` of a usage sum.
type UsageRow = (Option<String>, i32, i32, f64, i32);

/// `GET /api/admin/orgs/{id}/usage[?since=]`: the members' cost totals.
// ponytail: `since` is cast by Postgres (`timestamptz`), where Node parses
// it with `new Date`; both take the ISO strings clients send.
pub(crate) async fn usage(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(org): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    if let Some(r) = denied(&principal) {
        return Ok(r);
    }
    let since = q.get("since").filter(|s| !s.is_empty()).map(String::as_str);
    let db = state.db()?;
    let totals = |group: bool| {
        format!(
            "SELECT {}, COALESCE(SUM(c.input_tokens), 0)::int, COALESCE(SUM(c.output_tokens), 0)::int,
                 COALESCE(SUM(c.total_cost), 0)::float8, COUNT(*)::int
             FROM cost_log c JOIN org_members m ON m.user_id = c.user_id
             WHERE m.org_id = $1::uuid AND ($2::timestamptz IS NULL OR c.created_at >= $2::timestamptz){}",
            if group { "c.model_name" } else { "NULL::text" },
            if group { " GROUP BY c.model_name" } else { "" }
        )
    };
    let view = |r: &UsageRow, name: bool| {
        let mut m = Map::new();
        if name {
            m.insert("modelName".into(), json!(r.0));
        }
        m.insert("totalInputTokens".into(), json!(r.1));
        m.insert("totalOutputTokens".into(), json!(r.2));
        m.insert("totalCost".into(), js::number(r.3));
        m.insert("requestCount".into(), json!(r.4));
        Value::Object(m)
    };
    let sums: UsageRow = sqlx::query_as(AssertSqlSafe(totals(false)))
        .bind(&org)
        .bind(since)
        .fetch_one(db)
        .await?;
    let by_model: Vec<UsageRow> = sqlx::query_as(AssertSqlSafe(totals(true)))
        .bind(&org)
        .bind(since)
        .fetch_all(db)
        .await?;
    Ok(Reply::ok(json!({
        "stats": view(&sums, false),
        "byModel": by_model.iter().map(|r| view(r, true)).collect::<Vec<_>>(),
    })))
}
