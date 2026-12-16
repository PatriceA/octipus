//! `/api/vault` (src/api/routes/vault.ts) over the `Vault` service
//! (src/security/vault.ts) as SQL: list, create, update, rotate and delete
//! of the caller's credentials (an admin's also reach the system rows).
//! Ciphertext through [`octipus_security::vault::VaultKeys`], byte-compatible
//! with Node's, so either backend reads what the other wrote.
//!
//! Native-safe (consistency audit §4, vault): the only Node cache a vault
//! write reaches is the telephony provider (`resetTelephonyIfNeeded`), so
//! every request on one of the ten `TELEPHONY_SECRET_NAMES` is Node's until
//! the telephony port (4d). Node also keeps: Login writes (`credentialType:
//! login`, `PUT /{id}/login`), API connections and certificate inspection
//! (`PUT /{id}/api-connection`, `POST /{id}/api-certificate`; never routed
//! here), an `expiresAt` (JavaScript date parsing), a credential or workspace
//! id Postgres would refuse (Node's 500), a list that carries an API
//! connection or runs beside an operator connection file
//! (`readConnectionProfiles`), and the usual escaped paths, odd query strings
//! and non-JSON bodies.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use octipus_models::js;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{body_object, escapes_ok, opt_str, rows, utf16_len};
use super::notifications::{js_parse_int, query_map};
use super::persona::json_body;
use crate::AppState;
use crate::pipeline::workspace::is_uuid;
use crate::pipeline::{Failure, Native, Principal, Reply};

/// Secret names whose change resets Node's telephony provider (vault.ts:12-16).
const TELEPHONY_SECRET_NAMES: [&str; 10] = [
    "twilio_account_sid",
    "twilio_auth_token",
    "twilio_phone_number",
    "telnyx_api_key",
    "telnyx_connection_id",
    "telnyx_phone_number",
    "telnyx_public_key",
    "plivo_auth_id",
    "plivo_auth_token",
    "plivo_phone_number",
];

/// `RESERVED_SECRET_NAMES`.
const RESERVED: &str = "federation.identity";
const RESERVED_ERROR: &str = "This secret is reserved for the install itself";
const CREDENTIAL_TYPES: [&str; 7] = [
    "api_key",
    "oauth_token",
    "password",
    "login",
    "ssh_key",
    "certificate",
    "other",
];
const NOT_FOUND_OR_LOGIN: &str = "Credential not found or requires Login settings";

/// A vault row without its ciphertext, as Drizzle returns it.
const ROW_JSON: &str = r#"json_build_object('id', v.id, 'userId', v.user_id, 'scope', v.scope,
    'workspaceId', v.workspace_id, 'name', v.name, 'credentialType', v.credential_type,
    'keyVersion', v.key_version, 'description', v.description, 'tags', v.tags, 'metadata', v.metadata,
    'allowedTools', v.allowed_skills, 'allowedAgents', v.allowed_agents, 'isActive', v.is_active,
    'expiresAt', to_char(v.expires_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'lastAccessedAt', to_char(v.last_accessed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'accessCount', v.access_count,
    'createdAt', to_char(v.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(v.updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

/// `new Date()` as Node writes it: millisecond precision.
pub(crate) const NOW_MS: &str = "date_trunc('milliseconds', clock_timestamp())";

// ── hand-over ────────────────────────────────────────────────────────────

/// Requests whose body the route reads (`rest` follows `/api/vault`).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    match *method {
        Method::POST => rest.is_empty() || rest.ends_with("/rotate"),
        Method::PATCH => true,
        _ => false,
    }
}

/// The credential id of `/{id}` or `/{id}/rotate`.
fn id_of(rest: &str) -> Option<&str> {
    let r = rest.strip_prefix('/')?;
    Some(r.strip_suffix("/rotate").unwrap_or(r))
}

fn telephony(name: &str) -> bool {
    TELEPHONY_SECRET_NAMES.contains(&name)
}

/// Whether Node answers this request (see the module comment); decided
/// before the pipeline, on the request's shape only.
pub(crate) fn to_node(
    method: &Method,
    rest: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    if rest.contains('%') || query.is_some_and(|q| !escapes_ok(q)) {
        return true;
    }
    if rest.is_empty() && *method == Method::GET {
        let Some(q) = query else { return false };
        let pairs: Vec<(String, String)> = serde_urlencoded::from_str(q).unwrap_or_default();
        let mut keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        keys.sort_unstable();
        let repeated = keys.windows(2).any(|w| w[0] == w[1]);
        return repeated
            || pairs
                .iter()
                .any(|(k, v)| k == "workspaceId" && !v.is_empty() && !is_uuid(v));
    }
    if !rest.is_empty() && !id_of(rest).is_some_and(is_uuid) {
        return true;
    }
    if !reads_body(method, rest) {
        return false;
    }
    let Some(b) = json_body(headers, body) else {
        return true;
    };
    let Value::Object(b) = b else { return false };
    let s = |k: &str| b.get(k).and_then(Value::as_str);
    let expiry = s("expiresAt").is_some_and(|e| !e.is_empty());
    if !rest.is_empty() {
        return expiry;
    }
    expiry
        || s("credentialType") == Some("login")
        || s("name").is_some_and(telephony)
        || (s("scope") == Some("workspace") && s("workspaceId").is_some_and(|w| !is_uuid(w)))
}

/// After authentication: requests whose answer depends on what only Node
/// holds — a list beside API connections, a write to a telephony secret.
/// Anonymous requests stay here for the API guard's 401.
pub(crate) async fn node_scope(
    native: &Native,
    method: &Method,
    path: &str,
    principal: &Principal,
) -> bool {
    let Some(rest) = path.strip_prefix("/api/vault") else {
        return false;
    };
    let Some(user) = &principal.user else {
        return false;
    };
    let db = &native.db;
    if rest.is_empty() && *method == Method::GET {
        if connections_file_present(native).await {
            return true;
        }
        return sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM vault WHERE is_active AND metadata ? 'apiConnection'
               AND (user_id = $1 OR ($2 AND user_id = 'system')))",
        )
        .bind(&user.id)
        .bind(user.is_admin)
        .fetch_one(db)
        .await
        .unwrap_or(true);
    }
    let Some(id) = id_of(rest).filter(|id| is_uuid(id)) else {
        return false;
    };
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM vault WHERE id = $1::uuid AND name = ANY($2::text[]))",
    )
    .bind(id)
    .bind(TELEPHONY_SECRET_NAMES.as_slice())
    .fetch_one(db)
    .await
    .unwrap_or(true)
}

