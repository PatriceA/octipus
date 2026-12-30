//! `/api/vault` (src/api/routes/vault.ts) over the `Vault` service
//! (src/security/vault.ts) as SQL: list, create, update, rotate and delete
//! of the caller's credentials (an admin's also reach the system rows).
//! Ciphertext through [`octipus_security::vault::VaultKeys`], byte-compatible
//! with Node's, so either backend reads what the other wrote.
//!
//! Every request is answered here (D14): Logins (`credentialType: login`,
//! `PUT /{id}/login`), API connections and certificate inspection
//! ([`super::vault_connection`]), an `expiresAt` as JavaScript's `new Date`
//! reads it, and a telephony secret's change, which re-probes the `voice`
//! capability as Node's `resetTelephonyProvider` does.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{Method, StatusCode};
use octipus_models::js;
use octipus_security::vault::{VaultCiphertext, VaultKeyRow, VaultKeys};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::notes::{body_object, opt_str, rows, utf16_len};
use super::notifications::{js_parse_int, query_map};
use super::voice;
use crate::AppState;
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

/// `RESERVED_SECRET_NAMES`: the install's own secrets. No route, agent tool
/// or reference by name reads them; only [`install_secret`].
/// Also spelled out in `RESERVED_HIDDEN`.
pub(crate) const RESERVED: [&str; 3] = ["federation.identity", "relay_token", "web_push_vapid"];

pub(crate) fn reserved(name: &str) -> bool {
    RESERVED.contains(&name)
}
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
pub(crate) fn reads_body(method: &Method, _rest: &str) -> bool {
    matches!(*method, Method::POST | Method::PATCH | Method::PUT)
}

fn telephony(name: &str) -> bool {
    TELEPHONY_SECRET_NAMES.contains(&name)
}

