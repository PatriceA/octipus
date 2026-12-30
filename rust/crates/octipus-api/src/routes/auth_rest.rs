//! The signed-in user's own auth surface that needs no credential check:
//! `/api/auth/me`, `registration`, `ws-ticket`, `logout`, the preferences
//! (`recovery-policy`, `timezone`, `distill-nudge`), personal API tokens
//! (src/api/routes/api-tokens.ts, `ApiTokenManager`), channel bindings
//! (src/api/routes/channel-bindings.ts, `ChannelBindingManager`) and the
//! channel link code (`/link`, src/channels/linking.ts).
//!
//! Native-safe (consistency audit, docs/handoffs/90cc9997.md): sessions
//! live in `kv_store` under Node's keys (`devices::create`), and Node keeps
//! no cache of users, tokens or bindings, so a write here is seen by both
//! processes on their next read.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_security::crypto::sha256_hex;
use octipus_security::tokens::{clear_session_cookie, generate_api_token, request_is_https};
use serde_json::{Map, Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use super::devices::{self, NewSession};
use super::notes::{body_object, rows, utf16_len};
use super::spaces::{iso, parse_js_date};
use super::tasks::rank::{is_valid_tz, note_zone};
use crate::AppState;
use crate::pipeline::{ClientAddr, Failure, Native, Principal, Reply};

/// `API_SCOPES`, in `KNOWN_API_SCOPES` order.
const KNOWN_SCOPES: [&str; 4] = ["api:chat", "api:read", "api:write", "api:admin"];

/// `DISPLAY_PREFIX_LEN`.
pub(crate) const DISPLAY_PREFIX_LEN: usize = 12;

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn unauthenticated(message: &str) -> Reply {
    error(StatusCode::UNAUTHORIZED, message)
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

fn user_id(p: &Principal) -> Option<&str> {
    p.user.as_ref().map(|u| u.id.as_str())
}

fn refuse_impersonated_preference(principal: &Principal) -> Option<Reply> {
    principal
        .user
        .as_ref()
        .filter(|user| user.actor_user_id.is_some())
        .map(|_| {
            error(
                StatusCode::FORBIDDEN,
                "Not available while acting as another user.",
            )
        })
}

fn user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::USER_AGENT)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .filter(|s| !s.is_empty())
}

/// A `t.String({ minLength, maxLength })` member (UTF-16 lengths).
fn sized<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<&'a str, Failure> {
    match b.get(key) {
        Some(Value::String(s)) if (min..=max).contains(&utf16_len(s)) => Ok(s),
        _ => Err(invalid()),
    }
}

fn flag(b: &Map<String, Value>, key: &str) -> Result<bool, Failure> {
    b.get(key).and_then(Value::as_bool).ok_or_else(invalid)
}

fn one(text: Option<String>) -> Result<Option<Value>, Failure> {
    Ok(rows(&text.into_iter().collect::<Vec<_>>())?.pop())
}

/// `auditRepository.log` of a user's own change.
pub(crate) async fn audit(
    db: &PgPool,
    user: &str,
    action: &str,
    resource: (&str, &str),
    details: &Value,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, $2::audit_action, $3, $4, $5::jsonb)",
    )
    .bind(user)
    .bind(action)
    .bind(resource.0)
    .bind(resource.1)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

// ── me, registration, ws-ticket, logout ──────────────────────────────────

/// `GET /api/auth/me`: the effective user and, when impersonating, the actor.
pub(crate) async fn me(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(unauthenticated("Not authenticated"));
    };
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT json_build_object('id', u.id, 'username', u.username, 'email', u.email,
             'isAdmin', u.is_admin, 'installModels', u.is_admin OR u.install_models,
             'totpEnabled', u.totp_enabled, 'preferences', u.preferences,
             'channelBindings', COALESCE(NULLIF(u.channel_bindings, 'null'::jsonb), '[]'::jsonb),
             'createdAt', {}, 'actorUserId', $2::uuid, 'actorUsername', actor.username)::text
         FROM users u LEFT JOIN users actor ON actor.id = $2::uuid
         WHERE u.id = $1::uuid",
        iso("u.created_at")
    )))
    .bind(&user.id)
    .bind(user.actor_user_id.as_deref())
    .fetch_optional(state.db()?)
    .await?;
    Ok(Reply::ok(
        one(row)?.unwrap_or_else(|| json!({ "error": "User not found" })),
    ))
}