/// `readConnectionProfiles` reads `OCTIPUS_CONNECTIONS_FILE` or
/// `~/.octipus/credential-connections.json`; anything but "no such file"
/// (incl. an unknown home) leaves the list to Node.
async fn connections_file_present(native: &Native) -> bool {
    let env = native.settings().env();
    let path = match env
        .get("OCTIPUS_CONNECTIONS_FILE")
        .filter(|p| !p.is_empty())
    {
        Some(p) => std::path::PathBuf::from(p),
        None => match env.get("HOME").filter(|h| !h.is_empty()) {
            Some(h) => std::path::Path::new(h).join(".octipus/credential-connections.json"),
            None => return true,
        },
    };
    !matches!(tokio::fs::symlink_metadata(&path).await, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

// ── helpers ──────────────────────────────────────────────────────────────

/// `(user id, admin)`, or the route's own 401.
fn caller(p: &Principal) -> Result<(&str, bool), Reply> {
    match &p.user {
        Some(u) => Ok((&u.id, u.is_admin)),
        None => Err(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Not authenticated" }),
        )),
    }
}

macro_rules! caller_or_reply {
    ($p:expr) => {
        match caller(&$p) {
            Ok(c) => c,
            Err(reply) => return Ok(reply),
        }
    };
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// `inferScope(userId)`.
pub(crate) fn infer_scope(user: &str) -> &'static str {
    if user == "system" { "system" } else { "user" }
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// An optional `t.String({ minLength, maxLength })` member (UTF-16 lengths).
fn opt_len<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match opt_str(b, key)? {
        Some(s) if !(min..=max).contains(&utf16_len(s)) => Err(invalid()),
        other => Ok(other),
    }
}

/// An optional `t.Boolean()` member.
fn opt_bool(b: &Map<String, Value>, key: &str) -> Result<Option<bool>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(invalid()),
    }
}

/// An optional `t.Array(t.String())` member.
fn opt_strings(b: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or_else(invalid))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(invalid()),
    }
}

/// An optional member that must be one of `allowed`.
fn opt_literal<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, Failure> {
    match opt_str(b, key)? {
        Some(s) if !allowed.contains(&s) => Err(invalid()),
        other => Ok(other),
    }
}

fn one_row(text: String) -> Result<Value, Failure> {
    Ok(rows(&[text])?.pop().unwrap_or(Value::Null))
}

pub(crate) fn sealed(
    keys: &VaultKeys,
    row: VaultKeyRow<'_>,
    plain: &str,
    trim: bool,
) -> Result<VaultCiphertext, Failure> {
    let ct = if trim {
        keys.encrypt_for_row(row, plain)
    } else {
        keys.seal_for_row(row, plain)
    };
    ct.map_err(|e| Failure::internal(e.to_string()))
}

/// `auditRepository.log` of a credential event (`details` defaults to `{}`).
pub(crate) async fn audit(
    db: &PgPool,
    user: &str,
    action: &str,
    id: &str,
    details: Option<Value>,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, 'credential', $3, coalesce($4::jsonb, '{}'::jsonb))",
    )
    .bind(user)
    .bind(action)
    .bind(id)
    .bind(details.map(|d| d.to_string()))
    .execute(db)
    .await?;
    Ok(())
}

