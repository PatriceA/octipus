//! The credential-checking half of src/api/routes/auth.ts: password sign-in
//! (`/login`, `/login-mobile`) with the account lockout of
//! src/security/rate-limiter.ts and the TOTP step, self-registration
//! (`/register`, src/security/registration.ts) and TOTP enrolment
//! (`/totp/setup`, `/enable`, `/disable`, src/security/auth/totp.ts).
//!
//! Sessions go through the shared `SessionManager` port
//! ([`devices::create`]); lockout counters live in `kv_store` under Node's
//! keys (`login_attempts:<username>`), so both processes see one count.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use octipus_db::kv;
use octipus_security::password::{hash_password, verify_password};
use octipus_security::tokens::{request_is_https, session_cookie};
use octipus_security::totp::{TotpCheck, TotpRecord, otpauth_url, record_key};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use super::devices::{self, NewSession};
use super::notes::{body_object, utf16_len};
use super::scim::local_username_error;
use super::spaces::{self, Refusal, Sp};
use crate::AppState;
use crate::pipeline::{self, ClientAddr, Failure, Native, Principal, Reply};

/// `RETURN_TO_MAX_LENGTH`.
const RETURN_TO_MAX: usize = 2048;
const INVALID_RETURN_TO: &str = "returnTo must be a same-origin path starting with a single \"/\"";
/// `LOGIN_MAX_ATTEMPTS` and `LOCKOUT_DURATIONS_SECS`.
const LOGIN_MAX_ATTEMPTS: i64 = 5;
const LOCKOUT_SECS: [i64; 3] = [15 * 60, 30 * 60, 60 * 60];
/// `REGISTER_LOCK`.
const REGISTER_LOCK: i64 = 0x6f63_7469;
/// `DAILY_BRIEFING_*` (src/core/briefing.ts).
const BRIEFING_NAME: &str = "Daily Briefing";
const BRIEFING_CRON: &str = "0 8 * * 1-5";

fn error(status: StatusCode, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message }))
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::internal(e.to_string())
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

/// A required `t.String()` member, optionally length-bounded (UTF-16).
fn string<'a>(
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

/// An optional `t.String({ maxLength })` member.
fn opt_string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) if utf16_len(s) <= max => Ok(Some(s)),
        Some(_) => Err(invalid()),
    }
}

/// `isSafeReturnTo`.
fn safe_return_to(v: &str) -> bool {
    let units: Vec<u16> = v.encode_utf16().collect();
    !units.is_empty()
        && units.len() <= RETURN_TO_MAX
        && units[0] == u16::from(b'/')
        && units.get(1) != Some(&u16::from(b'/'))
        && !units.contains(&u16::from(b'\\'))
        && !units
            .iter()
            .any(|&c| c <= 0x20 || (0x7f..=0x9f).contains(&c))
}

fn user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::USER_AGENT)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .filter(|s| !s.is_empty())
}

/// `sessionCookie(token, request)`.
fn cookie(headers: &HeaderMap, token: &str) -> HeaderValue {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok());
    HeaderValue::from_str(&session_cookie(token, request_is_https(proto, false), None))
        .unwrap_or_else(|_| HeaderValue::from_static("session_token="))
}