/// The entry `name` has a new value: what holds the old one starts again.
pub(crate) fn changed(state: &Arc<AppState>, name: &str) {
    if telephony(name) {
        voice::reset_telephony(Arc::clone(state));
    }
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

/// A reference that cannot be read is not saved.
pub(crate) fn bad_reference(why: &str) -> Reply {
    Reply::status(
        StatusCode::BAD_REQUEST,
        json!({ "error": format!("This reference could not be read. {why}") }),
    )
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

/// `value ? new Date(value) : undefined` as the instant Drizzle writes:
/// see [`Expiry`].
fn expires_at(value: Option<&str>) -> Expiry {
    match value.filter(|v| !v.is_empty()) {
        None => Expiry::Unset,
        Some(v) => js::date::parse(v)
            .and_then(js::date::iso_string)
            .map_or(Expiry::Invalid, Expiry::At),
    }
}

/// An `expiresAt` to write.
#[derive(Clone, Default)]
pub(crate) enum Expiry {
    /// None given.
    #[default]
    Unset,
    /// `toISOString()` of the date.
    At(String),
    /// An Invalid Date: Drizzle throws when it writes one (Node's 500).
    Invalid,
}

impl Expiry {
    /// The instant to bind, `Err` for an Invalid Date.
    fn bind(&self) -> Result<Option<String>, Failure> {
        match self {
            Self::Unset => Ok(None),
            Self::At(at) => Ok(Some(at.clone())),
            Self::Invalid => Err(Failure::internal("RangeError: Invalid time value")),
        }
    }
}

/// `isReservedSystemCredential(id)`.
async fn reserved_id(db: &PgPool, id: &str) -> Result<bool, Failure> {
    let name: Option<String> = sqlx::query_scalar(
        "SELECT name FROM vault WHERE id = $1::uuid AND user_id = 'system' AND scope = 'system' LIMIT 1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(name.as_deref().is_some_and(reserved))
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

/// [`get_by_name`] of a reserved system secret, for the install's own code
/// (the hosted relay's token).
pub(crate) async fn install_secret(
    db: &PgPool,
    keys: &VaultKeys,
    name: &str,
) -> Result<Option<String>, Failure> {
    let row = stored_any(
        db,
        "name = $1 AND user_id = $2 AND scope = $3::vault_scope AND is_active",
        name,
        "system",
        None,
    )
    .await?;
    read_entry(db, keys, "system", row).await
}

/// [`get_by_name`], but a reference as it is stored, not what it leads to.
pub(crate) async fn get_stored(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    name: &str,
) -> Result<Option<String>, Failure> {
    let row = stored(
        db,
        "name = $1 AND user_id = $2 AND scope = $3::vault_scope AND is_active",
        name,
        owner,
        None,
    )
    .await?;
    match row {
        Some(row) => read_text(db, keys, owner, &row, false).await,
        None => Ok(None),
    }
}

/// Diagnostic reads follow `getByName(owner, name, {workspaceId})`, including
/// workspace precedence and the normal read audit, without tool ACL checks.
/// The value is only good for hiding it: see [`Reading::Hiding`].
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
    read_entry_of(db, keys, owner, row, Reading::Hiding).await
}

/// Who is consuming a named vault entry.
pub(crate) enum AgentAccess<'a> {
    Agent(&'a str),
    /// Only after validating an exact operator-specified MCP binding. The
    /// calling agent is checked separately before dispatch.
    TrustedMcpTransport,
}

/// `vault.getByNameAuthorized`: select, authorize and decrypt the same row.
/// A workspace entry overrides a personal entry of the same name.
pub(crate) async fn get_by_name_authorized(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    workspace_id: Option<&str>,
    name: &str,
    tool_id: &str,
    actor: AgentAccess<'_>,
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
    let row = row.filter(|r| {
        admits(&r.allowed.0, tool_id)
            && match actor {
                AgentAccess::Agent(agent_id) => admits(&r.allowed.1, agent_id),
                AgentAccess::TrustedMcpTransport => tool_id == "mcp",
            }
    });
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
/// [`stored_any`] without the install's reserved system secrets, by name or
/// by id.
async fn stored(
    db: &PgPool,
    filter: &str,
    key: &str,
    owner: &str,
    workspace_id: Option<&str>,
) -> Result<Option<Stored>, Failure> {
    stored_from(db, RESERVED_HIDDEN, filter, key, owner, workspace_id).await
}

const RESERVED_HIDDEN: &str = "(SELECT * FROM vault
    WHERE NOT (user_id = 'system' AND name IN ('federation.identity', 'relay_token', 'web_push_vapid'))) vault";

async fn stored_any(
    db: &PgPool,
    filter: &str,
    key: &str,
    owner: &str,
    workspace_id: Option<&str>,
) -> Result<Option<Stored>, Failure> {
    stored_from(db, "vault", filter, key, owner, workspace_id).await
}

async fn stored_from(
    db: &PgPool,
    from: &str,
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
         FROM {from} WHERE {filter} LIMIT 1"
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
#[allow(clippy::too_many_arguments)] // Node's caller fields, flattened
pub(crate) async fn get_login_authorized(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    workspace_id: Option<&str>,
    name: &str,
    origin: &str,
    tool_id: &str,
    agent_id: Option<&str>,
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
    // A row limited to agents admits only a named agent among them.
    let row = row.filter(|r| {
        r.credential_type == "login"
            && r.login_origin.as_deref() == Some(origin)
            && r.allowed
                .0
                .as_ref()
                .is_none_or(|l| l.is_empty() || l.iter().any(|t| t == tool_id))
            && r.allowed
                .1
                .as_ref()
                .is_none_or(|l| l.is_empty() || agent_id.is_some_and(|a| l.iter().any(|x| x == a)))
    });
    read_entry_of(db, keys, owner, row, Reading::Login).await
}

/// `readEntry`: decrypt (re-encrypting a legacy row), count and audit the
/// access. `None` for no row, a Login or an expired row.
async fn read_entry(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    row: Option<Stored>,
) -> Result<Option<String>, Failure> {
    read_entry_of(db, keys, owner, row, Reading::Value).await
}

/// What a read of an entry is for.
#[derive(Clone, Copy, PartialEq)]
enum Reading {
    /// To use the value; a reference is followed (`secret_refs`).
    Value,
    /// The value of a Login row, and only of one.
    Login,
    /// To hide the value in a text: a reference that leads nowhere is no error.
    Hiding,
}

/// [`read_entry`] for the purpose `reading`.
async fn read_entry_of(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    row: Option<Stored>,
    reading: Reading,
) -> Result<Option<String>, Failure> {
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(text) = read_text(db, keys, owner, &row, reading == Reading::Login).await? else {
        return Ok(None);
    };
    let entry = (&*row.user_id, &*row.id);
    Ok(Some(match reading {
        Reading::Login => text,
        // Boxed: most entries are no reference, and every caller would carry
        // the size of it.
        Reading::Hiding => Box::pin(crate::secret_refs::hidden(db, keys, entry, &text))
            .await
            .unwrap_or(text),
        Reading::Value => Box::pin(crate::secret_refs::resolve(db, keys, entry, &text))
            .await
            .map_err(Failure::internal)?,
    }))
}

/// `readEntry` up to the decrypted text, a reference as it is; `login` reads a
/// Login row (and only a Login row).
async fn read_text(
    db: &PgPool,
    keys: &VaultKeys,
    owner: &str,
    row: &Stored,
    login: bool,
) -> Result<Option<String>, Failure> {
    if (row.credential_type == "login") != login {
        return Ok(None);
    }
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
    expires: Expiry,
) -> Result<Option<Value>, Failure> {
    let [tags, tools, agents] = lists;
    let expires = expires.bind()?;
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
           expires_at = coalesce($12::timestamptz, v.expires_at),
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
    .bind(expires)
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

// ── Logins (vault.saveLogin) ─────────────────────────────────────────────

/// `VaultLoginError` (and the 503 of any other failure).
#[derive(Debug)]
pub(crate) enum LoginError {
    Invalid,
    NotFound,
    Duplicate,
    Failed(String),
}

impl From<sqlx::Error> for LoginError {
    fn from(e: sqlx::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

impl From<Failure> for LoginError {
    fn from(e: Failure) -> Self {
        Self::Failed(e.to_string())
    }
}

impl LoginError {
    /// The routes' answer; `not_found` is 404 only where an id was given.
    fn reply(&self) -> Reply {
        let (status, error) = match self {
            Self::Invalid => (
                StatusCode::BAD_REQUEST,
                "Enter a valid username, password and domain",
            ),
            Self::NotFound => (StatusCode::NOT_FOUND, "Login entry not found"),
            Self::Duplicate => (
                StatusCode::CONFLICT,
                "A vault entry with this name already exists in this scope",
            ),
            Self::Failed(err) => {
                tracing::warn!(err, "Login settings could not be saved");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Could not save Login settings",
                )
            }
        };
        Reply::status(status, json!({ "error": error }))
    }
}

/// `loginDomainSchema`: a domain or HTTP(S) origin, as its origin.
pub(crate) fn login_domain(input: &str) -> Option<String> {
    let input = js::trim(input);
    if !(1..=2048).contains(&utf16_len(input)) {
        return None;
    }
    let text = if input.contains("://") {
        input.to_owned()
    } else {
        format!("https://{input}")
    };
    let url = url::Url::parse(&text).ok()?;
    let ok = matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty)
        && !url.host_str().unwrap_or_default().contains('*');
    ok.then(|| url.origin().ascii_serialization())
}

/// `parseLoginRecord`: `(username, password)` of a stored Login.
fn login_record(plain: &str) -> Option<(String, String)> {
    let v: Value = serde_json::from_str(plain).ok()?;
    let o = v.as_object()?;
    let s = |k: &str| o.get(k).and_then(Value::as_str);
    let known = [
        "version",
        "origin",
        "username",
        "password",
        "allowInsecureHttp",
    ];
    let origin = s("origin")?;
    let insecure = match o.get("allowInsecureHttp") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    let (user, pass) = (s("username")?, s("password")?);
    (o.get("version") == Some(&json!(1))
        && o.keys().all(|k| known.contains(&k.as_str()))
        && login_domain(origin).is_some()
        && (1..=2000).contains(&utf16_len(user))
        && (1..=20000).contains(&utf16_len(pass))
        && (insecure || !login_domain(origin).is_some_and(|o| o.starts_with("http:"))))
    .then(|| (user.to_owned(), pass.to_owned()))
}

/// What a Login write sets beside the bundle (`saveLogin`'s options).
#[derive(Default)]
pub(crate) struct LoginOptions<'a> {
    pub(crate) id: Option<&'a str>,
    pub(crate) scope: Option<&'a str>,
    pub(crate) workspace: Option<&'a str>,
    pub(crate) description: Option<&'a str>,
    pub(crate) tags: Option<Vec<String>>,
    pub(crate) tools: Option<Vec<String>>,
    pub(crate) agents: Option<Vec<String>>,
    /// An ISO instant (`toISOString`) for `expires_at`.
    pub(crate) expires: Expiry,
}

pub(crate) fn login_bundle(origin: &str, username: &str, password: &str, insecure: bool) -> String {
    json!({
        "version": 1, "origin": origin, "username": username, "password": password,
        "allowInsecureHttp": insecure,
    })
    .to_string()
}

/// The Login fields of a write: `name` (new only), `username`, `password`,
/// `domain`, `allowInsecureHttp`.
pub(crate) struct LoginInput<'a> {
    pub(crate) name: Option<&'a str>,
    pub(crate) username: Option<&'a str>,
    pub(crate) password: Option<&'a str>,
    pub(crate) domain: &'a str,
    pub(crate) insecure: Option<bool>,
}

/// `vault.saveLogin(user, input, options)`: the saved row (no ciphertext).
#[allow(clippy::too_many_lines)] // one Node method, its checks in order
pub(crate) async fn save_login(
    native: &Native,
    user: &str,
    input: &LoginInput<'_>,
    o: LoginOptions<'_>,
) -> Result<Value, LoginError> {
    type Old = (
        String,
        String,
        Option<String>,
        String,
        String,
        String,
        String,
        String,
        i32,
        Option<String>,
    );
    if infer_scope(user) == "system" {
        return Err(LoginError::Invalid);
    }
    let origin = login_domain(input.domain).ok_or(LoginError::Invalid)?;
    let db = &native.db;
    let keys = native.vault_keys().await?;
    let mut tx = db.begin().await?;
    let trimmed = input.name.map(js::trim);
    let lock = match o.id {
        Some(id) => format!("vault-login:{user}:{id}"),
        None => format!(
            "vault-login:{user}:{}:{}:{}",
            o.scope.unwrap_or("user"),
            if o.scope == Some("workspace") {
                o.workspace.unwrap_or_default()
            } else {
                ""
            },
            trimmed.unwrap_or_default()
        ),
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(lock)
        .execute(&mut *tx)
        .await?;
    let old: Option<Old> = match o.id {
        Some(id) => {
            sqlx::query_as(
                "SELECT id::text, scope::text, workspace_id::text, name, credential_type::text,
                        encrypted_value, encryption_iv, encryption_auth_tag, key_version, metadata::text
                   FROM vault
                  WHERE id = $1::uuid AND user_id = $2 AND is_active
                    AND (scope = 'user' OR ($3::uuid IS NOT NULL AND scope = 'workspace' AND workspace_id = $3::uuid))
                  LIMIT 1 FOR UPDATE",
            )
            .bind(id)
            .bind(user)
            .bind(o.workspace)
            .fetch_optional(&mut *tx)
            .await?
        }
        None => None,
    };
    if o.id.is_some() && old.as_ref().is_none_or(|r| r.4 != "login") {
        return Err(LoginError::NotFound);
    }
    let scope = old
        .as_ref()
        .map_or(o.scope.unwrap_or("user"), |r| r.1.as_str())
        .to_owned();
    let workspace = match &old {
        Some(r) => r.2.clone(),
        None if scope == "workspace" => o.workspace.map(str::to_owned),
        None => None,
    };
    if scope == "workspace" && workspace.is_none() {
        return Err(LoginError::Invalid);
    }
    let name = match &old {
        Some(r) => r.3.clone(),
        None => trimmed
            .filter(|n| !n.is_empty())
            .ok_or(LoginError::Invalid)?
            .to_owned(),
    };
    if reserved(&name) {
        return Err(LoginError::Failed("reserved secret name".into()));
    }
    if old.is_none() {
        let duplicate: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM vault WHERE user_id = $1 AND name = $2 AND scope = $3::vault_scope
               AND ($3 <> 'workspace' OR workspace_id = $4::uuid) AND is_active LIMIT 1",
        )
        .bind(user)
        .bind(&name)
        .bind(&scope)
        .bind(&workspace)
        .fetch_optional(&mut *tx)
        .await?;
        if duplicate.is_some() {
            return Err(LoginError::Duplicate);
        }
    }
    let key_row = VaultKeyRow {
        scope: &scope,
        user_id: user,
        workspace_id: workspace.as_deref(),
    };
    let previous = match &old {
        Some(r) => {
            let ct = VaultCiphertext {
                encrypted_value: r.5.clone(),
                encryption_iv: r.6.clone(),
                encryption_auth_tag: r.7.clone(),
                key_version: r.8,
            };
            let plain = keys
                .decrypt_row(key_row, &ct)
                .map_err(|e| LoginError::Failed(e.to_string()))?;
            login_record(&plain.plaintext)
        }
        None => None,
    };
    let username = input
        .username
        .map(str::to_owned)
        .or_else(|| previous.as_ref().map(|p| p.0.clone()));
    let password = input
        .password
        .map(str::to_owned)
        .or_else(|| previous.as_ref().map(|p| p.1.clone()));
    let insecure = input.insecure.unwrap_or(false);
    let (Some(username), Some(password)) = (username, password) else {
        return Err(LoginError::Invalid);
    };
    if !(1..=2000).contains(&utf16_len(&username))
        || !(1..=20000).contains(&utf16_len(&password))
        || (origin.starts_with("http:") && !insecure)
    {
        return Err(LoginError::Invalid);
    }
    let bundle = login_bundle(&origin, &username, &password, insecure);
    let ct = sealed(&keys, key_row, &bundle, false)?;
    let mut metadata = old
        .as_ref()
        .and_then(|r| r.9.as_deref())
        .and_then(|m| serde_json::from_str::<Map<String, Value>>(m).ok())
        .unwrap_or_default();
    let old_origin = metadata.get("login").and_then(|l| l.get("origin")).cloned();
    metadata.insert(
        "login".into(),
        json!({ "origin": origin, "allowInsecureHttp": insecure }),
    );
    if old_origin != Some(Value::from(origin.clone())) {
        metadata.remove("apiConnection");
        metadata.remove("apiConnectionNetwork");
    }
    let metadata = Value::Object(metadata).to_string();
    if matches!(o.expires, Expiry::Invalid) && old.is_none() {
        // Drizzle's `toISOString()` of an Invalid Date throws on insert.
        return Err(LoginError::Failed("RangeError: Invalid time value".into()));
    }
    let text: String = if let Some(r) = &old {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE vault AS v SET encrypted_value = $3, encryption_iv = $4, encryption_auth_tag = $5,
               key_version = $6, metadata = $7::jsonb, updated_at = {NOW_MS},
               description = CASE WHEN $8 THEN $9 ELSE v.description END,
               tags = coalesce($10::text[], v.tags)
             WHERE v.id = $1::uuid AND v.user_id = $2 AND v.scope = $11::vault_scope
             RETURNING {ROW_JSON}"
        )))
        .bind(&r.0)
        .bind(user)
        .bind(&ct.encrypted_value)
        .bind(&ct.encryption_iv)
        .bind(&ct.encryption_auth_tag)
        .bind(ct.key_version)
        .bind(&metadata)
        .bind(o.description.is_some())
        .bind(o.description)
        .bind(&o.tags)
        .bind(&r.1)
        .fetch_one(&mut *tx)
        .await?
    } else {
        sqlx::query_scalar(AssertSqlSafe(format!(
            "INSERT INTO vault AS v (user_id, scope, workspace_id, name, credential_type, encrypted_value,
               encryption_iv, encryption_auth_tag, key_version, description, tags, allowed_skills,
               allowed_agents, metadata, expires_at, updated_at)
             VALUES ($1, $2::vault_scope, $3::uuid, $4, 'login', $5, $6, $7, $8, $9, coalesce($10::text[], '{{}}'),
               $11, $12, $13::jsonb, $14::timestamptz, {NOW_MS})
             RETURNING {ROW_JSON}"
        )))
        .bind(user)
        .bind(&scope)
        .bind(&workspace)
        .bind(&name)
        .bind(&ct.encrypted_value)
        .bind(&ct.encryption_iv)
        .bind(&ct.encryption_auth_tag)
        .bind(ct.key_version)
        .bind(o.description)
        .bind(&o.tags)
        .bind(o.tools.clone().unwrap_or_default())
        .bind(o.agents.clone().unwrap_or_default())
        .bind(&metadata)
        .bind(o.expires.bind().unwrap_or_default())
        .fetch_one(&mut *tx)
        .await?
    };
    tx.commit().await?;
    let row = one_row(text)?;
    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
    audit(
        db,
        user,
        if o.id.is_some() { "credential_updated" } else { "credential_created" },
        id,
        Some(json!({ "name": row["name"], "credentialType": "login", "scope": row["scope"], "origin": origin })),
    )
    .await?;
    Ok(row)
}