/// `isReservedSystemCredential(id)`.
async fn reserved_id(db: &PgPool, id: &str) -> Result<bool, Failure> {
    let name: Option<String> = sqlx::query_scalar(
        "SELECT name FROM vault WHERE id = $1::uuid AND user_id = 'system' AND scope = 'system' LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(name.as_deref() == Some(RESERVED))
}

/// The columns `readEntry` needs.
struct Stored {
    id: String,
    scope: String,
    user_id: String,
    workspace_id: Option<String>,
    credential_type: String,
    encrypted_value: String,
    encryption_iv: String,
    encryption_auth_tag: String,
    key_version: i32,
    expired: bool,
    access_count: Option<String>,
    /// `allowedTools` (the `allowed_skills` column) and `allowedAgents`.
    allowed: (Option<Vec<String>>, Option<Vec<String>>),
    /// A Login's `metadata.login.origin`.
    login_origin: Option<String>,
}

/// `vault.getByName(owner, name)` without a workspace: the decrypted value
/// (`None` for no row, a Login or an expired row), with `readEntry`'s side
/// effects — a legacy row re-encrypted, the access counted and audited.
/// A row no key decrypts is Node's 500.
pub(crate) async fn get_by_name(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    name: &str,
) -> Result<Option<String>, Failure> {
    let row = stored(
        db,
        "name = $1 AND user_id = $2 AND scope = $3::vault_scope AND is_active
         ORDER BY scope DESC",
        name,
        owner,
        None,
    )
    .await?;
    read_entry(db, keys, owner, row).await
}

/// Diagnostic reads follow `getByName(owner, name, {workspaceId})`, including
/// workspace precedence and the normal read audit, without tool ACL checks.
pub(crate) async fn get_by_name_scoped(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    workspace_id: Option<&str>,
    name: &str,
) -> Result<Option<String>, Failure> {
    let row = stored(
        db,
        "name = $1 AND user_id = $2 AND is_active
           AND (scope = $3::vault_scope OR ($4::text IS NOT NULL AND scope = 'workspace' AND workspace_id::text = $4))
         ORDER BY scope DESC",
        name,
        owner,
        workspace_id,
    )
    .await?;
    read_entry(db, keys, owner, row).await
}

/// `vault.getByNameAuthorized({ userId, workspaceId, toolId, agentId }, name)`
/// for a user (not `system`): the row of the user's scope or, with a
/// workspace, of that workspace (workspace first); `None` unless its
/// allowed tools and agents admit the caller. Read as [`get_by_name`] reads.
pub(crate) async fn get_by_name_authorized(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    workspace_id: Option<&str>,
    name: &str,
    tool_id: &str,
    agent_id: &str,
) -> Result<Option<String>, Failure> {
    // One read, like Node: the row authorized is the row decrypted.
    let row = stored(
        db,
        "name = $1 AND user_id = $2 AND is_active
           AND (scope = $3::vault_scope OR ($4::text IS NOT NULL AND scope = 'workspace' AND workspace_id::text = $4))
         ORDER BY scope DESC",
        name,
        owner,
        workspace_id,
    )
    .await?;
    let admits = |list: &Option<Vec<String>>, who: &str| {
        list.as_ref()
            .is_none_or(|l| l.is_empty() || l.iter().any(|x| x == who))
    };
    let row = row.filter(|r| admits(&r.allowed.0, tool_id) && admits(&r.allowed.1, agent_id));
    read_entry(db, keys, owner, row).await
}

/// `vault.get(owner, id)`: the owner's active row of its inferred scope, read
/// as [`get_by_name`] reads it. `id` must be a uuid (Node's 500 otherwise).
pub(crate) async fn get_by_id(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    id: &str,
) -> Result<Option<String>, Failure> {
    let row = stored(
        db,
        "id = $1::uuid AND user_id = $2 AND scope = $3::vault_scope AND is_active",
        id,
        owner,
        None,
    )
    .await?;
    read_entry(db, keys, owner, row).await
}

/// The first row matching `filter` (`$1` the key, `$2` the owner, `$3` its
/// scope, `$4` a workspace id or null).
async fn stored(
    db: &PgPool,
    filter: &str,
    key: &str,
    owner: &str,
    workspace_id: Option<&str>,
) -> Result<Option<Stored>, Failure> {
    type Cols = (
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        String,
        i32,
        bool,
        Option<String>,
        Option<Vec<String>>,
        Option<Vec<String>>,
        Option<String>,
    );
    let row: Option<Cols> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT id::text, scope::text, user_id, workspace_id::text, credential_type::text,
                encrypted_value, encryption_iv, encryption_auth_tag, key_version,
                coalesce(expires_at < clock_timestamp(), false) AS expired, access_count,
                allowed_skills, allowed_agents, metadata->'login'->>'origin'
         FROM vault WHERE {filter} LIMIT 1"
    )))
    .bind(key)
    .bind(owner)
    .bind(infer_scope(owner))
    .bind(workspace_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|c| Stored {
        id: c.0,
        scope: c.1,
        user_id: c.2,
        workspace_id: c.3,
        credential_type: c.4,
        encrypted_value: c.5,
        encryption_iv: c.6,
        encryption_auth_tag: c.7,
        key_version: c.8,
        expired: c.9,
        access_count: c.10,
        allowed: (c.11, c.12),
        login_origin: c.13,
    }))
}