/// `GET /api/auth/registration` (public): the mode, whether no local
/// account exists yet, and whether this caller then needs the setup code.
pub(crate) async fn registration(
    State(state): State<Arc<AppState>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    let native = native(&state)?;
    let mode = native
        .settings()
        .current()
        .await
        .and_then(|s| {
            s.service
                .get("security.registration")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "open".to_owned());
    let any: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE kind = 'local')")
        .fetch_one(&native.db)
        .await?;
    let setup_code = !any && !crate::first_account::local_request(peer.as_deref(), &headers);
    Ok(Reply::ok(
        json!({ "mode": mode, "firstAccount": !any, "setupCodeRequired": setup_code }),
    ))
}

/// `GET /api/auth/ws-ticket`: a 60 s session for a socket sign-in.
pub(crate) async fn ws_ticket(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    headers: HeaderMap,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Not authenticated"));
    };
    let agent = user_agent(&headers);
    let opts = NewSession {
        ip: ip.as_deref(),
        user_agent: agent.as_deref(),
        ttl_ms: Some(60_000.0),
        channel: Some(("web", "ws-ticket")),
    };
    let (token, session) = devices::create(native(&state)?, user, &opts)
        .await?
        .ok_or_else(|| Failure::internal("Account is disabled"))?;
    Ok(Reply::ok(
        json!({ "token": token, "expiresAt": session.get("expiresAt") }),
    ))
}

/// `clearSessionCookie(request)` for this request.
pub(crate) fn cleared_cookie(headers: &HeaderMap) -> HeaderValue {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    HeaderValue::from_str(&clear_session_cookie(request_is_https(proto, false)))
        .unwrap_or_else(|_| HeaderValue::from_static("session_token=; Max-Age=0"))
}

/// `POST /api/auth/logout`: the bearer's session, else the cookie's.
pub(crate) async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let token = match auth.as_deref().and_then(|a| a.strip_prefix("Bearer ")) {
        Some(t) => Some(t.to_owned()),
        // `/session_token=([^;]+)/` on the raw cookie header.
        None => headers
            .get(header::COOKIE)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .and_then(|c| {
                c.split_once("session_token=")
                    .map(|(_, rest)| rest.split(';').next().unwrap_or_default().to_owned())
            })
            .filter(|t| !t.is_empty()),
    };
    if let Some(token) = token {
        devices::revoke_token(native(&state)?, &token).await?;
    }
    Ok((
        [(header::SET_COOKIE, cleared_cookie(&headers))],
        Reply::ok(json!({ "success": true })),
    )
        .into_response())
}

// ── preferences ──────────────────────────────────────────────────────────

/// Set one boolean preference with `jsonb_set`; its stored value after.
async fn set_flag(db: &PgPool, user: &str, key: &str, on: bool) -> Result<Option<Value>, Failure> {
    let prefs: Option<Option<String>> = sqlx::query_scalar(
        "UPDATE users SET preferences = jsonb_set(COALESCE(preferences, '{}'::jsonb), ARRAY[$2], to_jsonb($3::boolean)),
             updated_at = now()
         WHERE id = $1::uuid RETURNING preferences::text",
    )
    .bind(user)
    .bind(key)
    .bind(on)
    .fetch_optional(db)
    .await?;
    Ok(prefs.map(|p| {
        p.and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get(key).cloned())
            .unwrap_or(Value::Null)
    }))
}

/// A preference write's audit row; a failure is logged, the write stands.
async fn audit_setting(db: &PgPool, user: &str, setting: &str, enabled: bool) {
    let details = json!({ "setting": setting, "enabled": enabled });
    if let Err(err) = audit(db, user, "settings_changed", ("user", user), &details).await {
        tracing::error!(
            ?err,
            user_id = user,
            setting,
            "Preference saved but audit write failed"
        );
    }
}

/// `PUT /api/auth/recovery-policy`.
pub(crate) async fn recovery_policy(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let on = flag(&b, "autoApproveRecovery")?;
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    let db = state.db()?;
    let Some(stored) = set_flag(db, user, "autoApproveRecovery", on).await? else {
        return Ok(error(StatusCode::NOT_FOUND, "Account not found"));
    };
    audit_setting(db, user, "preferences.autoApproveRecovery", on).await;
    Ok(Reply::ok(
        json!({ "autoApproveRecovery": stored == Value::Bool(true) }),
    ))
}