fn with_cookie(headers: &HeaderMap, token: &str, reply: Reply) -> Response {
    ([(header::SET_COOKIE, cookie(headers, token))], reply).into_response()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ── account lockout (RateLimiter) ────────────────────────────────────────

fn attempts_key(username: &str) -> String {
    format!("login_attempts:{username}")
}

async fn attempts(db: &PgPool, username: &str) -> Result<Option<Map<String, Value>>, Failure> {
    Ok(kv::get(db, &attempts_key(username))
        .await?
        .and_then(|raw| serde_json::from_str(&raw).ok()))
}

/// `checkLoginAttempts`: `Some(retryAfter)` while locked out.
async fn locked_out(db: &PgPool, username: &str) -> Result<Option<i64>, Failure> {
    let Some(mut data) = attempts(db, username).await? else {
        return Ok(None);
    };
    if let Some(until) = data.get("lockedUntil").and_then(Value::as_f64) {
        #[allow(clippy::cast_precision_loss)]
        let now = now_ms() as f64;
        if now < until {
            #[allow(clippy::cast_possible_truncation)]
            return Ok(Some(((until - now) / 1000.0).ceil() as i64));
        }
        data.insert("count".into(), json!(0));
        data.remove("lockedUntil");
        kv::set(
            db,
            &attempts_key(username),
            &Value::Object(data).to_string(),
            3600,
        )
        .await?;
    }
    Ok(None)
}

/// `recordFailedLogin`.
async fn record_failed(db: &PgPool, username: &str) -> Result<(), Failure> {
    let mut data = attempts(db, username).await?.unwrap_or_else(|| {
        json!({ "count": 0, "lockoutLevel": 0 })
            .as_object()
            .cloned()
            .unwrap_or_default()
    });
    let count = data.get("count").and_then(Value::as_i64).unwrap_or(0) + 1;
    data.insert("count".into(), json!(count));
    let ttl = if count >= LOGIN_MAX_ATTEMPTS {
        let level = data
            .get("lockoutLevel")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let idx = usize::try_from(level.clamp(0, 2)).unwrap_or(0);
        let secs = LOCKOUT_SECS[idx];
        data.insert("lockedUntil".into(), json!(now_ms() + secs * 1000));
        data.insert("lockoutLevel".into(), json!((level + 1).min(3)));
        tracing::warn!(
            username,
            lockout_secs = secs,
            "Account locked due to too many failed login attempts"
        );
        secs + 3600
    } else {
        3600
    };
    kv::set(
        db,
        &attempts_key(username),
        &Value::Object(data).to_string(),
        ttl,
    )
    .await?;
    Ok(())
}

// ── TOTP (TOTPAuth) ──────────────────────────────────────────────────────

fn totp_key(native: &Native) -> octipus_security::crypto::Key {
    let master = native
        .settings()
        .env()
        .get("MASTER_KEY")
        .cloned()
        .unwrap_or_default();
    record_key(master.as_bytes())
}

fn unix_now() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

/// `TOTPAuth.verify`: Node throws (500) when TOTP is not enabled.
async fn totp_verify(native: &Native, user: &str, code: &str) -> Result<bool, Failure> {
    let row: Option<(Option<String>, bool)> =
        sqlx::query_as("SELECT totp_secret, totp_enabled FROM users WHERE id = $1::uuid")
            .bind(user)
            .fetch_optional(&native.db)
            .await?;
    let Some((Some(column), true)) = row else {
        return Err(Failure::internal("TOTP not enabled"));
    };
    let key = totp_key(native);
    let mut record = TotpRecord::decrypt(&column, &key).map_err(internal)?;
    match record.verify(code, unix_now()) {
        TotpCheck::Code => Ok(true),
        TotpCheck::BackupCode => {
            let stored = record.encrypt(&key).map_err(internal)?;
            sqlx::query(
                "UPDATE users SET totp_secret = $2, updated_at = now() WHERE id = $1::uuid",
            )
            .bind(user)
            .bind(stored)
            .execute(&native.db)
            .await?;
            tracing::info!(user_id = user, "TOTP backup code used");
            Ok(true)
        }
        TotpCheck::Invalid => {
            tracing::warn!(user_id = user, "Invalid TOTP code");
            Ok(false)
        }
    }
}

// ── sign-in ──────────────────────────────────────────────────────────────

/// `auditSignIn`.
#[allow(clippy::too_many_arguments)]
async fn audit_sign_in(
    db: &PgPool,
    outcome: &str,
    user: Option<&str>,
    username: &str,
    channel: &str,
    ip: Option<&str>,
    agent: Option<&str>,
    reason: Option<&str>,
) -> Result<(), Failure> {
    let mut details = json!({ "username": username });
    if let Some(r) = reason {
        details["reason"] = json!(r);
    }
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, ip_address, user_agent, channel_type, details)
         VALUES ($1, $2::audit_action, 'user', $1, $3::inet, $4, $5, $6::jsonb)",
    )
    .bind(user)
    .bind(outcome)
    .bind(ip)
    .bind(agent)
    .bind(channel)
    .bind(details.to_string())
    .execute(db)
    .await?;
    Ok(())
}

struct Credentials<'a> {
    username: &'a str,
    password: &'a str,
    totp: Option<&'a str>,
    return_to: Option<&'a str>,
}

