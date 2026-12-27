//! Who sent a request: the auth derive of `createServer` (src/api/server.ts),
//! `SessionManager.validate` (src/security/auth/session.ts) and
//! `ApiTokenManager.validate` (src/security/api-tokens.ts).

use axum::http::HeaderMap;
use chrono::{DateTime, SecondsFormat, Utc};
use octipus_db::kv;
use octipus_security::crypto::sha256_hex;
use octipus_security::tokens::{
    hash_api_token, looks_like_api_token, session_cache_key, user_sessions_key,
};
use serde_json::{Map, Value};
use sqlx::PgPool;

use super::Failure;
use crate::pipeline::client_ip::header;

/// `Principal` (src/security/principal.ts), as far as native routes read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    /// `None`: anonymous.
    pub user: Option<User>,
    /// The workspace the request acts in, after workspace resolution.
    pub workspace: Option<Workspace>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub id: String,
    pub username: String,
    pub is_admin: bool,
    /// Scopes of the API token; empty for a session or an unscoped token.
    pub scopes: Vec<String>,
    /// How the request authenticated.
    pub credential: Credential,
    /// `actorUserId`: the admin acting as this user.
    pub actor_user_id: Option<String>,
}

/// What authenticated a user request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Credential {
    /// A login session (web or mobile app, or the MCP server's password
    /// login), with the `userAgent` its login recorded.
    Session { user_agent: Option<String> },
    /// An API token: no session (scripts, CLI agents' MCP bridge).
    ApiToken,
}

/// `PrincipalKind` as the HTTP derive produces it: `user` (session or API
/// token, `principalFromUser`) or `anonymous`. `service` and `system` never
/// come from a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrincipalKind {
    User,
    Anonymous,
}

/// The MCP server's session when it signs in with a password
/// (`MCP_SERVER_SESSION_AGENT` in src/skills/update.ts).
const MCP_SERVER_SESSION_AGENT: &str = "Mobile: Octipus MCP server";

/// `workspaceKind` plus what a space adds (`withWorkspace` in server.ts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Workspace {
    Personal {
        id: String,
    },
    Shared {
        id: String,
        role: String,
        archived: bool,
    },
}

impl Principal {
    pub const ANONYMOUS: Self = Self {
        user: None,
        workspace: None,
    };

    /// The workspace or space the request acts in, as the `$ws` of
    /// [`octipus_rag::workspace_rule`].
    #[must_use]
    pub fn workspace_id(&self) -> Option<&str> {
        match &self.workspace {
            Some(Workspace::Personal { id } | Workspace::Shared { id, .. }) => Some(id),
            None => None,
        }
    }

    /// `isAuthenticated`.
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.user.is_some()
    }

    /// `isAdmin`.
    #[must_use]
    pub fn is_admin(&self) -> bool {
        self.user.as_ref().is_some_and(|u| u.is_admin)
    }

    /// `kind`.
    #[must_use]
    pub fn kind(&self) -> PrincipalKind {
        if self.user.is_some() {
            PrincipalKind::User
        } else {
            PrincipalKind::Anonymous
        }
    }

    /// `isInPersonWrite` (src/skills/update.ts): a `user` principal on a login
    /// session that is not the MCP server's own login, not impersonated.
    #[must_use]
    pub fn is_in_person_write(&self) -> bool {
        self.kind() == PrincipalKind::User
            && self.user.as_ref().is_some_and(|u| {
                u.actor_user_id.is_none()
                    && matches!(&u.credential, Credential::Session { user_agent }
                        if user_agent.as_deref() != Some(MCP_SERVER_SESSION_AGENT))
            })
    }
}

/// Session and token store parameters.
pub(crate) struct SessionConfig {
    /// TTL of `user-sessions:<id>` (`indexTtlSec`).
    pub index_ttl_secs: i64,
}

