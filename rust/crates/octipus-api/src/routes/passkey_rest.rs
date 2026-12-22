//! Passkey enrolment and sign-in (src/api/routes/auth.ts `/passkey/*`,
//! src/security/auth/passkey.ts) over `octipus_security::passkey`.
//!
//! Challenges live in `kv_store` under Node's `passkey-challenge:<userId>`
//! (`anonymous` for a sign-in without a user) for 300 s, so an options call
//! answered by one process verifies in the other. Whatever Node throws
//! (expired challenge, unknown user, a refused response) is a 500 here too.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_db::kv;
use octipus_security::passkey::{
    Expected, PasskeyCredential, authentication_options, registration_options,
    verify_authentication, verify_registration,
};
use octipus_security::tokens::{request_is_https, session_cookie};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::devices::{self, NewSession};
use super::notes::body_object;
use crate::AppState;
use crate::pipeline::{self, ClientAddr, Failure, Native, Principal, Reply};

/// `challengeCache = new Cache(300)`.
const CHALLENGE_TTL: i64 = 300;
const REMOTE: &str = "Members from other installs cannot sign in here";

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

fn fail(e: impl std::fmt::Display) -> Failure {
    Failure::internal(e.to_string())
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

/// `security.passkeyRpId`, `passkeyRpName`, `passkeyOrigin`.
struct Rp {
    id: String,
    name: String,
    origin: String,
}

fn rp(native: &Native) -> Rp {
    let env = native.settings().env();
    let get = |k: &str, d: &str| {
        env.get(k)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| d.to_owned())
    };
    Rp {
        id: get("PASSKEY_RP_ID", "localhost"),
        name: get("PASSKEY_RP_NAME", "Octipus"),
        origin: get("PASSKEY_ORIGIN", "http://localhost:3000"),
    }
}

fn challenge_key(id: &str) -> String {
    format!("passkey-challenge:{id}")
}

/// `(username, kind, stored credentials)` of a user.
async fn user_row(
    db: &PgPool,
    id: &str,
) -> Result<Option<(String, String, Vec<PasskeyCredential>)>, Failure> {
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT username, kind::text, passkey_credentials::text FROM users WHERE id::text = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    row.map(|(name, kind, creds)| {
        let creds = creds
            .map(|c| serde_json::from_str(&c).map_err(fail))
            .transpose()?
            .unwrap_or_default();
        Ok((name, kind, creds))
    })
    .transpose()
}

async fn store_challenge(db: &PgPool, id: &str, challenge: &str) -> Result<(), Failure> {
    let value = json!({ "challenge": challenge }).to_string();
    kv::set(db, &challenge_key(id), &value, CHALLENGE_TTL).await?;
    Ok(())
}

async fn take_challenge(db: &PgPool, id: &str) -> Result<Option<String>, Failure> {
    Ok(kv::get(db, &challenge_key(id))
        .await?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v["challenge"].as_str().map(str::to_owned)))
}

fn random_challenge() -> Result<[u8; 32], Failure> {
    octipus_security::crypto::random_bytes::<32>().map_err(fail)
}

fn not_authenticated() -> Reply {
    Reply::ok(json!({ "error": "Not authenticated" }))
}

/// `POST /api/auth/passkey/register/options`.
pub(crate) async fn register_options(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    let (_, kind, creds) = user_row(&native.db, &user.id)
        .await?
        .ok_or_else(|| Failure::internal("User not found"))?;
    if kind == "remote" {
        return Err(Failure::internal(REMOTE));
    }
    let rp = rp(native);
    let options = registration_options(
        &rp.name,
        &rp.id,
        &user.id,
        &user.username,
        &creds,
        &random_challenge()?,
    )
    .map_err(fail)?;
    store_challenge(&native.db, &user.id, &options.challenge).await?;
    Ok(Reply::ok(serde_json::to_value(&options).map_err(fail)?))
}

/// `POST /api/auth/passkey/register/verify` `{ response, deviceName? }`.
pub(crate) async fn register_verify(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    // `response: t.Any()` must be present; `deviceName: t.Optional(t.String())`.
    let response = b.get("response").ok_or_else(invalid)?;
    let device = match b.get("deviceName") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid()),
    };
    let Some(user) = principal.user.as_ref() else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    let db = &native.db;
    let challenge = take_challenge(db, &user.id)
        .await?
        .ok_or_else(|| Failure::internal("Challenge expired or not found"))?;
    kv::delete(db, &challenge_key(&user.id)).await?;
    let rp = rp(native);
    let expected = Expected {
        challenge: &challenge,
        origin: &rp.origin,
        rp_id: &rp.id,
        require_user_verification: true,
    };
    let verification =
        verify_registration(response, &expected, chrono::Utc::now().timestamp_millis())
            .map_err(fail)?;
    let Some(info) = verification.info.filter(|_| verification.verified) else {
        return Err(Failure::internal("Registration verification failed"));
    };
    let (_, _, mut creds) = user_row(db, &user.id)
        .await?
        .ok_or_else(|| Failure::internal("User not found"))?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    creds.push(PasskeyCredential::registered(&info, response, device, now));
    sqlx::query(
        "UPDATE users SET passkey_credentials = $2::jsonb, updated_at = now() WHERE id::text = $1",
    )
    .bind(&user.id)
    .bind(serde_json::to_string(&creds).map_err(fail)?)
    .execute(db)
    .await?;
    tracing::info!(user_id = user.id, "Passkey registered");
    Ok(Reply::ok(json!({ "verified": true })))
}