fn credentials(b: &Map<String, Value>) -> Result<Credentials<'_>, Failure> {
    Ok(Credentials {
        username: string(b, "username", 0, usize::MAX)?,
        password: string(b, "password", 0, usize::MAX)?,
        totp: opt_string(b, "totpCode", usize::MAX)?,
        return_to: opt_string(b, "returnTo", RETURN_TO_MAX)?,
    })
}

/// The signed-in account, or the refusal to answer.
struct Account {
    id: String,
    username: String,
    is_admin: bool,
}

/// The shared checks of `/login` and `/login-mobile`, up to and including
/// clearing the failed attempts.
async fn check_credentials(
    native: &Native,
    c: &Credentials<'_>,
    channel: &str,
    ip: Option<&str>,
    agent: Option<&str>,
) -> Result<Result<Account, Reply>, Failure> {
    let db = &native.db;
    let audit = |outcome: &'static str, user: Option<String>, reason: Option<&'static str>| async move {
        audit_sign_in(
            db,
            outcome,
            user.as_deref(),
            c.username,
            channel,
            ip,
            agent,
            reason,
        )
        .await
    };
    if let Some(retry) = locked_out(db, c.username).await? {
        tracing::warn!(
            username = c.username,
            channel,
            "Login blocked — account locked out"
        );
        audit("login_failed", None, Some("locked_out")).await?;
        return Ok(Err(Reply::status(
            StatusCode::LOCKED,
            json!({
                "error": "Account temporarily locked due to too many failed login attempts.",
                "retryAfter": retry,
            }),
        )));
    }
    let row: Option<(String, String, bool, bool, Option<String>, bool)> = sqlx::query_as(
        "SELECT id::text, username, is_admin, is_active, password_hash, totp_enabled
         FROM users WHERE username = $1 LIMIT 1",
    )
    .bind(c.username)
    .fetch_optional(db)
    .await?;
    let Some((id, username, is_admin, is_active, Some(hash), totp_enabled)) = row else {
        // Counted for unknown users too: no enumeration by timing.
        record_failed(db, c.username).await?;
        tracing::warn!(
            username = c.username,
            channel,
            reason = "unknown_user",
            "Login failed"
        );
        audit("login_failed", None, Some("unknown_user")).await?;
        return Ok(Err(error(StatusCode::UNAUTHORIZED, "Invalid credentials")));
    };
    if !is_active {
        tracing::warn!(
            user_id = id,
            channel,
            reason = "account_disabled",
            "Login failed"
        );
        audit("login_failed", Some(id), Some("account_disabled")).await?;
        return Ok(Err(error(StatusCode::UNAUTHORIZED, "Account is disabled")));
    }
    let password = c.password.to_owned();
    let valid = tokio::task::spawn_blocking(move || verify_password(&password, &hash))
        .await
        .map_err(internal)?;
    if !valid {
        record_failed(db, c.username).await?;
        tracing::warn!(
            user_id = id,
            channel,
            reason = "bad_password",
            "Login failed"
        );
        audit("login_failed", Some(id), Some("bad_password")).await?;
        return Ok(Err(error(StatusCode::UNAUTHORIZED, "Invalid credentials")));
    }
    if totp_enabled {
        let Some(code) = c.totp.filter(|t| !t.is_empty()) else {
            return Ok(Err(Reply::status(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "TOTP code required", "requiresTOTP": true }),
            )));
        };
        if !totp_verify(native, &id, code).await? {
            record_failed(db, c.username).await?;
            tracing::warn!(user_id = id, channel, reason = "bad_totp", "Login failed");
            audit("login_failed", Some(id), Some("bad_totp")).await?;
            return Ok(Err(error(StatusCode::UNAUTHORIZED, "Invalid TOTP code")));
        }
    }
    kv::delete(db, &attempts_key(c.username)).await?;
    Ok(Ok(Account {
        id,
        username,
        is_admin,
    }))
}

fn user_json(a: &Account) -> Value {
    json!({ "id": a.id, "username": a.username, "isAdmin": a.is_admin })
}