/// The bearer token, else the first non-empty `session_token=` cookie value
/// (Node's unanchored `/session_token=([^;]+)/`).
pub(crate) fn presented_token(headers: &HeaderMap) -> Option<String> {
    if let Some(token) =
        header(headers, "authorization").and_then(|a| a.strip_prefix("Bearer ").map(str::to_owned))
    {
        return (!token.is_empty()).then_some(token);
    }
    let cookies = header(headers, "cookie").unwrap_or_default();
    let mut rest = cookies.as_str();
    while let Some(at) = rest.find("session_token=") {
        rest = &rest[at + "session_token=".len()..];
        let value = rest.split(';').next().unwrap_or_default();
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

/// The auth derive for a request outside the artifact host.
pub(crate) async fn derive(
    db: &PgPool,
    headers: &HeaderMap,
    cfg: &SessionConfig,
) -> Result<Principal, Failure> {
    let Some(token) = presented_token(headers) else {
        return Ok(Principal::ANONYMOUS);
    };
    let session = validate_session(db, &token, cfg).await?;
    let user = match session {
        Some(mut user) => {
            if user.is_admin {
                match impersonation_target(db, &token, &user).await {
                    Ok(Some(target)) => user = target,
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(%err, "Impersonation lookup failed; proceeding as admin");
                    }
                }
            }
            Some(user)
        }
        None if looks_like_api_token(&token) => validate_api_token(db, &token).await?,
        None => None,
    };
    Ok(Principal {
        user,
        workspace: None,
    })
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// JS `new Date(value).getTime()` for what `JSON.stringify(Date)` wrote;
/// `None` is `NaN`.
fn js_time(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// `Date.prototype.toISOString`.
fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `SessionManager.validate`: the session's user as it is now in `users`, or
/// `None` (expired, disabled, deleted or remote: the session is revoked).
pub(crate) async fn validate_session(
    db: &PgPool,
    token: &str,
    cfg: &SessionConfig,
) -> Result<Option<User>, Failure> {
    let key = session_cache_key(token);
    let Some(raw) = kv::get(db, &key).await? else {
        return Ok(None);
    };
    let Ok(Value::Object(mut session)) = serde_json::from_str::<Value>(&raw) else {
        return Err(Failure::internal("session record is not a JSON object"));
    };
    let now = now_ms();
    let expires = js_time(session.get("expiresAt"));
    if expires.is_some_and(|e| e < now) {
        revoke(db, token, cfg).await?;
        return Ok(None);
    }
    let user_id = session
        .get("userId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let row: Option<(String, bool, bool, String)> = sqlx::query_as(
        "SELECT username, is_admin, is_active, kind::text FROM users WHERE id = $1::uuid LIMIT 1",
    )
    .bind(&user_id)
    .fetch_optional(db)
    .await?;
    let Some((username, is_admin, true, _)) = row.filter(|r| r.3 != "remote") else {
        tracing::warn!(user_id, "Session rejected");
        revoke(db, token, cfg).await?;
        return Ok(None);
    };
    let user_agent = session
        .get("userAgent")
        .and_then(Value::as_str)
        .map(str::to_owned);
    session.insert("username".into(), Value::from(username.clone()));
    session.insert("isAdmin".into(), Value::Bool(is_admin));
    let stale = js_time(session.get("lastActivityAt")).is_none_or(|last| now - last >= 60_000);
    if stale {
        session.insert("lastActivityAt".into(), Value::from(iso(now)));
        let Some(expires) = expires else {
            return Err(Failure::internal("session without a valid expiresAt"));
        };
        let remaining = ((expires - now) / 1000).max(1);
        kv::set(db, &key, &Value::Object(session).to_string(), remaining).await?;
    }
    Ok(Some(User {
        id: user_id,
        username,
        is_admin,
        scopes: vec![],
        credential: Credential::Session { user_agent },
        actor_user_id: None,
    }))
}

/// `SessionManager.revoke`: drop the session and its index entry, file the
/// `logout` audit row.
async fn revoke(db: &PgPool, token: &str, cfg: &SessionConfig) -> Result<(), Failure> {
    let key = session_cache_key(token);
    let Some(raw) = kv::get(db, &key).await? else {
        return Ok(());
    };
    let session: Map<String, Value> = serde_json::from_str(&raw).unwrap_or_default();
    let user_id = session
        .get("userId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    kv::delete(db, &key).await?;
    let index_key = user_sessions_key(&user_id);
    let hash = sha256_hex(token.as_bytes());
    let index: Vec<Value> = match kv::get(db, &index_key).await? {
        Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        None => vec![],
    };
    let kept: Vec<Value> = index
        .into_iter()
        .filter(|h| h.as_str() != Some(hash.as_str()))
        .collect();
    kv::set(
        db,
        &index_key,
        &Value::Array(kept).to_string(),
        cfg.index_ttl_secs,
    )
    .await?;
    sqlx::query("INSERT INTO audit_log (user_id, action) VALUES ($1, 'logout')")
        .bind(&user_id)
        .execute(db)
        .await?;
    tracing::info!(user_id, "Session revoked");
    Ok(())
}

/// `ApiTokenManager.validate` plus the user lookup of the derive.
pub(crate) async fn validate_api_token(db: &PgPool, token: &str) -> Result<Option<User>, Failure> {
    let hash = hash_api_token(token);
    let row: Option<(String, String, String, bool, bool, Vec<String>)> = sqlx::query_as(
        "SELECT t.id::text, t.user_id::text, t.token_hash, t.revoked_at IS NOT NULL,
                COALESCE(t.expires_at < now(), false), t.scopes
         FROM api_tokens t
         JOIN users u ON u.id = t.user_id AND u.is_active = true AND u.kind = 'local'
         WHERE t.token_hash = $1 LIMIT 1",
    )
    .bind(&hash)
    .fetch_optional(db)
    .await?;
    let Some((token_id, user_id, stored, revoked, expired, scopes)) = row else {
        return Ok(None);
    };
    if !octipus_security::crypto::secure_compare(&stored, &hash) || revoked || expired {
        return Ok(None);
    }
    // Usage stamp, not awaited (Node: fire and forget, failure logged).
    let pool = db.clone();
    tokio::spawn(async move {
        if let Err(err) =
            sqlx::query("UPDATE api_tokens SET last_used_at = now() WHERE id = $1::uuid")
                .bind(&token_id)
                .execute(&pool)
                .await
        {
            tracing::warn!(%err, token_id, "Failed to update last_used_at");
        }
    });
    let user: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT id::text, username, is_admin FROM users WHERE id = $1::uuid LIMIT 1",
    )
    .bind(&user_id)
    .fetch_optional(db)
    .await?;
    Ok(user.map(|(id, username, is_admin)| User {
        id,
        username,
        is_admin,
        scopes,
        credential: Credential::ApiToken,
        actor_user_id: None,
    }))
}

/// Resolve a live impersonation into the target's identity for this request.
async fn impersonation_target(
    db: &PgPool,
    token: &str,
    actor: &User,
) -> Result<Option<User>, Failure> {
    let row: Option<(String, String, Option<String>, Option<bool>)> = sqlx::query_as(
        "SELECT s.id::text, s.target_user_id::text, u.username, u.is_admin
         FROM impersonation_sessions s
         LEFT JOIN users u ON u.id = s.target_user_id AND u.is_active AND u.kind = 'local'
         WHERE s.actor_session_hash = $1 AND s.actor_user_id = $2::uuid
           AND s.ended_at IS NULL AND s.expires_at > now()
         LIMIT 1",
    )
    .bind(sha256_hex(token.as_bytes()))
    .bind(&actor.id)
    .fetch_optional(db)
    .await?;
    match row {
        Some((_, id, Some(username), Some(is_admin))) => Ok(Some(User {
            id,
            username,
            is_admin,
            scopes: Vec::new(),
            credential: actor.credential.clone(),
            actor_user_id: Some(actor.id.clone()),
        })),
        Some((id, ..)) => {
            finish_impersonation(db, token, "target_inactive", Some(&id)).await?;
            Ok(None)
        }
        None => Ok(None),
    }
}

/// End the token's impersonation and audit both identities in one transaction.
pub(crate) async fn stop_impersonation(
    db: &PgPool,
    token: &str,
) -> Result<Option<String>, Failure> {
    finish_impersonation(db, token, "explicit", None).await
}

async fn finish_impersonation(
    db: &PgPool,
    token: &str,
    reason: &str,
    active_id: Option<&str>,
) -> Result<Option<String>, Failure> {
    let mut tx = db.begin().await?;
    let stopped: Option<(String, String, String)> = sqlx::query_as(
        "UPDATE impersonation_sessions SET ended_at = now(), ended_reason = $2
         WHERE actor_session_hash = $1 AND ended_at IS NULL
           AND ($3::uuid IS NULL OR id = $3::uuid)
         RETURNING id::text, actor_user_id::text, target_user_id::text",
    )
    .bind(sha256_hex(token.as_bytes()))
    .bind(reason)
    .bind(active_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, actor, target)) = stopped else {
        return Ok(None);
    };
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
         VALUES ($1, 'logout', 'impersonation_session', $3, jsonb_build_object(
                    'impersonate', true, 'targetUserId', $2::text, 'endedReason', $4::text)),
                ($2, 'logout', 'impersonation_session', $3, jsonb_build_object(
                    'impersonate', true, 'actorUserId', $1::text, 'endedReason', $4::text))",
    )
    .bind(&actor)
    .bind(&target)
    .bind(&id)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    tracing::info!(
        actor_user_id = actor,
        target_user_id = target,
        reason,
        "Admin impersonation stopped"
    );
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn bearer_wins_over_cookie_and_empty_bearer_is_anonymous() {
        let h = headers(&[
            ("authorization", "Bearer abc"),
            ("cookie", "session_token=zzz"),
        ]);
        assert_eq!(presented_token(&h).as_deref(), Some("abc"));
        assert_eq!(
            presented_token(&headers(&[
                ("authorization", "Bearer "),
                ("cookie", "session_token=z")
            ])),
            None
        );
        // A non-Bearer scheme falls back to the cookie, like Node.
        let basic = headers(&[
            ("authorization", "Basic abc"),
            ("cookie", "a=1; session_token=tok; b=2"),
        ]);
        assert_eq!(presented_token(&basic).as_deref(), Some("tok"));
        assert_eq!(
            presented_token(&headers(&[("authorization", "bearer abc")])),
            None
        );
    }

    #[test]
    fn cookie_match_is_unanchored_and_skips_empty_values() {
        assert_eq!(
            presented_token(&headers(&[("cookie", "xsession_token=one")])).as_deref(),
            Some("one")
        );
        assert_eq!(
            presented_token(&headers(&[("cookie", "session_token=; session_token=two")]))
                .as_deref(),
            Some("two")
        );
        assert_eq!(
            presented_token(&headers(&[("cookie", "session_token=")])),
            None
        );
        assert_eq!(presented_token(&HeaderMap::new()), None);
    }

    #[test]
    fn iso_and_js_time_round_trip_like_date() {
        assert_eq!(iso(1_764_055_020_123), "2025-11-25T07:17:00.123Z");
        assert_eq!(
            js_time(Some(&Value::from("2025-11-25T07:17:00.123Z"))),
            Some(1_764_055_020_123)
        );
        assert_eq!(js_time(Some(&Value::from("garbage"))), None);
        assert_eq!(js_time(None), None);
    }

    #[test]
    fn anonymous_principal_is_neither_authenticated_nor_admin() {
        assert!(!Principal::ANONYMOUS.is_authenticated());
        assert!(!Principal::ANONYMOUS.is_admin());
        assert_eq!(Principal::ANONYMOUS.kind(), PrincipalKind::Anonymous);
        assert!(!Principal::ANONYMOUS.is_in_person_write());
    }

    fn with(credential: Credential, actor: Option<&str>) -> Principal {
        Principal {
            user: Some(User {
                id: "u".into(),
                username: "u".into(),
                is_admin: false,
                scopes: vec![],
                credential,
                actor_user_id: actor.map(str::to_owned),
            }),
            workspace: None,
        }
    }

    #[test]
    fn in_person_write_needs_an_own_login_session_that_is_not_the_mcp_server() {
        let session = |ua: Option<&str>| Credential::Session {
            user_agent: ua.map(str::to_owned),
        };
        let web = with(session(Some("Mozilla/5.0")), None);
        assert_eq!(web.kind(), PrincipalKind::User);
        assert!(web.is_in_person_write());
        // A session without a recorded user agent is still a person's login.
        assert!(with(session(None), None).is_in_person_write());
        let token = with(Credential::ApiToken, None);
        assert_eq!(token.kind(), PrincipalKind::User);
        assert!(!token.is_in_person_write());
        assert!(!with(session(Some(MCP_SERVER_SESSION_AGENT)), None).is_in_person_write());
        // Exact match only, like Node's `!==`.
        assert!(with(session(Some("Mobile: Octipus MCP server ")), None).is_in_person_write());
        assert!(!with(session(Some("Mozilla/5.0")), Some("admin")).is_in_person_write());
    }
}