/// `PUT /api/auth/distill-nudge` (src/api/routes/distill-nudge.ts).
pub(crate) async fn distill_nudge(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let on = flag(&b, "enabled")?;
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Not authenticated"));
    };
    if let Some(reply) = refuse_impersonated_preference(&principal) {
        return Ok(reply);
    }
    let db = state.db()?;
    let Some(stored) = set_flag(db, user, "distillNudge", on).await? else {
        return Ok(error(StatusCode::NOT_FOUND, "Account not found"));
    };
    audit_setting(db, user, "preferences.distillNudge", on).await;
    Ok(Reply::ok(
        json!({ "distillNudge": stored != Value::Bool(false) }),
    ))
}

/// `PUT /api/auth/timezone`: `device` only by `rememberDeviceTimezone`'s
/// rules; `user` and `follow` always written (`follow` as `device`).
pub(crate) async fn timezone(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let tz = sized(&b, "timezone", 1, 64)?;
    let Some(source @ ("device" | "user" | "follow")) = b.get("source").and_then(Value::as_str)
    else {
        return Err(invalid());
    };
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    if let Some(reply) = refuse_impersonated_preference(&principal) {
        return Ok(reply);
    }
    let db = state.db()?;
    if !is_valid_tz(db, tz).await? {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            &format!("Unknown time zone \"{tz}\""),
        ));
    }
    if source == "device" {
        note_zone(db, user, Some(tz)).await;
    } else {
        let value = json!({
            "timezone": tz,
            "timezoneSource": if source == "user" { "user" } else { "device" },
        });
        sqlx::query(
            "UPDATE users SET preferences = COALESCE(preferences, '{}'::jsonb) || $2::jsonb, updated_at = now()
             WHERE id = $1::uuid",
        )
        .bind(user)
        .bind(value.to_string())
        .execute(db)
        .await?;
    }
    let (zone, zone_source): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT preferences->>'timezone', preferences->>'timezoneSource' FROM users WHERE id = $1::uuid",
    )
    .bind(user)
    .fetch_optional(db)
    .await?
    .unwrap_or_default();
    Ok(Reply::ok(
        json!({ "timezone": zone, "timezoneSource": zone_source }),
    ))
}

// ── API tokens ───────────────────────────────────────────────────────────

/// `rowToSummary` on alias `t`.
fn token_json() -> String {
    format!(
        "json_build_object('id', t.id, 'name', t.name, 'prefix', t.prefix, 'scopes', COALESCE(t.scopes, '{{}}'),
           'expiresAt', {}, 'lastUsedAt', {}, 'revokedAt', {}, 'createdAt', {})::text",
        iso("t.expires_at"),
        iso("t.last_used_at"),
        iso("t.revoked_at"),
        iso("t.created_at")
    )
}

/// `GET /api/auth/api-tokens`: newest first.
pub(crate) async fn tokens(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM api_tokens t WHERE t.user_id = $1::uuid ORDER BY t.created_at DESC",
        token_json()
    )))
    .bind(user)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "tokens": rows(&texts)? })))
}

/// `validateRequestedScopes`: the distinct scopes in first-seen order, or
/// the refusal text.
fn checked_scopes(scopes: &[&str]) -> Result<Vec<String>, String> {
    let mut seen: Vec<String> = vec![];
    for s in scopes {
        if !KNOWN_SCOPES.contains(s) {
            return Err(format!(
                "Unknown scope \"{s}\". Known scopes: {}",
                KNOWN_SCOPES.join(", ")
            ));
        }
        if !seen.iter().any(|x| x == s) {
            seen.push((*s).to_owned());
        }
    }
    Ok(seen)
}