/// `vault.getLoginAuthorized({ userId, workspaceId, toolId, agentId }, name,
/// origin)` for a personal caller: the Login bundle's JSON when the row of
/// that name (workspace first) is a Login bound to exactly `origin` and its
/// allowed tools and agents admit the caller. Read as [`get_by_name`] reads.
pub(crate) async fn get_login_authorized(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    workspace_id: Option<&str>,
    name: &str,
    origin: &str,
    tool_id: &str,
) -> Result<Option<String>, Failure> {
    if owner == "system" {
        return Ok(None);
    }
    let row = stored(
        db,
        "name = $1 AND user_id = $2 AND is_active
           AND (scope = $3::vault_scope OR ($4::text IS NOT NULL AND scope = 'workspace' AND workspace_id::text = $4))
         ORDER BY scope DESC",
        name,
        owner,
        workspace_id,
    )
    .await?;
    // No agent on this path: a row limited to agents admits none.
    let row = row.filter(|r| {
        r.credential_type == "login"
            && r.login_origin.as_deref() == Some(origin)
            && r.allowed
                .0
                .as_ref()
                .is_none_or(|l| l.is_empty() || l.iter().any(|t| t == tool_id))
            && r.allowed.1.as_ref().is_none_or(Vec::is_empty)
    });
    read_entry_of(db, keys, owner, row, true).await
}

/// `readEntry`: decrypt (re-encrypting a legacy row), count and audit the
/// access. `None` for no row, a Login or an expired row.
async fn read_entry(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    row: Option<Stored>,
) -> Result<Option<String>, Failure> {
    read_entry_of(db, keys, owner, row, false).await
}

/// [`read_entry`]; `login` reads a Login row (and only a Login row).
async fn read_entry_of(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    row: Option<Stored>,
    login: bool,
) -> Result<Option<String>, Failure> {
    let Some(row) = row.filter(|r| (r.credential_type == "login") == login) else {
        return Ok(None);
    };
    if row.expired {
        return Ok(None);
    }
    let key_row = VaultKeyRow {
        scope: &row.scope,
        user_id: &row.user_id,
        workspace_id: row.workspace_id.as_deref(),
    };
    let ct = VaultCiphertext {
        encrypted_value: row.encrypted_value.clone(),
        encryption_iv: row.encryption_iv.clone(),
        encryption_auth_tag: row.encryption_auth_tag.clone(),
        key_version: row.key_version,
    };
    let plain = keys
        .decrypt_row(key_row, &ct)
        .map_err(|e| Failure::internal(e.to_string()))?;
    if plain.needs_reencrypt {
        // Opportunistic, like Node: a failure is logged, the read stands.
        let upgraded = match sealed(keys, key_row, &plain.plaintext, false) {
            Ok(c) => sqlx::query(AssertSqlSafe(format!(
                "UPDATE vault SET encrypted_value = $2, encryption_iv = $3, encryption_auth_tag = $4,
                   key_version = $5, updated_at = {NOW_MS} WHERE id = $1::uuid"
            )))
            .bind(&row.id)
            .bind(c.encrypted_value)
            .bind(c.encryption_iv)
            .bind(c.encryption_auth_tag)
            .bind(c.key_version)
            .execute(db)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(err) = upgraded {
            tracing::warn!(
                err,
                credential_id = row.id,
                "Vault re-encryption failed; row stays at legacy key"
            );
        }
    }
    // `String(parseInt(accessCount || '0', 10) + 1)`.
    let count = row
        .access_count
        .as_deref()
        .filter(|c| !c.is_empty())
        .unwrap_or("0");
    let next = js::number_to_string(js_parse_int(count).unwrap_or(f64::NAN) + 1.0);
    sqlx::query(AssertSqlSafe(format!(
        "UPDATE vault SET last_accessed_at = {NOW_MS}, access_count = $2 WHERE id = $1::uuid"
    )))
    .bind(&row.id)
    .bind(next)
    .execute(db)
    .await?;
    audit(db, owner, "credential_accessed", &row.id, None).await?;
    Ok(Some(plain.plaintext))
}

/// Ciphertext columns to write, or none.
type Sealed = Option<VaultCiphertext>;

/// `vault.update(user, id, …)` past the reserved and Login checks: the
/// updated row, or `None` when no row of the user's inferred scope has the id.
pub(crate) async fn update_row(
    db: &PgPool,
    user: &str,
    id: &str,
    ct: Sealed,
    description: Option<&str>,
    lists: [Option<Vec<String>>; 3],
) -> Result<Option<Value>, Failure> {
    let [tags, tools, agents] = lists;
    let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE vault AS v SET
           encrypted_value = coalesce($4, v.encrypted_value),
           encryption_iv = coalesce($5, v.encryption_iv),
           encryption_auth_tag = coalesce($6, v.encryption_auth_tag),
           key_version = coalesce($7, v.key_version),
           description = coalesce($8, v.description),
           tags = coalesce($9::text[], v.tags),
           allowed_skills = coalesce($10::text[], v.allowed_skills),
           allowed_agents = coalesce($11::text[], v.allowed_agents),
           updated_at = {NOW_MS}
         WHERE v.id = $1::uuid AND v.user_id = $2 AND v.scope = $3::vault_scope
         RETURNING {ROW_JSON}"
    )))
    .bind(id)
    .bind(user)
    .bind(infer_scope(user))
    .bind(ct.as_ref().map(|c| c.encrypted_value.clone()))
    .bind(ct.as_ref().map(|c| c.encryption_iv.clone()))
    .bind(ct.as_ref().map(|c| c.encryption_auth_tag.clone()))
    .bind(ct.as_ref().map(|c| c.key_version))
    .bind(description)
    .bind(tags)
    .bind(tools)
    .bind(agents)
    .fetch_optional(db)
    .await?;
    let Some(text) = text else { return Ok(None) };
    audit(db, user, "credential_updated", id, None).await?;
    one_row(text).map(Some)
}