/// `POST /api/auth/login`: the token in the `HttpOnly` cookie only.
pub(crate) async fn login(
    State(state): State<Arc<AppState>>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let b = body_object(&bytes)?;
    let c = credentials(&b)?;
    if c.return_to.is_some_and(|r| !safe_return_to(r)) {
        return Ok(error(StatusCode::BAD_REQUEST, INVALID_RETURN_TO).into_response());
    }
    let native = native(&state)?;
    let agent = user_agent(&headers);
    let account =
        match check_credentials(native, &c, "web", ip.as_deref(), agent.as_deref()).await? {
            Ok(a) => a,
            Err(reply) => return Ok(reply.into_response()),
        };
    let opts = NewSession {
        ip: ip.as_deref(),
        user_agent: agent.as_deref(),
        ..NewSession::default()
    };
    let (token, session) = devices::create(native, &account.id, &opts)
        .await?
        .ok_or_else(|| Failure::internal("Account is disabled"))?;
    tracing::info!(user_id = account.id, channel = "web", "Login successful");
    audit_sign_in(
        &native.db,
        "login",
        Some(&account.id),
        c.username,
        "web",
        ip.as_deref(),
        agent.as_deref(),
        None,
    )
    .await?;
    let body = json!({
        "user": user_json(&account),
        "expiresAt": session.get("expiresAt"),
        "returnTo": c.return_to.unwrap_or("/"),
    });
    Ok(with_cookie(&headers, &token, Reply::ok(body)))
}

/// `POST /api/auth/login-mobile`: the bearer token in the body.
pub(crate) async fn login_mobile(
    State(state): State<Arc<AppState>>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let c = credentials(&b)?;
    let device = opt_string(&b, "deviceName", usize::MAX)?;
    if c.return_to.is_some_and(|r| !safe_return_to(r)) {
        return Ok(error(StatusCode::BAD_REQUEST, INVALID_RETURN_TO));
    }
    let native = native(&state)?;
    let agent = user_agent(&headers);
    let account =
        match check_credentials(native, &c, "mobile", ip.as_deref(), agent.as_deref()).await? {
            Ok(a) => a,
            Err(reply) => return Ok(reply),
        };
    // `deviceName || user-agent || 'Mobile App'`.
    let ua = device
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .or_else(|| agent.clone())
        .unwrap_or_else(|| "Mobile App".to_owned());
    let label = format!("Mobile: {ua}");
    let ttl = native
        .settings()
        .current()
        .await
        .map(|s| s.mobile_session_max_age_ms)
        .ok_or_else(|| Failure::internal("no settings snapshot"))?;
    let opts = NewSession {
        ip: ip.as_deref(),
        user_agent: Some(&label),
        ttl_ms: Some(ttl),
        channel: None,
    };
    let (token, session) = devices::create(native, &account.id, &opts)
        .await?
        .ok_or_else(|| Failure::internal("Account is disabled"))?;
    tracing::info!(user_id = account.id, channel = "mobile", "Login successful");
    audit_sign_in(
        &native.db,
        "login",
        Some(&account.id),
        c.username,
        "mobile",
        ip.as_deref(),
        agent.as_deref(),
        None,
    )
    .await?;
    Ok(Reply::ok(json!({
        "token": token,
        "user": user_json(&account),
        "expiresAt": session.get("expiresAt"),
        "returnTo": c.return_to.unwrap_or("/"),
    })))
}

// ── registration ─────────────────────────────────────────────────────────

/// `/^(?=.*[a-z])(?=.*[A-Z])(?=.*\d).{8,}$/`: `.` stops at a JS line
/// terminator, so none may appear.
fn strong_password(p: &str) -> bool {
    utf16_len(p) >= 8
        && !p
            .chars()
            .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
        && p.bytes().any(|b| b.is_ascii_lowercase())
        && p.bytes().any(|b| b.is_ascii_uppercase())
        && p.bytes().any(|b| b.is_ascii_digit())
}

/// `^[^@\s]+@[^@\s]+\.[^@\s]+$` (the body schema's email pattern).
fn email_ok(e: &str) -> bool {
    regex::Regex::new(r"^[^@\s]+@[^@\s]+\.[^@\s]+$").is_ok_and(|r| r.is_match(e))
}

/// A `RegistrationError`: its status and `{ error, code }`.
fn refused(status: StatusCode, code: &str, message: &str) -> Reply {
    Reply::status(status, json!({ "error": message, "code": code }))
}