/// `POST /api/auth/passkey/auth/options` `{ userId? }`.
pub(crate) async fn auth_options(
    State(state): State<Arc<AppState>>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b: Map<String, Value> = if bytes.is_empty() {
        Map::new()
    } else {
        body_object(&bytes)?
    };
    let user = match b.get("userId") {
        None => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Err(invalid()),
    };
    let native = native(&state)?;
    let user = user.filter(|u| !u.is_empty());
    let mut allow = None;
    if let Some(id) = user
        && let Some((_, kind, creds)) = user_row(&native.db, id).await?
    {
        if kind == "remote" {
            return Err(Failure::internal(REMOTE));
        }
        allow = Some(creds);
    }
    let options = authentication_options(&rp(native).id, allow.as_deref(), &random_challenge()?)
        .map_err(fail)?;
    store_challenge(&native.db, user.unwrap_or("anonymous"), &options.challenge).await?;
    Ok(Reply::ok(serde_json::to_value(&options).map_err(fail)?))
}

/// `auditRepository.logLoginFailed(username, ip, reason)`.
async fn login_failed(
    db: &PgPool,
    username: &str,
    ip: Option<&str>,
    reason: &str,
) -> Result<(), Failure> {
    sqlx::query(
        "INSERT INTO audit_log (action, details, ip_address) VALUES ('login_failed', $1::jsonb, $2::inet)",
    )
    .bind(json!({ "username": username, "reason": reason }).to_string())
    .bind(ip)
    .execute(db)
    .await?;
    Ok(())
}

/// `PasskeyAuth.verifyAuthentication`: `Ok(false)` for a well-formed
/// assertion that does not verify; every throw is an `Err`.
async fn verify_assertion(
    native: &Native,
    user: &str,
    response: &Value,
    ip: Option<&str>,
) -> Result<bool, Failure> {
    let db = &native.db;
    let challenge = match take_challenge(db, user).await? {
        Some(c) => Some(c),
        None => take_challenge(db, "anonymous").await?,
    }
    .ok_or_else(|| Failure::internal("Challenge expired or not found"))?;
    kv::delete(db, &challenge_key(user)).await?;
    kv::delete(db, &challenge_key("anonymous")).await?;
    let (username, kind, creds) = user_row(db, user)
        .await?
        .ok_or_else(|| Failure::internal("User not found"))?;
    if kind == "remote" {
        login_failed(db, &username, ip, "Remote member").await?;
        return Err(Failure::internal(REMOTE));
    }
    let Some(credential) = creds
        .iter()
        .find(|c| Some(c.id.as_str()) == response["id"].as_str())
    else {
        login_failed(db, &username, ip, "Credential not found").await?;
        return Err(Failure::internal("Credential not found"));
    };
    let rp = rp(native);
    let expected = Expected {
        challenge: &challenge,
        origin: &rp.origin,
        rp_id: &rp.id,
        require_user_verification: true,
    };
    let verification = verify_authentication(response, &expected, credential).map_err(fail)?;
    if !verification.verified {
        login_failed(db, &username, ip, "Verification failed").await?;
        return Err(Failure::internal("Authentication verification failed"));
    }
    let updated: Vec<PasskeyCredential> = creds
        .iter()
        .map(|c| {
            let mut c = c.clone();
            if c.id == credential.id {
                c.counter = u64::from(verification.info.new_counter);
            }
            c
        })
        .collect();
    sqlx::query(
        "UPDATE users SET passkey_credentials = $2::jsonb, updated_at = now() WHERE id::text = $1",
    )
    .bind(user)
    .bind(serde_json::to_string(&updated).map_err(fail)?)
    .execute(db)
    .await?;
    sqlx::query("UPDATE users SET last_login_at = now(), updated_at = now() WHERE id::text = $1")
        .bind(user)
        .execute(db)
        .await?;
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, ip_address) VALUES ($1, 'login', $2::inet)",
    )
    .bind(user)
    .bind(ip)
    .execute(db)
    .await?;
    tracing::info!(user_id = user, "Passkey authentication successful");
    Ok(true)
}

/// `POST /api/auth/passkey/auth/verify` `{ userId, response }`.
pub(crate) async fn auth_verify(
    State(state): State<Arc<AppState>>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let b = body_object(&bytes)?;
    let Some(Value::String(user)) = b.get("userId") else {
        return Err(invalid());
    };
    let response = b.get("response").ok_or_else(invalid)?;
    let native = native(&state)?;
    // `check('passkey:<ip>', 10, 300000)`: Node passes the window in seconds.
    let key = format!("passkey:{}", ip.as_deref().unwrap_or("unknown"));
    if !pipeline::check(&native.db, &key, 10.0, 300_000).await?.0 {
        return Ok(Reply::status(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "Too many authentication attempts. Try again later." }),
        )
        .into_response());
    }
    if !verify_assertion(native, user, response, ip.as_deref()).await? {
        return Ok(Reply::ok(json!({ "error": "Authentication failed" })).into_response());
    }
    let agent = headers
        .get(header::USER_AGENT)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .filter(|s| !s.is_empty());
    let opts = NewSession {
        ip: ip.as_deref(),
        user_agent: agent.as_deref(),
        ..NewSession::default()
    };
    let Some((token, session)) = devices::create(native, user, &opts).await? else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Account is disabled" }),
        )
        .into_response());
    };
    let (username, is_admin): (String, bool) =
        sqlx::query_as("SELECT username, is_admin FROM users WHERE id::text = $1")
            .bind(user)
            .fetch_one(&native.db)
            .await?;
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    let cookie = HeaderValue::from_str(&session_cookie(
        &token,
        request_is_https(proto, false),
        None,
    ))
    .map_err(fail)?;
    let body = json!({
        "user": { "id": user, "username": username, "isAdmin": is_admin },
        "expiresAt": session.get("expiresAt"),
    });
    Ok(([(header::SET_COOKIE, cookie)], Reply::ok(body)).into_response())
}