/// The credential type of `id` owned by `user` (any scope).
async fn type_of(db: &PgPool, user: &str, id: &str) -> Result<Option<String>, Failure> {
    Ok(sqlx::query_scalar(
        "SELECT credential_type::text FROM vault WHERE id = $1::uuid AND user_id = $2 LIMIT 1",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(db)
    .await?)
}

// ── routes ───────────────────────────────────────────────────────────────

/// `GET /api/vault?workspaceId`: the caller's credentials (in the workspace
/// as well, when named), and an admin's system ones; never the reserved row.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    RawQuery(raw): RawQuery,
) -> Result<Reply, Failure> {
    let q = query_map(raw.as_deref());
    let (user, admin) = caller_or_reply!(principal);
    let db = state.db()?;
    let ws = q.get("workspaceId").filter(|w| !w.is_empty());
    let mut texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {ROW_JSON} FROM vault v WHERE v.user_id = $1
           AND (v.scope = 'user' OR ($2::uuid IS NOT NULL AND v.scope = 'workspace' AND v.workspace_id = $2::uuid))
           AND v.is_active"
    )))
    .bind(user)
    .bind(ws)
    .fetch_all(db)
    .await?;
    if admin && user != "system" {
        let system: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {ROW_JSON} FROM vault v WHERE v.user_id = 'system' AND v.scope = 'system' AND v.is_active"
        )))
        .fetch_all(db)
        .await?;
        texts.extend(system);
    }
    let credentials: Vec<Value> = rows(&texts)?
        .into_iter()
        .filter(|r| r.get("name").and_then(Value::as_str) != Some(RESERVED))
        .map(|mut r| {
            // No operator profiles and no stored connection (`node_scope`).
            if let Value::Object(m) = &mut r {
                m.insert("apiConnections".into(), json!([]));
            }
            r
        })
        .collect();
    Ok(Reply::ok(json!({ "credentials": credentials })))
}

/// `POST /api/vault`: store a secret, or update the caller's existing one of
/// that name in place.
#[allow(clippy::too_many_lines)] // one Node handler, validation included
pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let name = match opt_str(&b, "name")? {
        Some(n) if utf16_len(n) >= 1 => n,
        _ => return Err(invalid()),
    };
    let value = opt_len(&b, "value", 1, usize::MAX)?;
    let username = opt_len(&b, "username", 1, 2000)?;
    let password = opt_len(&b, "password", 1, 20000)?;
    let domain = opt_len(&b, "domain", 1, 2048)?;
    opt_bool(&b, "allowInsecureHttp")?;
    let Some(kind) = opt_literal(&b, "credentialType", &CREDENTIAL_TYPES)? else {
        return Err(invalid());
    };
    let description = opt_str(&b, "description")?;
    let tags = opt_strings(&b, "tags")?;
    let tools = opt_strings(&b, "allowedTools")?;
    let agents = opt_strings(&b, "allowedAgents")?;
    opt_str(&b, "expiresAt")?;
    let system_level = opt_bool(&b, "systemLevel")?.unwrap_or(false);
    let scope = opt_literal(&b, "scope", &["system", "user", "workspace"])?;
    let workspace = opt_str(&b, "workspaceId")?;
    let (user, admin) = caller_or_reply!(principal);

    if (system_level || scope == Some("system")) && !admin {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Admin access required to write a system-scoped secret" }),
        ));
    }
    if name == RESERVED {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": RESERVED_ERROR }),
        ));
    }
    let owner = if system_level { "system" } else { user };
    let scope = scope.unwrap_or(if system_level { "system" } else { "user" });
    let workspace = if scope == "workspace" {
        workspace
    } else {
        None
    };
    let Some(value) = value else {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "A secret value is required" }),
        ));
    };
    if username.is_some() || password.is_some() || domain.is_some() {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Choose Login to save a username, password and domain" }),
        ));
    }
    let login_conflict = || {
        Reply::status(
            StatusCode::CONFLICT,
            json!({ "error": "This name belongs to a Login. Use Login settings to edit it." }),
        )
    };
    let native = native(&state)?;
    let db = &native.db;
    // `vault.list(owner, { workspaceId })`, first row of the name in this scope.
    let collision: Option<String> = sqlx::query_scalar(
        "SELECT credential_type::text FROM vault v WHERE v.user_id = $1 AND v.is_active
           AND (v.scope = $2::vault_scope OR ($3::uuid IS NOT NULL AND v.scope = 'workspace' AND v.workspace_id = $3::uuid))
           AND v.name = $4 AND v.scope = $5::vault_scope
           AND ($5 <> 'workspace' OR v.workspace_id IS NOT DISTINCT FROM $3::uuid)
         LIMIT 1",
    )
    .bind(owner)
    .bind(infer_scope(owner))
    .bind(workspace)
    .bind(name)
    .bind(scope)
    .fetch_optional(db)
    .await?;
    if collision.as_deref() == Some("login") {
        return Ok(login_conflict());
    }
    let keys = native.vault_keys().await?;
    if get_by_name(db, &keys, owner, name).await?.is_some() {
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM vault WHERE user_id = $1 AND scope = $2::vault_scope AND is_active AND name = $3 LIMIT 1",
        )
        .bind(owner)
        .bind(infer_scope(owner))
        .bind(name)
        .fetch_optional(db)
        .await?;
        if let Some(id) = existing {
            // `vault.update` refuses a Login value; uncaught here in Node.
            if type_of(db, owner, &id).await?.as_deref() == Some("login") {
                return Err(Failure::internal(
                    "Use Login settings to change a login username or password",
                ));
            }
            let row = VaultKeyRow {
                scope: infer_scope(owner),
                user_id: owner,
                workspace_id: None,
            };
            let ct = sealed(&keys, row, value, true)?;
            if let Some(updated) = update_row(
                db,
                owner,
                &id,
                Some(ct),
                description,
                [tags.clone(), None, None],
            )
            .await?
            {
                return Ok(Reply::ok(updated));
            }
        }
    }
    let stored = store(
        db,
        &keys,
        Owner {
            user: owner,
            scope,
            workspace,
        },
        name,
        value,
        kind,
        description,
        [tags, tools, agents],
    )
    .await?;
    Ok(stored.map_or_else(login_conflict, Reply::ok))
}