/// `POST /api/auth/api-tokens`: the plaintext appears in this answer only.
pub(crate) async fn issue_token(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let name = sized(&b, "name", 1, 100)?;
    let scopes: Vec<&str> = match b.get("scopes") {
        None => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().ok_or_else(invalid))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(invalid()),
    };
    let expires = match b.get("expiresAt") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(invalid()),
    };
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    // `body.expiresAt ? new Date(..) : null`: an empty string is no expiry.
    let expires_ms = match expires.filter(|e| !e.is_empty()) {
        None => None,
        Some(e) => match parse_js_date(e) {
            Some(ms) => Some(ms),
            None => {
                return Ok(error(
                    StatusCode::BAD_REQUEST,
                    "Invalid expiresAt — must be ISO-8601",
                ));
            }
        },
    };
    let scopes = match checked_scopes(&scopes) {
        Ok(s) => s,
        Err(message) => return Ok(error(StatusCode::BAD_REQUEST, &message)),
    };
    let db = state.db()?;
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM users WHERE id = $1::uuid")
        .bind(user)
        .fetch_optional(db)
        .await?;
    match kind.as_deref() {
        None => return Err(Failure::internal("API token owner not found")),
        Some("local") => {}
        Some(_) => {
            return Err(Failure::internal(
                "Members from other installs cannot hold API tokens here",
            ));
        }
    }
    let plaintext = generate_api_token().map_err(|e| Failure::internal(e.to_string()))?;
    let prefix: String = plaintext.chars().take(DISPLAY_PREFIX_LEN).collect();
    let (id, text): (String, String) = sqlx::query_as(AssertSqlSafe(format!(
        "INSERT INTO api_tokens AS t (user_id, name, token_hash, prefix, scopes, expires_at, metadata)
         VALUES ($1::uuid, $2, $3, $4, $5::text[], to_timestamp($6::float8 / 1000), '{{}}'::jsonb)
         RETURNING t.id::text, {}",
        token_json()
    )))
    .bind(user)
    .bind(name)
    .bind(sha256_hex(plaintext.as_bytes()))
    .bind(&prefix)
    .bind(&scopes)
    .bind(expires_ms)
    .fetch_one(db)
    .await?;
    audit(
        db,
        user,
        "credential_created",
        ("api_token", &id),
        &json!({ "name": name, "prefix": prefix }),
    )
    .await?;
    tracing::info!(user_id = user, token_id = id, name, "API token issued");
    let mut out = Map::new();
    out.insert("token".into(), plaintext.into());
    if let Some(Value::Object(summary)) = one(Some(text))? {
        out.extend(summary);
    }
    Ok(Reply::status(StatusCode::CREATED, Value::Object(out)))
}

/// `DELETE /api/auth/api-tokens/{id}`: the caller's own, not yet revoked.
pub(crate) async fn revoke_token(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    let db = state.db()?;
    // A non-uuid id reaches Postgres as a uuid, as in Node (its 500).
    let row: Option<(String, String)> = sqlx::query_as(
        "UPDATE api_tokens SET revoked_at = now()
         WHERE id = $1::uuid AND revoked_at IS NULL AND user_id = $2::uuid RETURNING name, prefix",
    )
    .bind(&id)
    .bind(user)
    .fetch_optional(db)
    .await?;
    let Some((name, prefix)) = row else {
        return Ok(error(StatusCode::NOT_FOUND, "Token not found"));
    };
    audit(
        db,
        user,
        "credential_deleted",
        ("api_token", &id),
        &json!({ "name": name, "prefix": prefix, "admin": false }),
    )
    .await?;
    Ok(Reply::ok(json!({ "revoked": true })))
}

// ── channel bindings ─────────────────────────────────────────────────────

/// A `channel_identities` row on alias `c`.
fn binding_json() -> String {
    format!(
        "json_build_object('id', c.id, 'userId', c.user_id, 'channelType', c.channel_type,
           'externalId', c.external_id, 'externalHandle', c.external_handle, 'metadata', c.metadata,
           'verifiedAt', {}, 'createdAt', {})::text",
        iso("c.verified_at"),
        iso("c.created_at")
    )
}

/// `GET /api/auth/channel-bindings` (no `ORDER BY`, as Node).
pub(crate) async fn bindings(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    let texts: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT {} FROM channel_identities c WHERE c.user_id = $1::uuid",
        binding_json()
    )))
    .bind(user)
    .fetch_all(state.db()?)
    .await?;
    Ok(Reply::ok(json!({ "bindings": rows(&texts)? })))
}