/// The first account, created from another machine without the setup code.
fn setup_code_required() -> Reply {
    refused(
        StatusCode::FORBIDDEN,
        "setup_code_required",
        "The first account of this install needs the setup code from the server's log when it is created from another machine",
    )
}

const INVITE_INVALID: &str = "This invite link is not valid any more (expired, used up or revoked); register without it, or ask for a new link";

struct Registered {
    id: String,
    username: String,
    email: Option<String>,
    is_admin: bool,
    joined: Option<spaces::Accepted>,
}

/// `registerUser`'s checks before the insert: the invite (whatever the
/// mode), then the uniqueness of the username and email.
async fn pre_checks(
    tx: &mut sqlx::PgConnection,
    username: &str,
    email: Option<&str>,
    invite: Option<&str>,
) -> Result<Option<Reply>, Failure> {
    if let Some(token) = invite {
        let ok = spaces::token_ok(token)
            && sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(format!(
                "SELECT EXISTS (SELECT 1 FROM workspace_invites i JOIN workspaces w ON w.id = i.workspace_id
                 WHERE i.token_hash = $1 AND i.revoked_at IS NULL AND i.expires_at > now() AND i.use_count < i.max_uses
                   AND w.kind = 'shared' AND w.archived_at IS NULL AND {})",
                spaces::CREATOR_MAY_INVITE
            )))
            .bind(octipus_security::crypto::sha256_hex(token.as_bytes()))
            .fetch_one(&mut *tx)
            .await?;
        if !ok {
            return Ok(Some(refused(
                StatusCode::BAD_REQUEST,
                "invite_invalid",
                INVITE_INVALID,
            )));
        }
    }
    let name_taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE username = $1)")
            .bind(username)
            .fetch_one(&mut *tx)
            .await?;
    if name_taken {
        return Ok(Some(refused(
            StatusCode::CONFLICT,
            "username_taken",
            "Username already exists",
        )));
    }
    if let Some(email) = email {
        let taken: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE email = $1)")
                .bind(email)
                .fetch_one(&mut *tx)
                .await?;
        if taken {
            return Ok(Some(refused(
                StatusCode::CONFLICT,
                "email_taken",
                "Email already exists",
            )));
        }
    }
    Ok(None)
}

/// `acceptInviteInTx` for the new account: a refused invite rolls the
/// account back, answered as `invite_invalid`.
async fn redeem(
    tx: &mut sqlx::PgConnection,
    sp: &Sp<'_>,
    user: &str,
    token: &str,
) -> Result<Result<spaces::Accepted, Reply>, Failure> {
    match spaces::accept_in_tx(tx, sp, user, token).await {
        Ok(a) => Ok(Ok(a)),
        Err(Refusal::Space("not_found", _)) => Ok(Err(refused(
            StatusCode::BAD_REQUEST,
            "invite_invalid",
            INVITE_INVALID,
        ))),
        Err(Refusal::Space(code, message)) => Ok(Err(refused(
            spaces::status_of(code),
            "invite_invalid",
            &message,
        ))),
        Err(Refusal::Reply(r)) => Ok(Err(r)),
        Err(Refusal::Fail(f)) => Err(f),
    }
}