/// Where [`store`] writes: the owner, its scope and (workspace scope) workspace.
pub(crate) struct Owner<'a> {
    pub(crate) user: &'a str,
    pub(crate) scope: &'a str,
    pub(crate) workspace: Option<&'a str>,
}

/// `vault.store` of a non-Login secret: the value trimmed and sealed, the row
/// inserted under the name's advisory lock and audited. `None` when an active
/// Login of that name exists in the scope (`VaultLoginError('duplicate_name')`).
#[allow(clippy::too_many_arguments)] // `vault.store`'s options, flattened
pub(crate) async fn store(
    db: &PgPool,
    keys: &VaultKeys,
    to: Owner<'_>,
    name: &str,
    value: &str,
    kind: &str,
    description: Option<&str>,
    lists: [Option<Vec<String>>; 3],
) -> Result<Option<Value>, Failure> {
    let Owner {
        user: owner,
        scope,
        workspace,
    } = to;
    let [tags, tools, agents] = lists;
    let row = VaultKeyRow {
        scope,
        user_id: owner,
        workspace_id: workspace,
    };
    let ct = sealed(keys, row, value, true)?;
    let mut tx = db.begin().await?;
    let lock = format!(
        "vault-login:{owner}:{scope}:{}:{name}",
        workspace.unwrap_or_default()
    );
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(lock)
        .execute(&mut *tx)
        .await?;
    let duplicate: Option<String> = sqlx::query_scalar(
        "SELECT credential_type::text FROM vault WHERE user_id = $1 AND name = $2 AND scope = $3::vault_scope
           AND ($3 <> 'workspace' OR workspace_id = $4::uuid) AND is_active LIMIT 1",
    )
    .bind(owner)
    .bind(name)
    .bind(scope)
    .bind(workspace)
    .fetch_optional(&mut *tx)
    .await?;
    if duplicate.as_deref() == Some("login") {
        return Ok(None);
    }
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO vault AS v (user_id, scope, workspace_id, name, credential_type, encrypted_value,
           encryption_iv, encryption_auth_tag, key_version, description, tags, allowed_skills, allowed_agents, metadata)
         VALUES ($1, $2::vault_scope, $3::uuid, $4, $5::credential_type, $6, $7, $8, $9, $10, $11, $12, $13, '{{}}'::jsonb)
         RETURNING {ROW_JSON}"
    )))
    .bind(owner)
    .bind(scope)
    .bind(workspace)
    .bind(name)
    .bind(kind)
    .bind(ct.encrypted_value)
    .bind(ct.encryption_iv)
    .bind(ct.encryption_auth_tag)
    .bind(ct.key_version)
    .bind(description)
    .bind(tags.unwrap_or_default())
    .bind(tools.unwrap_or_default())
    .bind(agents.unwrap_or_default())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let row = one_row(text)?;
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    audit(
        db,
        owner,
        "credential_created",
        id,
        Some(json!({ "name": name, "credentialType": kind, "scope": scope })),
    )
    .await?;
    Ok(Some(row))
}