/// `(id, channel type, external id, handle, expired, redeemed by)` of a link code.
type LinkCode = (String, String, String, Option<String>, bool, Option<String>);

/// `ChannelBindingManager.redeem`: the binding, or the refusal reason.
async fn redeem_code(
    db: &PgPool,
    user: &str,
    code: &str,
) -> Result<Result<Value, &'static str>, Failure> {
    // `code.trim().toUpperCase()`.
    let upper = crate::pipeline::js_trim(code).to_uppercase();
    let row: Option<LinkCode> = sqlx::query_as(
        "SELECT id::text, channel_type, external_id, external_handle, expires_at < now(),
                CASE WHEN redeemed_at IS NOT NULL THEN COALESCE(redeemed_by_user_id::text, '') END
         FROM channel_link_codes WHERE code = $1 LIMIT 1",
    )
    .bind(&upper)
    .fetch_optional(db)
    .await?;
    let Some((code_id, kind, external, handle, expired, redeemed_by)) = row else {
        return Ok(Err("unknown_code"));
    };
    if expired {
        return Ok(Err("expired"));
    }
    let existing = || async {
        let text: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT {} FROM channel_identities c WHERE c.channel_type = $1 AND c.external_id = $2 LIMIT 1",
            binding_json()
        )))
        .bind(&kind)
        .bind(&external)
        .fetch_optional(db)
        .await?;
        one(text)
    };
    if let Some(by) = redeemed_by {
        // Idempotent for the same user; otherwise refused.
        if by == user
            && let Some(b) = existing().await?
        {
            return Ok(Ok(b));
        }
        return Ok(Err("already_redeemed"));
    }
    let created: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "INSERT INTO channel_identities AS c (user_id, channel_type, external_id, external_handle, verified_at)
         VALUES ($1::uuid, $2, $3, $4, now()) ON CONFLICT DO NOTHING RETURNING {}",
        binding_json()
    )))
    .bind(user)
    .bind(&kind)
    .bind(&external)
    .bind(handle.as_deref())
    .fetch_optional(db)
    .await?;
    // `None`: the unique `(channel_type, external_id)` row already exists.
    let binding = if let Some(b) = one(created)? {
        b
    } else {
        let Some(b) = existing().await? else {
            return Err(Failure::internal("channel binding conflict without a row"));
        };
        if b.get("userId").and_then(Value::as_str) != Some(user) {
            return Ok(Err("already_bound_to_another_user"));
        }
        b
    };
    sqlx::query(
        "UPDATE channel_link_codes SET redeemed_at = now(), redeemed_by_user_id = $2::uuid WHERE id = $1::uuid",
    )
    .bind(&code_id)
    .bind(user)
    .execute(db)
    .await?;
    let binding_id = binding
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    audit(
        db,
        user,
        "credential_created",
        ("channel_binding", binding_id),
        &json!({ "channelType": kind, "externalId": external }),
    )
    .await?;
    Ok(Ok(binding))
}

/// `POST /api/auth/channel-bindings/redeem`.
pub(crate) async fn redeem(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let code = sized(&b, "code", 6, 12)?;
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    Ok(match redeem_code(state.db()?, user, code).await? {
        Ok(binding) => Reply::status(StatusCode::CREATED, binding),
        Err(reason @ "already_bound_to_another_user") => error(StatusCode::CONFLICT, reason),
        Err(reason) => error(StatusCode::BAD_REQUEST, reason),
    })
}