/// `registerUser`, in one transaction under the registration lock.
/// `may_be_first`: the caller may create the first account (it is on this
/// machine or gave the setup code, [`crate::first_account`]).
async fn register_user(
    sp: &Sp<'_>,
    username: &str,
    email: Option<&str>,
    password: &str,
    invite: Option<&str>,
    may_be_first: bool,
) -> Result<Result<Registered, Reply>, Failure> {
    if let Some(message) = local_username_error(username) {
        return Ok(Err(refused(
            StatusCode::BAD_REQUEST,
            "invalid_username",
            message,
        )));
    }
    let mode = sp
        .setting("security.registration")
        .and_then(Value::as_str)
        .unwrap_or("open")
        .to_owned();
    let install_models = sp
        .setting("security.selfRegisteredInstallModels")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let password = password.to_owned();
    let hash = tokio::task::spawn_blocking(move || hash_password(&password))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    let mut tx = sp.db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(REGISTER_LOCK)
        .execute(&mut *tx)
        .await?;
    let locals: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE kind = 'local'")
        .fetch_one(&mut *tx)
        .await?;
    let first = locals == 0;
    if first && !may_be_first {
        return Ok(Err(setup_code_required()));
    }
    if !first && mode == "closed" {
        return Ok(Err(refused(
            StatusCode::FORBIDDEN,
            "registration_closed",
            "Registration is closed on this install; ask an administrator for an account",
        )));
    }
    if !first && mode == "invite_only" && invite.is_none_or(str::is_empty) {
        return Ok(Err(refused(
            StatusCode::FORBIDDEN,
            "invite_required",
            "Registration needs an invite link on this install",
        )));
    }
    let invite = invite.filter(|t| !t.is_empty());
    if let Some(reply) = pre_checks(&mut tx, username, email, invite).await? {
        return Ok(Err(reply));
    }
    let inserted = sqlx::query_as::<_, (String,)>(
        "INSERT INTO users (username, email, password_hash, is_admin, install_models)
         VALUES ($1, $2, $3, $4, $5) RETURNING id::text",
    )
    .bind(username)
    .bind(email)
    .bind(&hash)
    .bind(first)
    .bind(first || install_models)
    .fetch_one(&mut *tx)
    .await;
    let id = match inserted {
        Ok((id,)) => id,
        // SAML JIT, SCIM and admins create accounts without the lock.
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Ok(Err(
                if e.constraint().is_some_and(|c| c.contains("email")) {
                    refused(StatusCode::CONFLICT, "email_taken", "Email already exists")
                } else {
                    refused(
                        StatusCode::CONFLICT,
                        "username_taken",
                        "Username already exists",
                    )
                },
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let joined = match invite {
        None => None,
        Some(token) => match redeem(&mut tx, sp, &id, token).await? {
            Ok(a) => Some(a),
            Err(reply) => return Ok(Err(reply)),
        },
    };
    tx.commit().await?;
    tracing::info!(user_id = id, first_user = first, "User registered");
    Ok(Ok(Registered {
        id,
        username: username.to_owned(),
        email: email.map(str::to_owned),
        is_admin: first,
        joined,
    }))
}

/// `ensureDailyBriefingHook` for a new account: no row of that name exists
/// yet, so only the insert branch runs.
async fn seed_daily_briefing(db: &PgPool, user: &str) -> Result<(), Failure> {
    let next = super::recurring_tasks::next_cron(BRIEFING_CRON);
    sqlx::query(
        "INSERT INTO hooks (user_id, name, description, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         SELECT $1::uuid, $2, $3, 'schedule'::trigger_type, $4::jsonb, 'spawn_agent'::action_type, $5::jsonb, true, $6::timestamptz
         WHERE NOT EXISTS (SELECT 1 FROM hooks WHERE user_id = $1::uuid AND trigger = 'schedule' AND name = $2)",
    )
    .bind(user)
    .bind(BRIEFING_NAME)
    .bind("Weekday-morning digest: to-dos, calendar, inbox, code, notifications — and the three things to do first.")
    .bind(json!({ "cronExpression": BRIEFING_CRON, "timezone": "UTC" }).to_string())
    .bind(
        json!({ "agentPrompt": daily_briefing_prompt(), "orchestrated": true, "notifyRoot": true, "awayDigestHours": 24 })
            .to_string(),
    )
    .bind(next)
    .execute(db)
    .await?;
    Ok(())
}

/// `dailyBriefingPrompt()`.
pub(crate) fn daily_briefing_prompt() -> String {
    [
        "Prepare my daily briefing for today. Use only what tools actually return; skip any section whose integration is not connected, and say so in one line instead of inventing content.",
        "",
        "0. While I was away: a \"While you were away\" block precedes this message with what finished, failed or is waiting on me since yesterday. Lead with it — approvals and failures first — and do not re-query what it already lists.",
        "1. To-dos: list_tasks with view \"next\" — it returns active tasks already ranked (in progress, overdue, due today, high priority, new from email/research, due this week, backlog, then waiting on other tasks) with a reason each. Show the top items in that order with their reasons; do not re-sort them, and leave the waiting ones out unless nothing else is left.",
        "2. Calendar: if a calendar tool is available, today's events with times; flag conflicts and anything without an agenda.",
        "3. Inbox: if a mail tool is available, unread mail since yesterday — the ones that need a reply or a decision, grouped by sender. Do not summarize newsletters.",
        "4. Code: if GitHub is available, my open pull requests (review state, failing checks) and issues assigned to me.",
        "5. Notifications: anything unread that needs me.",
        "",
        "Finish with \"Next three\": the three actions I should take first today, one line each, with the reason. Keep the whole briefing scannable — bullets, not paragraphs.",
    ]
    .join("\n")
}

/// `POST /api/auth/register`.
pub(crate) async fn register(
    State(state): State<Arc<AppState>>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, Failure> {
    let b = body_object(&bytes)?;
    let username = string(&b, "username", 3, 50)?;
    let email = opt_string(&b, "email", usize::MAX)?;
    if email.is_some_and(|e| !email_ok(e)) {
        return Err(invalid());
    }
    let password = string(&b, "password", 8, usize::MAX)?;
    let return_to = opt_string(&b, "returnTo", RETURN_TO_MAX)?;
    let invite = opt_string(&b, "inviteToken", 128)?;
    let setup_code = opt_string(&b, "setupCode", 64)?;
    let may_be_first = crate::first_account::local_request(peer.as_deref(), &headers)
        || crate::first_account::matches(setup_code);
    if return_to.is_some_and(|r| !safe_return_to(r)) {
        return Ok(error(StatusCode::BAD_REQUEST, INVALID_RETURN_TO).into_response());
    }
    let native = native(&state)?;
    // `check('register:<ip>', 5, 300000)`: Node passes the window in seconds.
    let key = format!("register:{}", ip.as_deref().unwrap_or("unknown"));
    if !pipeline::check(&native.db, &key, 5.0, 300_000).await?.0 {
        return Ok(error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many registration attempts. Try again later.",
        )
        .into_response());
    }
    if !strong_password(password) {
        return Ok(error(
            StatusCode::BAD_REQUEST,
            "Password must contain at least one uppercase letter, one lowercase letter, and one digit",
        )
        .into_response());
    }
    let sp = match Sp::new(&state).await {
        Ok(sp) => sp,
        Err(Refusal::Fail(f)) => return Err(f),
        Err(_) => return Err(Failure::internal("no settings snapshot")),
    };
    let user = match register_user(&sp, username, email, password, invite, may_be_first).await? {
        Ok(u) => u,
        Err(reply) => return Ok(reply.into_response()),
    };
    if user.is_admin {
        tracing::info!(username, "First user registered — granted admin privileges");
    }
    let agent = user_agent(&headers);
    let mut details =
        json!({ "username": user.username, "isAdmin": user.is_admin, "selfRegistered": true });
    if let Some(j) = &user.joined {
        details["joinedSpace"] = json!(j.workspace_id);
    }
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, ip_address, user_agent, channel_type, details)
         VALUES ($1, 'user_created', 'user', $1, $2::inet, $3, 'web', $4::jsonb)",
    )
    .bind(&user.id)
    .bind(ip.as_deref())
    .bind(agent.as_deref())
    .bind(details.to_string())
    .execute(&native.db)
    .await?;
    if let Some(j) = &user.joined {
        spaces::after_accepted(&sp, &user.id, j).await;
    }
    // Fail-soft: a missing hook never fails a registration.
    if let Err(e) = seed_daily_briefing(&native.db, &user.id).await {
        tracing::warn!(err = %e, user_id = user.id, "daily briefing hook not seeded at registration");
    }
    let opts = NewSession {
        ip: ip.as_deref(),
        user_agent: agent.as_deref(),
        ..NewSession::default()
    };
    let (token, session) = devices::create(native, &user.id, &opts)
        .await?
        .ok_or_else(|| Failure::internal("Account is disabled"))?;
    let mut body = json!({
        "id": user.id,
        "username": user.username,
        "email": user.email,
        "isAdmin": user.is_admin,
        "user": { "id": user.id, "username": user.username, "isAdmin": user.is_admin },
        "expiresAt": session.get("expiresAt"),
        "returnTo": return_to.unwrap_or("/"),
    });
    if let Some(j) = &user.joined {
        body["joinedSpaceId"] = json!(j.workspace_id);
    }
    Ok(with_cookie(&headers, &token, Reply::ok(body)))
}

// ── TOTP enrolment ───────────────────────────────────────────────────────

fn signed_in(p: &Principal) -> Option<&str> {
    p.user.as_ref().map(|u| u.id.as_str())
}

/// Node answers a signed-out caller 200 `{ error }` here.
fn not_authenticated() -> Reply {
    Reply::ok(json!({ "error": "Not authenticated" }))
}

/// `POST /api/auth/totp/setup`: `generateSecret`, TOTP left disabled.
pub(crate) async fn totp_setup(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = signed_in(&principal) else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    let username: Option<String> =
        sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid")
            .bind(user)
            .fetch_optional(&native.db)
            .await?;
    let username = username.ok_or_else(|| Failure::internal("User not found"))?;
    let issuer = native
        .settings()
        .current()
        .await
        .and_then(|s| {
            s.service
                .get("security.totpIssuer")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "Octipus".to_owned());
    let record = TotpRecord::generate().map_err(internal)?;
    let stored = record.encrypt(&totp_key(native)).map_err(internal)?;
    sqlx::query("UPDATE users SET totp_secret = $2, totp_enabled = false, updated_at = now() WHERE id = $1::uuid")
        .bind(user)
        .bind(stored)
        .execute(&native.db)
        .await?;
    tracing::info!(user_id = user, "TOTP secret generated");
    Ok(Reply::ok(json!({
        "qrCodeUrl": otpauth_url(&issuer, &username, &record.secret),
        "backupCodes": record.backup_codes,
    })))
}

fn code(b: &Map<String, Value>) -> Result<&str, Failure> {
    string(b, "code", 0, usize::MAX)
}

/// `POST /api/auth/totp/enable`.
pub(crate) async fn totp_enable(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let code = code(&b)?;
    let Some(user) = signed_in(&principal) else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    let column: Option<Option<String>> =
        sqlx::query_scalar("SELECT totp_secret FROM users WHERE id = $1::uuid")
            .bind(user)
            .fetch_optional(&native.db)
            .await?;
    let Some(Some(column)) = column else {
        return Err(Failure::internal("TOTP not configured"));
    };
    let record = TotpRecord::decrypt(&column, &totp_key(native)).map_err(internal)?;
    if !octipus_security::totp::verify_code(&record.secret, code, unix_now()) {
        tracing::warn!(user_id = user, "Invalid TOTP code during enable");
        return Ok(Reply::ok(json!({ "success": false })));
    }
    sqlx::query("UPDATE users SET totp_enabled = true, updated_at = now() WHERE id = $1::uuid")
        .bind(user)
        .execute(&native.db)
        .await?;
    tracing::info!(user_id = user, "TOTP enabled");
    Ok(Reply::ok(json!({ "success": true })))
}

/// `POST /api/auth/totp/disable`: `verify` (Node's 500 when not enabled),
/// then both columns cleared.
pub(crate) async fn totp_disable(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = body_object(&bytes)?;
    let code = code(&b)?;
    let Some(user) = signed_in(&principal) else {
        return Ok(not_authenticated());
    };
    let native = native(&state)?;
    if !totp_verify(native, user, code).await? {
        return Ok(Reply::ok(json!({ "success": false })));
    }
    sqlx::query("UPDATE users SET totp_secret = NULL, totp_enabled = false, updated_at = now() WHERE id = $1::uuid")
        .bind(user)
        .execute(&native.db)
        .await?;
    tracing::info!(user_id = user, "TOTP disabled");
    Ok(Reply::ok(json!({ "success": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn return_to_and_password_rules_match_node() {
        assert!(safe_return_to("/settings"));
        for bad in ["", "//evil.example", "/a\\b", "/a b", "x", "/\u{85}"] {
            assert!(!safe_return_to(bad), "{bad:?}");
        }
        assert!(strong_password("Dave-Passw0rd1"));
        for weak in [
            "alllowercase1",
            "NOLOWER1",
            "NoDigits",
            "Sh0rt",
            "Line\nBreak1",
        ] {
            assert!(!strong_password(weak), "{weak:?}");
        }
        assert!(email_ok("a@b.co"));
        assert!(!email_ok("a@b") && !email_ok("a b@c.de"));
    }
}