/// `PATCH /api/vault/{id}` `{ value?, description?, tags?, allowedTools?, allowedAgents? }`:
/// the caller's own user-scoped row only.
pub(crate) async fn update(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let value = opt_str(&b, "value")?;
    let description = opt_str(&b, "description")?;
    let tags = opt_strings(&b, "tags")?;
    let tools = opt_strings(&b, "allowedTools")?;
    let agents = opt_strings(&b, "allowedAgents")?;
    opt_str(&b, "expiresAt")?;
    let (user, _) = caller_or_reply!(principal);
    let native = native(&state)?;
    let db = &native.db;
    if reserved_id(db, &id).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": RESERVED_ERROR }),
        ));
    }
    let not_found = || {
        Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": NOT_FOUND_OR_LOGIN }),
        )
    };
    if value.is_some() && type_of(db, user, &id).await?.as_deref() == Some("login") {
        return Ok(not_found());
    }
    let ct = match value.filter(|v| !v.is_empty()) {
        Some(v) => {
            let keys = native.vault_keys().await?;
            let row = VaultKeyRow {
                scope: infer_scope(user),
                user_id: user,
                workspace_id: None,
            };
            Some(sealed(&keys, row, v, true)?)
        }
        None => None,
    };
    Ok(
        match update_row(db, user, &id, ct, description, [tags, tools, agents]).await? {
            Some(row) => Reply::ok(row),
            None => not_found(),
        },
    )
}

/// `DELETE /api/vault/{id}`: deactivate the caller's row, else (admin) the
/// system row. A row already inactive is deactivated (and audited) again.
pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let (user, admin) = caller_or_reply!(principal);
    let db = state.db()?;
    if reserved_id(db, &id).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": RESERVED_ERROR }),
        ));
    }
    let owners: &[&str] = if admin { &[user, "system"] } else { &[user] };
    for owner in owners {
        let hit = sqlx::query(AssertSqlSafe(format!(
            "UPDATE vault SET is_active = false, updated_at = {NOW_MS}
             WHERE id = $1::uuid AND user_id = $2 AND scope = $3::vault_scope"
        )))
        .bind(&id)
        .bind(owner)
        .bind(infer_scope(owner))
        .execute(db)
        .await?
        .rows_affected();
        if hit > 0 {
            audit(db, owner, "credential_deleted", &id, None).await?;
            return Ok(Reply::ok(json!({ "success": true })));
        }
    }
    Ok(Reply::ok(json!({ "error": "Credential not found" })))
}