/// `DELETE /api/auth/channel-bindings/{channelType}/{externalId}`: the
/// caller's own binding, and every user's legacy JSONB copy of that chat.
// ponytail: the router decodes `externalId` once; Node's handler decodes
// Elysia's decoded value a second time (`decodeURIComponent`), which only
// differs for an id that itself contains a `%` escape.
pub(crate) async fn unbind(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path((kind, external)): Path<(String, String)>,
) -> Result<Reply, Failure> {
    let Some(user) = user_id(&principal) else {
        return Ok(unauthenticated("Authentication required"));
    };
    let db = state.db()?;
    let id: Option<String> = sqlx::query_scalar(
        "DELETE FROM channel_identities WHERE channel_type = $1 AND external_id = $2 AND user_id = $3::uuid
         RETURNING id::text",
    )
    .bind(&kind)
    .bind(&external)
    .bind(user)
    .fetch_optional(db)
    .await?;
    let Some(id) = id else {
        return Ok(error(StatusCode::NOT_FOUND, "Binding not found"));
    };
    // Left behind, the legacy fallback would resolve the chat again.
    if let Err(err) = sqlx::query(
        "UPDATE users u SET channel_bindings = COALESCE((
             SELECT jsonb_agg(e ORDER BY n) FROM jsonb_array_elements(
               CASE jsonb_typeof(u.channel_bindings) WHEN 'array' THEN u.channel_bindings
                 WHEN 'string' THEN (u.channel_bindings #>> '{}')::jsonb ELSE '[]'::jsonb END)
               WITH ORDINALITY AS x(e, n)
             WHERE NOT (e->>'channelType' = $1 AND e->>'channelUserId' = $2)), '[]'::jsonb),
           updated_at = now()
         WHERE u.channel_bindings::text LIKE '%' || replace(replace(replace($2, '\\', '\\\\'), '%', '\\%'), '_', '\\_') || '%'",
    )
    .bind(&kind)
    .bind(&external)
    .execute(db)
    .await
    {
        tracing::warn!(?err, channel_type = kind, "Removing legacy channel binding after unbind failed");
    }
    audit(
        db,
        user,
        "credential_deleted",
        ("channel_binding", &id),
        &json!({ "channelType": kind, "externalId": external, "admin": false }),
    )
    .await?;
    if kind == "telegram" {
        tokio::spawn(crate::hosted_relay::telegram_revoke(
            Arc::clone(&state),
            external,
        ));
    }
    Ok(Reply::ok(json!({ "unbound": true })))
}

/// `POST /api/auth/link`: `redeemLinkCode`, 10 tries per user per 5 min.
pub(crate) async fn link(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let code = sized(&b, "code", 6, 6)?;
    let Some(user) = user_id(&principal) else {
        return Ok(Reply::ok(json!({ "error": "Not authenticated" })));
    };
    let db = state.db()?;
    let (allowed, _, _) = crate::pipeline::check(db, &format!("link:{user}"), 10.0, 300).await?;
    if !allowed {
        return Ok(error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many link attempts. Try again later.",
        ));
    }
    let binding = match redeem_code(db, user, code).await? {
        Ok(b) => b,
        Err(reason) => {
            let message = match reason {
                "unknown_code" | "expired" => "Invalid or expired link code",
                "already_redeemed" => "This code has already been used",
                "already_bound_to_another_user" => {
                    "This channel account is already linked to another user"
                }
                _ => "Could not link the channel",
            };
            return Ok(Reply::ok(json!({ "error": message })));
        }
    };
    // The legacy JSONB mirror; best effort, the canonical row stands.
    let mut entry = Map::new();
    entry.insert("channelType".into(), binding["channelType"].clone());
    entry.insert("channelUserId".into(), binding["externalId"].clone());
    if let Some(h) = binding.get("externalHandle").filter(|h| !h.is_null()) {
        entry.insert("channelUserName".into(), h.clone());
    }
    entry.insert("isVerified".into(), true.into());
    entry.insert("createdAt".into(), binding["createdAt"].clone());
    if let Err(err) = sqlx::query(
        "UPDATE users SET channel_bindings = (CASE jsonb_typeof(channel_bindings) WHEN 'array' THEN channel_bindings
             WHEN 'string' THEN (channel_bindings #>> '{}')::jsonb ELSE '[]'::jsonb END) || jsonb_build_array($2::jsonb),
           updated_at = now()
         WHERE id = $1::uuid",
    )
    .bind(user)
    .bind(Value::Object(entry).to_string())
    .execute(db)
    .await
    {
        tracing::warn!(?err, user_id = user, "Legacy JSONB mirror after redeem failed");
    }
    Ok(Reply::ok(json!({ "success": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_are_known_and_distinct() {
        assert_eq!(
            checked_scopes(&["api:read", "api:read", "api:chat"]),
            Ok(vec!["api:read".to_owned(), "api:chat".to_owned()])
        );
        assert_eq!(
            checked_scopes(&["everything"]),
            Err("Unknown scope \"everything\". Known scopes: api:chat, api:read, api:write, api:admin".to_owned())
        );
    }
}