/// `params: { id: uuid }` and `query: { workspaceId?: uuid }` of the
/// connection routes (`connectionParams`, `connectionQuery`).
fn connection_route(id: &str, raw: Option<&str>) -> Result<Option<String>, Failure> {
    let uuid = |s: &str| {
        s.len() == 36
            && s.bytes().enumerate().all(|(i, c)| {
                if [8, 13, 18, 23].contains(&i) {
                    c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
    };
    if !uuid(id) {
        return Err(Failure::Validation("params".into()));
    }
    let q = query_map(raw);
    match q.get("workspaceId") {
        Some(w) if !uuid(w) => Err(Failure::Validation("query".into())),
        w => Ok(w.cloned()),
    }
}

/// `PUT /api/vault/{id}/login?workspaceId` `{ domain, username?, password?, allowInsecureHttp? }`.
pub(crate) async fn save_login_route(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let workspace = connection_route(&id, raw.as_deref())?;
    let b = body_object(&bytes)?;
    let Some(domain) = opt_len(&b, "domain", 1, 2048)? else {
        return Err(invalid());
    };
    let username = opt_len(&b, "username", 1, 2000)?;
    let password = opt_len(&b, "password", 1, 20000)?;
    let insecure = opt_bool(&b, "allowInsecureHttp")?;
    let (user, _) = caller_or_reply!(principal);
    let input = LoginInput {
        name: None,
        username,
        password,
        domain,
        insecure,
    };
    let options = LoginOptions {
        id: Some(&id),
        workspace: workspace.as_deref(),
        ..LoginOptions::default()
    };
    Ok(
        match save_login(native(&state)?, user, &input, options).await {
            Ok(row) => Reply::ok(row),
            Err(e) => e.reply(),
        },
    )
}

/// `PUT /api/vault/{id}/api-connection?workspaceId`: the owner approves one
/// destination and its methods (`null` removes it); never an agent tool.
pub(crate) async fn api_connection(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let workspace = connection_route(&id, raw.as_deref())?;
    // `t.Unknown()`: any body, `undefined` included.
    let body: Option<Value> = serde_json::from_slice(&bytes).ok().map(js::normalize);
    let (user, admin) = caller_or_reply!(principal);
    let config = match &body {
        Some(Value::Null) => None,
        other => match super::vault_connection::parse(other.as_ref().unwrap_or(&Value::Null)) {
            Ok(c) if other.is_some() => Some(c),
            Ok(_) => None,
            Err(message) => {
                return Ok(Reply::status(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Invalid API connection settings: {message}") }),
                ));
            }
        },
    };
    let native = native(&state)?;
    match super::vault_connection::save(
        native,
        user,
        &id,
        workspace.as_deref(),
        config.as_ref(),
        admin,
    )
    .await
    {
        Ok(()) => Ok(Reply::ok(json!({ "connection": config }))),
        Err(e) => {
            if let super::vault_connection::SaveError::Unavailable(err) = &e {
                tracing::warn!(err, "API connection settings could not be saved");
            }
            let (status, error) = e.answer();
            Ok(Reply::status(status, json!({ "error": error })))
        }
    }
}

/// `POST /api/vault/{id}/api-certificate?workspaceId` `{ origin }`: the
/// server's certificate, for the owner to pin.
pub(crate) async fn api_certificate(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let workspace = connection_route(&id, raw.as_deref())?;
    let b = body_object(&bytes)?;
    let Some(origin) = opt_len(&b, "origin", 1, 2048)? else {
        return Err(invalid());
    };
    let (user, admin) = caller_or_reply!(principal);
    let db = state.db()?;
    let owned: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT metadata::text FROM vault WHERE id = $1::uuid AND user_id = $2 AND is_active
           AND (scope = 'user' OR ($3::uuid IS NOT NULL AND scope = 'workspace' AND workspace_id = $3::uuid))
         LIMIT 1",
    )
    .bind(&id)
    .bind(user)
    .bind(&workspace)
    .fetch_optional(db)
    .await?;
    let Some((metadata,)) = owned else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Secret not found in this workspace" }),
        ));
    };
    let probe = json!({ "id": "inspection", "origin": origin, "pathPrefix": "/",
        "auth": { "type": "bearer" }, "methods": ["GET"], "allowInsecureHttp": false });
    if super::vault_connection::parse(&probe).is_err() || !origin.starts_with("https:") {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Use an HTTPS origin without a path or credentials" }),
        ));
    }
    let metadata: Value = metadata
        .and_then(|m| serde_json::from_str(&m).ok())
        .unwrap_or(Value::Null);
    let approved_internal = metadata.get("apiConnectionNetwork").and_then(Value::as_str)
        == Some("operator")
        && metadata
            .get("apiConnection")
            .and_then(|p| super::vault_connection::parse(p).ok())
            .is_some_and(|p| p.get("origin").and_then(Value::as_str) == Some(origin));
    Ok(
        match super::vault_connection::inspect_certificate(origin, !admin && !approved_internal)
            .await
        {
            Ok(certificate) => Reply::ok(json!({ "certificate": certificate })),
            Err(super::vault_connection::InspectError::NotPublic) => Reply::status(
                StatusCode::FORBIDDEN,
                json!({ "error": "This connection only permits public destinations. An administrator must approve access to an internal server." }),
            ),
            Err(super::vault_connection::InspectError::Failed(err)) => {
                tracing::debug!(err, "certificate inspection failed");
                Reply::status(
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": "Could not inspect the server certificate. Check the HTTPS address and service availability." }),
                )
            }
        },
    )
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
    let profiles = super::plugin_host::credential_connections::operator_profiles(native(&state)?)
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("API connection configuration unavailable while listing vault metadata");
            Vec::new()
        });
    let credentials: Vec<Value> = rows(&texts)?
        .into_iter()
        .filter(|r| !r.get("name").and_then(Value::as_str).is_some_and(reserved))
        .map(|mut r| {
            let field = |k: &str| r.get(k).and_then(Value::as_str);
            let workspace = (field("scope") == Some("workspace"))
                .then(|| field("workspaceId"))
                .flatten();
            let mut connections: Vec<Value> = profiles
                .iter()
                .filter(|p| {
                    p.user_id == user
                        && field("userId") == Some(user)
                        && Some(p.credential.as_str()) == field("name")
                        && p.workspace_id.as_deref() == workspace
                })
                .filter_map(|p| {
                    let h = p.http.as_ref()?;
                    Some(
                        json!({ "id": p.id, "origin": h.origin, "pathPrefix": h.path_prefix,
                        "methods": h.methods, "managedBy": "operator" }),
                    )
                })
                .collect();
            if let Some(Value::Object(stored)) = r.pointer("/metadata/apiConnection")
                && super::vault_connection::parse(&Value::Object(stored.clone())).is_ok()
            {
                let mut c = stored.clone();
                c.insert("managedBy".into(), "vault".into());
                connections.push(Value::Object(c));
            }
            if let Value::Object(m) = &mut r {
                m.insert("apiConnections".into(), Value::Array(connections));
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
    let insecure = opt_bool(&b, "allowInsecureHttp")?;
    let Some(kind) = opt_literal(&b, "credentialType", &CREDENTIAL_TYPES)? else {
        return Err(invalid());
    };
    let description = opt_str(&b, "description")?;
    let tags = opt_strings(&b, "tags")?;
    let tools = opt_strings(&b, "allowedTools")?;
    let agents = opt_strings(&b, "allowedAgents")?;
    // `body.expiresAt ? new Date(body.expiresAt) : undefined`.
    let expires = expires_at(opt_str(&b, "expiresAt")?);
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
    if reserved(name) {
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
    if kind == "login" {
        if scope == "system" || system_level {
            return Ok(Reply::status(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Logins belong to a user or workspace" }),
            ));
        }
        let input = LoginInput {
            name: Some(name),
            username,
            password,
            domain: domain.unwrap_or_default(),
            insecure,
        };
        let options = LoginOptions {
            scope: Some(scope),
            workspace,
            description,
            tags,
            tools,
            agents,
            expires,
            ..LoginOptions::default()
        };
        return Ok(
            match save_login(native(&state)?, user, &input, options).await {
                Ok(row) => Reply::ok(row),
                // No id here: a missing row cannot happen; any other code is 400.
                Err(LoginError::NotFound) => LoginError::Invalid.reply(),
                Err(e) => e.reply(),
            },
        );
    }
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
    if let Some(why) = crate::secret_refs::refusal(db, &keys, owner, value).await {
        return Ok(bad_reference(&why));
    }
    if get_stored(db, &keys, owner, name).await?.is_some() {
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
                Expiry::Unset,
            )
            .await?
            {
                if telephony(name) {
                    voice::reset_telephony(Arc::clone(&state));
                }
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
        expires,
    )
    .await?;
    if stored.is_some() && telephony(name) {
        voice::reset_telephony(Arc::clone(&state));
    }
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
    expires: Expiry,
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
    let expires = expires.bind()?.unwrap_or_default();
    let text: String = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO vault AS v (user_id, scope, workspace_id, name, credential_type, encrypted_value,
           encryption_iv, encryption_auth_tag, key_version, description, tags, allowed_skills, allowed_agents, metadata,
           expires_at)
         VALUES ($1, $2::vault_scope, $3::uuid, $4, $5::credential_type, $6, $7, $8, $9, $10, $11, $12, $13, '{{}}'::jsonb,
           nullif($14, '')::timestamptz)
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
    .bind(expires)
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
    let expires = expires_at(opt_str(&b, "expiresAt")?);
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
            if let Some(why) = crate::secret_refs::refusal(db, &keys, user, v).await {
                return Ok(bad_reference(&why));
            }
            Some(sealed(&keys, row, v, true)?)
        }
        None => None,
    };
    Ok(
        match update_row(
            db,
            user,
            &id,
            ct,
            description,
            [tags, tools, agents],
            expires,
        )
        .await?
        {
            Some(row) => {
                if row
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(telephony)
                {
                    voice::reset_telephony(Arc::clone(&state));
                }
                Reply::ok(row)
            }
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
    // `credentialName(user, id)`: the caller's row, else (admin) a system row.
    let secret: Option<(String, String)> = sqlx::query_as(
        "SELECT name, user_id FROM vault WHERE id = $1::uuid AND is_active
           AND ((user_id = $2 AND scope = $3::vault_scope) OR ($4 AND user_id = 'system' AND scope = 'system'))
         ORDER BY (user_id = $2) DESC LIMIT 1",
    )
    .bind(&id)
    .bind(user)
    .bind(infer_scope(user))
    .bind(admin)
    .fetch_optional(db)
    .await?;
    let keys = native.vault_keys().await?;
    if let Some((_, owner)) = &secret
        && let Some(why) = crate::secret_refs::refusal(db, &keys, owner, value).await
    {
        return Ok(bad_reference(&why));
    }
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
            if secret.is_some_and(|(name, _)| telephony(&name)) {
                voice::reset_telephony(Arc::clone(&state));
            }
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

    #[test]
    fn telephony_names_are_exact() {
        for name in TELEPHONY_SECRET_NAMES {
            assert!(telephony(name));
            assert!(!telephony(&format!("{name}_backup")));
            assert!(!telephony(&name.to_uppercase()));
        }
    }

    #[test]
    fn login_domains_are_origins() {
        assert_eq!(
            login_domain(" example.com ").as_deref(),
            Some("https://example.com")
        );
        assert_eq!(
            login_domain("http://a.test:8080/").as_deref(),
            Some("http://a.test:8080")
        );
        assert_eq!(login_domain("https://a.test/x"), None);
        assert_eq!(login_domain("https://u:p@a.test"), None);
        assert_eq!(login_domain("*.a.test"), None);
        assert_eq!(login_domain("ftp://a.test"), None);
        assert_eq!(login_domain(""), None);
        assert!(
            login_record(
                r#"{"version":1,"origin":"https://a.test","username":"u","password":"p"}"#
            )
            .is_some()
        );
        assert!(
            login_record(r#"{"version":1,"origin":"http://a.test","username":"u","password":"p"}"#)
                .is_none()
        );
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