/// `POST /api/vault/{id}/rotate` `{ value }`: re-seal the caller's active
/// user row (the value as given, untrimmed), else (admin) the system row.
pub(crate) async fn rotate(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let Some(value) = opt_len(&b, "value", 1, usize::MAX)? else {
        return Err(invalid());
    };
    let (user, admin) = caller_or_reply!(principal);
    let native = native(&state)?;
    let db = &native.db;
    if reserved_id(db, &id).await? {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": RESERVED_ERROR }),
        ));
    }
    let keys = native.vault_keys().await?;
    let owners: &[&str] = if admin { &[user, "system"] } else { &[user] };
    for (i, owner) in owners.iter().enumerate() {
        if type_of(db, owner, &id).await?.as_deref() == Some("login") {
            // Caught for the caller's own row; the admin's system retry is not.
            if i == 0 {
                continue;
            }
            return Err(Failure::internal(
                "Use Login settings to change a login username or password",
            ));
        }
        let row = VaultKeyRow {
            scope: infer_scope(owner),
            user_id: owner,
            workspace_id: None,
        };
        let ct = sealed(&keys, row, value, false)?;
        let hit = sqlx::query(AssertSqlSafe(format!(
            "UPDATE vault SET encrypted_value = $4, encryption_iv = $5, encryption_auth_tag = $6,
               key_version = $7, updated_at = {NOW_MS}
             WHERE id = $1::uuid AND user_id = $2 AND scope = $3::vault_scope AND is_active"
        )))
        .bind(&id)
        .bind(owner)
        .bind(infer_scope(owner))
        .bind(ct.encrypted_value)
        .bind(ct.encryption_iv)
        .bind(ct.encryption_auth_tag)
        .bind(ct.key_version)
        .execute(db)
        .await?
        .rows_affected();
        if hit > 0 {
            return Ok(Reply::ok(json!({ "success": true })));
        }
    }
    Ok(Reply::status(
        StatusCode::BAD_REQUEST,
        json!({ "error": NOT_FOUND_OR_LOGIN }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("content-type", "application/json".parse().unwrap());
        h
    }

    const ID: &str = "2d2d2d2d-2d2d-4d2d-8d2d-2d2d2d2d2d2d";

    #[test]
    fn shapes_node_keeps() {
        let h = json_headers();
        let post = |body: &str| to_node(&Method::POST, "", None, &h, body.as_bytes());
        assert!(!post(
            r#"{"name":"a","value":"v","credentialType":"api_key"}"#
        ));
        assert!(post(r#"{"name":"a","credentialType":"login"}"#));
        assert!(post(
            r#"{"name":"twilio_auth_token","value":"v","credentialType":"api_key"}"#
        ));
        assert!(post(
            r#"{"name":"a","value":"v","credentialType":"api_key","expiresAt":"2099"}"#
        ));
        assert!(!post(
            r#"{"name":"a","value":"v","credentialType":"api_key","expiresAt":""}"#
        ));
        assert!(post(
            r#"{"name":"a","value":"v","credentialType":"api_key","scope":"workspace","workspaceId":"x"}"#
        ));
        assert!(post(
            r#"{"name":"a","value":"v","credentialType":"api_key","scope":"workspace","workspaceId":""}"#
        ));
        assert!(!post(
            r#"{"name":"a","value":"v","credentialType":"api_key","workspaceId":"x"}"#
        ));
        // Not JSON: Node's parser; JSON that is no object: the schema's 422 here.
        assert!(to_node(
            &Method::POST,
            "",
            None,
            &HeaderMap::new(),
            b"name=a"
        ));
        assert!(!post("[]"));

        let get = |q: Option<&str>| to_node(&Method::GET, "", q, &h, b"");
        assert!(!get(None));
        assert!(!get(Some("workspaceId=")));
        assert!(!get(Some(&format!("workspaceId={ID}&foo=1"))));
        assert!(get(Some("workspaceId=nope")));
        assert!(get(Some("a=1&a=2")));
        assert!(get(Some("workspaceId=%zz")));

        let rest = format!("/{ID}");
        assert!(!to_node(&Method::DELETE, &rest, None, &h, b""));
        assert!(to_node(&Method::DELETE, "/nope", None, &h, b""));
        assert!(to_node(&Method::DELETE, "/%41", None, &h, b""));
        assert!(!to_node(
            &Method::PATCH,
            &rest,
            None,
            &h,
            br#"{"description":"x"}"#
        ));
        assert!(to_node(
            &Method::PATCH,
            &rest,
            None,
            &h,
            br#"{"expiresAt":"2099"}"#
        ));
        assert!(to_node(&Method::PATCH, "/nope", None, &h, b"{}"));
        let rotate = format!("/{ID}/rotate");
        assert!(!to_node(
            &Method::POST,
            &rotate,
            None,
            &h,
            br#"{"value":"x"}"#
        ));
        assert!(to_node(
            &Method::POST,
            "/nope/rotate",
            None,
            &h,
            br#"{"value":"x"}"#
        ));
        assert!(to_node(
            &Method::POST,
            &rotate,
            None,
            &HeaderMap::new(),
            b"value=x"
        ));
    }

    #[test]
    fn ids_and_bodies() {
        assert_eq!(id_of("/abc/rotate"), Some("abc"));
        assert_eq!(id_of("/abc"), Some("abc"));
        assert_eq!(id_of(""), None);
        assert!(reads_body(&Method::POST, ""));
        assert!(reads_body(&Method::POST, "/x/rotate"));
        assert!(reads_body(&Method::PATCH, "/x"));
        assert!(!reads_body(&Method::DELETE, "/x"));
        assert!(!reads_body(&Method::GET, ""));
    }

    #[test]
    fn every_telephony_name_delegates_but_similar_names_stay_native() {
        let h = json_headers();
        for name in TELEPHONY_SECRET_NAMES {
            let body = json!({"name": name, "value": "test-only", "credentialType": "api_key"});
            assert!(
                to_node(&Method::POST, "", None, &h, body.to_string().as_bytes()),
                "{name}"
            );
            for similar in [
                format!("{name}_backup"),
                format!(" {name}"),
                name.to_uppercase(),
            ] {
                let body =
                    json!({"name": similar, "value": "test-only", "credentialType": "api_key"});
                assert!(
                    !to_node(&Method::POST, "", None, &h, body.to_string().as_bytes()),
                    "{similar}"
                );
            }
        }
    }

    #[test]
    fn schema_lengths_count_utf16_and_reject_null_and_mixed_arrays() {
        let b = json!({"s": "😀", "empty": "", "nil": null, "list": [], "mixed": ["ok", null]});
        let b = b.as_object().unwrap();
        assert!(opt_len(b, "s", 1, 1).is_err());
        assert_eq!(opt_len(b, "s", 2, 2).unwrap(), Some("😀"));
        assert!(opt_len(b, "s", 3, 4).is_err());
        assert!(opt_len(b, "empty", 1, 2).is_err());
        assert_eq!(opt_len(b, "missing", 1, 2).unwrap(), None);
        assert!(opt_len(b, "nil", 0, 2).is_err());
        assert_eq!(opt_strings(b, "list").unwrap(), Some(vec![]));
        assert!(opt_strings(b, "mixed").is_err());
        assert!(opt_strings(b, "nil").is_err());
        assert!(opt_bool(b, "nil").is_err());
    }

    #[test]
    fn route_schema_members() {
        let b: Map<String, Value> =
            serde_json::from_str(r#"{"tags":["a"],"bad":["a",1],"flag":true,"n":"x","long":"€€"}"#)
                .unwrap();
        assert_eq!(opt_strings(&b, "tags").unwrap(), Some(vec!["a".into()]));
        assert!(opt_strings(&b, "bad").is_err());
        assert!(opt_strings(&b, "flag").is_err());
        assert_eq!(opt_bool(&b, "flag").unwrap(), Some(true));
        assert!(opt_bool(&b, "n").is_err());
        assert!(opt_len(&b, "long", 1, 1).is_err());
        assert!(opt_len(&b, "long", 1, 2).is_ok());
        assert!(opt_literal(&b, "n", &["y"]).is_err());
        assert_eq!(infer_scope("system"), "system");
        assert_eq!(infer_scope("u"), "user");
    }
}
