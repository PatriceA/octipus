//! `/api/devices` (src/api/routes/devices.ts): mobile pairing, the caller's
//! mobile sessions and push tokens.
//!
//! Sessions live in `kv_store` with Node's keys and JSON (`session:<sha256>`,
//! `user-sessions:<userId>`), so a session made here signs in on Node and the
//! other way round; this module ports the `SessionManager` operations the
//! routes use (`create` with its cap, `listForUserWithHashes`,
//! `revokeByHash`). Push tokens are `push_tokens` rows; Appwrite targets are
//! created and removed here when `appwrite_push` is configured, as
//! `FcmPushService` does. Consistency audit: NATIVE-SAFE (no Node process
//! state besides the push config cache, which each process keeps for
//! itself). Native here also resolves the pairing-URL deviation of the
//! proxy: the LAN URL is the front's own address.
//!
//! Bodies arrive as the JSON of Node's `parseBody` value (`node_body`), so a
//! body that is not an object is the schema's 422 here as in Node.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use octipus_core::config::Config;
use octipus_db::kv;
use octipus_models::js;
use octipus_security::crypto::{generate_token, sha256_hex};
use octipus_security::tokens::{generate_session_token, session_cache_key, user_sessions_key};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;

use crate::AppState;
use crate::pipeline::{ClientAddr, Failure, Native, Principal, Reply};

const PAIRING_CODE_PREFIX: &str = "device:pair:";
const PAIRING_CODE_TTL: i64 = 300;
/// A session of at most this long is ephemeral (its own, larger cap).
const EPHEMERAL_TTL_MAX_MS: f64 = 300_000.0;
const MAX_SESSIONS: usize = 20;
const MAX_EPHEMERAL_SESSIONS: usize = 50;
const APPWRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Web Push subscriptions kept per user; older ones are dropped at register.
const MAX_WEB_SUBSCRIPTIONS: i64 = 10;

/// Requests whose body the hand-over reads.
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    (*method == Method::POST && rest == "/pair/redeem")
        || (*method == Method::PUT && rest == "/push-token")
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))
}

fn unauthenticated() -> Reply {
    Reply::status(
        StatusCode::UNAUTHORIZED,
        json!({ "error": "Authentication required" }),
    )
}

fn invalid() -> Failure {
    Failure::Validation("body".into())
}

fn object(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(invalid()),
    }
}

/// A `t.String({ minLength, maxLength })` member (UTF-16 lengths); `None`
/// when absent and optional.
fn string<'a>(
    b: &'a Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    required: bool,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None if !required => Ok(None),
        Some(Value::String(s)) if (min..=max).contains(&s.encode_utf16().count()) => Ok(Some(s)),
        _ => Err(invalid()),
    }
}

fn now_ms() -> f64 {
    #[allow(clippy::cast_precision_loss)] // epoch ms fit a JS number exactly
    let ms = chrono::Utc::now().timestamp_millis() as f64;
    ms
}

/// `Date.toISOString()` of epoch milliseconds.
fn iso(ms: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// `new Date(value).getTime()`, `NaN` for anything unparsable.
fn ms_of(v: Option<&Value>) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    v.and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map_or(f64::NAN, |d| d.timestamp_millis() as f64)
}

fn live(session: &Map<String, Value>, now: f64) -> bool {
    ms_of(session.get("expiresAt")) > now
}

// ── SessionManager over kv_store ───────────────────────────────────────────

/// The session lifetimes of `security.*SessionMaxAge` (ms), fixed at boot.
struct Lifetimes {
    max_age_ms: f64,
    mobile_ms: f64,
}

impl Lifetimes {
    async fn of(native: &Native) -> Result<Self, Failure> {
        let snap = native
            .settings()
            .current()
            .await
            .ok_or_else(|| Failure::internal("settings unavailable"))?;
        Ok(Self {
            max_age_ms: snap.session_max_age_ms,
            mobile_ms: snap.mobile_session_max_age_ms,
        })
    }

    /// `indexTtlSec`.
    fn index_ttl(&self) -> i64 {
        #[allow(clippy::cast_possible_truncation)]
        let secs = (self.max_age_ms.max(self.mobile_ms) / 1000.0) as i64;
        secs
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(
    db: &PgPool,
    key: &str,
) -> Result<Option<T>, Failure> {
    Ok(kv::get(db, key)
        .await?
        .and_then(|raw| serde_json::from_str(&raw).ok()))
}

async fn index(db: &PgPool, user_id: &str) -> Result<Vec<String>, Failure> {
    Ok(read_json(db, &user_sessions_key(user_id))
        .await?
        .unwrap_or_default())
}

async fn session(db: &PgPool, hash: &str) -> Result<Option<Map<String, Value>>, Failure> {
    read_json(db, &format!("session:{hash}")).await
}

/// `listForUserWithHashes`: the live sessions in index order, with their hash.
async fn list_with_hashes(
    db: &PgPool,
    user_id: &str,
) -> Result<Vec<(String, Map<String, Value>)>, Failure> {
    let now = now_ms();
    let mut out = Vec::new();
    for hash in index(db, user_id).await? {
        if let Some(s) = session(db, &hash).await?.filter(|s| live(s, now)) {
            out.push((hash, s));
        }
    }
    Ok(out)
}

/// `cleanup`: drop dead sessions and rewrite the index when it shrank.
async fn cleanup(db: &PgPool, user_id: &str, life: &Lifetimes) -> Result<(), Failure> {
    let hashes = index(db, user_id).await?;
    let now = now_ms();
    let mut active = Vec::with_capacity(hashes.len());
    for hash in &hashes {
        if session(db, hash).await?.is_some_and(|s| live(&s, now)) {
            active.push(hash.clone());
        } else {
            kv::delete(db, &format!("session:{hash}")).await?;
        }
    }
    if active.len() != hashes.len() {
        write_index(db, user_id, &active, life).await?;
    }
    Ok(())
}

async fn write_index(
    db: &PgPool,
    user_id: &str,
    hashes: &[String],
    life: &Lifetimes,
) -> Result<(), Failure> {
    let raw = serde_json::to_string(hashes).map_err(|e| Failure::internal(e.to_string()))?;
    kv::set(db, &user_sessions_key(user_id), &raw, life.index_ttl()).await?;
    Ok(())
}

/// `revokeByHash`: only the owner's session; audited as a logout.
async fn revoke_by_hash(
    db: &PgPool,
    user_id: &str,
    hash: &str,
    life: &Lifetimes,
) -> Result<bool, Failure> {
    let owned = session(db, hash)
        .await?
        .is_some_and(|s| s.get("userId").and_then(Value::as_str) == Some(user_id));
    if !owned {
        return Ok(false);
    }
    kv::delete(db, &format!("session:{hash}")).await?;
    let rest: Vec<String> = index(db, user_id)
        .await?
        .into_iter()
        .filter(|h| h != hash)
        .collect();
    write_index(db, user_id, &rest, life).await?;
    sqlx::query("INSERT INTO audit_log (user_id, action) VALUES ($1::uuid, 'logout')")
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(true)
}

/// `enforceCap`: evict the oldest sessions of the new one's kind (ephemeral
/// or not) so it fits under the cap.
async fn enforce_cap(
    db: &PgPool,
    user_id: &str,
    ephemeral: bool,
    life: &Lifetimes,
) -> Result<(), Failure> {
    let cap = if ephemeral {
        MAX_EPHEMERAL_SESSIONS
    } else {
        MAX_SESSIONS
    };
    cleanup(db, user_id, life).await?;
    let mut same: Vec<(String, f64)> = list_with_hashes(db, user_id)
        .await?
        .into_iter()
        .filter_map(|(hash, s)| {
            let created = ms_of(s.get("createdAt"));
            let kind = ms_of(s.get("expiresAt")) - created <= EPHEMERAL_TTL_MAX_MS;
            (kind == ephemeral).then_some((hash, created))
        })
        .collect();
    if same.len() < cap {
        return Ok(());
    }
    // A stable sort, as `Array.prototype.sort`.
    same.sort_by(|a, b| a.1.total_cmp(&b.1));
    let evict = same.len() - cap + 1;
    for (hash, _) in same.iter().take(evict) {
        revoke_by_hash(db, user_id, hash, life).await?;
    }
    tracing::warn!(
        user_id,
        evicted = evict,
        cap,
        ephemeral,
        "Session cap reached — evicted the oldest sessions"
    );
    Ok(())
}

/// The session a refused `create` would not make.
enum Refused {
    /// `InactiveUserError` (also `RemoteUserError`): 401 `Account is disabled`.
    Inactive,
}

/// `SessionManager.create` without a channel: the token and the stored session.
async fn create_session(
    db: &PgPool,
    user_id: &str,
    ip: Option<&str>,
    user_agent: &str,
    ttl_ms: f64,
    life: &Lifetimes,
) -> Result<Result<(String, Map<String, Value>), Refused>, Failure> {
    let opts = NewSession {
        ip,
        user_agent: Some(user_agent),
        ttl_ms: Some(ttl_ms),
        channel: None,
    };
    create_with(db, user_id, &opts, life).await
}

/// `SessionManager.create`'s options.
#[derive(Default)]
pub(crate) struct NewSession<'a> {
    pub(crate) ip: Option<&'a str>,
    /// Omitted from the stored session when `None` (`undefined`).
    pub(crate) user_agent: Option<&'a str>,
    /// `None`: `security.sessionMaxAge`.
    pub(crate) ttl_ms: Option<f64>,
    /// `(channelType, channelId)`.
    pub(crate) channel: Option<(&'a str, &'a str)>,
}

/// `SessionManager.create` for the other auth routes: `Ok(None)` when the
/// account is disabled or remote (`InactiveUserError`).
pub(crate) async fn create(
    native: &Native,
    user_id: &str,
    opts: &NewSession<'_>,
) -> Result<Option<(String, Map<String, Value>)>, Failure> {
    let life = Lifetimes::of(native).await?;
    Ok(create_with(&native.db, user_id, opts, &life).await?.ok())
}

/// `SessionManager.revoke(token)`: the session gone, its index entry
/// dropped and a `logout` audit row; `false` when there was none.
pub(crate) async fn revoke_token(native: &Native, token: &str) -> Result<bool, Failure> {
    let hash = sha256_hex(token.as_bytes());
    let Some(s) = session(&native.db, &hash).await? else {
        return Ok(false);
    };
    let user = s
        .get("userId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let life = Lifetimes::of(native).await?;
    revoke_by_hash(&native.db, &user, &hash, &life).await
}

async fn create_with(
    db: &PgPool,
    user_id: &str,
    opts: &NewSession<'_>,
    life: &Lifetimes,
) -> Result<Result<(String, Map<String, Value>), Refused>, Failure> {
    let ttl_ms = opts.ttl_ms.unwrap_or(life.max_age_ms);
    let row: Option<(String, bool, bool, String)> = sqlx::query_as(
        "SELECT username, is_admin, is_active, kind::text FROM users WHERE id = $1::uuid",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    let Some((username, is_admin, is_active, kind)) = row else {
        return Err(Failure::internal("User not found"));
    };
    if !is_active || kind == "remote" {
        tracing::warn!(user_id, "Session refused: account is disabled or remote");
        return Ok(Err(Refused::Inactive));
    }
    enforce_cap(db, user_id, ttl_ms <= EPHEMERAL_TTL_MAX_MS, life).await?;
    let token = generate_session_token().map_err(|e| Failure::internal(e.to_string()))?;
    let now = now_ms();
    let mut s = Map::new();
    s.insert("userId".into(), user_id.into());
    s.insert("username".into(), username.into());
    s.insert("isAdmin".into(), is_admin.into());
    if let Some((kind, id)) = opts.channel {
        s.insert("channelType".into(), kind.into());
        s.insert("channelId".into(), id.into());
    }
    if let Some(ip) = opts.ip {
        s.insert("ipAddress".into(), ip.into());
    }
    if let Some(agent) = opts.user_agent {
        s.insert("userAgent".into(), agent.into());
    }
    s.insert("createdAt".into(), iso(now).into());
    s.insert("expiresAt".into(), iso(now + ttl_ms).into());
    s.insert("lastActivityAt".into(), iso(now).into());
    let raw = Value::Object(s.clone()).to_string();
    #[allow(clippy::cast_possible_truncation)]
    let ttl_secs = (ttl_ms / 1000.0) as i64;
    kv::set(db, &session_cache_key(&token), &raw, ttl_secs).await?;
    let mut hashes = index(db, user_id).await?;
    hashes.push(sha256_hex(token.as_bytes()));
    write_index(db, user_id, &hashes, life).await?;
    tracing::info!(user_id, "Session created");
    Ok(Ok((token, s)))
}

// ── pairing ────────────────────────────────────────────────────────────────

fn pairing_key(code: &str) -> String {
    format!("{PAIRING_CODE_PREFIX}{}", sha256_hex(code.as_bytes()))
}

/// `getLanIp`: the first non-internal IPv4 address of this host.
fn lan_ip() -> Option<IpAddr> {
    // ponytail: the address of the default route's interface, found by
    // `connect` on a UDP socket (no packet is sent); Node walks
    // `os.networkInterfaces()` in name order, which can pick another NIC on
    // a multi-homed host. Enumerate interfaces if that ever matters.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (ip.is_ipv4() && !ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// `POST /api/devices/pair/generate`: a five-minute one-time code and the
/// URLs a phone can reach.
pub(crate) async fn generate(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let code = generate_token::<16>().map_err(|e| Failure::internal(e.to_string()))?;
    let data = json!({
        "userId": user.id,
        "username": user.username,
        "isAdmin": user.is_admin,
        "createdAt": iso(now_ms()),
    });
    kv::set(
        &native.db,
        &pairing_key(&code),
        &data.to_string(),
        PAIRING_CODE_TTL,
    )
    .await?;
    tracing::info!(user_id = user.id, "Device pairing code generated");
    // Only API_HOST/API_PORT are read: the upstream URL must not be required,
    // or the route fails once nothing is proxied (Phase 6).
    let api = Config::from_env_requiring(native.settings().env(), &[])
        .map_err(|e| Failure::internal(e.to_string()))?
        .api;
    let loopback = matches!(api.host.as_str(), "127.0.0.1" | "localhost" | "::1");
    let lan = if loopback { None } else { lan_ip() };
    let server_url = lan.map(|ip| format!("http://{ip}:{}", api.port));
    let warning = if loopback {
        Some(format!(
            "The API listens on {} only, so phones on the LAN cannot reach it. Set API_HOST=0.0.0.0 (or a LAN address) and restart, or configure a public URL.",
            api.host
        ))
    } else if lan.is_none() {
        Some("No LAN address found on this host; only the public URL can be used.".to_owned())
    } else {
        None
    };
    let snap = native.settings().current().await;
    // `(await settings.get('oauth.publicUrl') as string) || null`.
    let public_url = snap
        .as_ref()
        .and_then(|s| s.service.get("oauth.publicUrl").cloned())
        .filter(js::truthy)
        .unwrap_or(Value::Null);
    Ok(Reply::ok(json!({
        "code": code,
        "expiresIn": PAIRING_CODE_TTL,
        "serverUrl": server_url,
        "publicUrl": public_url,
        "warning": warning,
    })))
}

/// `POST /api/devices/pair/redeem` (public): trade a code for a mobile session.
pub(crate) async fn redeem(
    State(state): State<Arc<AppState>>,
    Extension(ClientAddr(ip)): Extension<ClientAddr>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&bytes)?;
    let code = string(&b, "code", 0, usize::MAX, true)?.unwrap_or_default();
    let device_name = string(&b, "deviceName", 0, usize::MAX, false)?;
    let native = native(&state)?;
    let db = &native.db;
    let Some(raw) = kv::take(db, &pairing_key(code)).await? else {
        return Ok(Reply::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid or expired pairing code" }),
        ));
    };
    let pairing: Value =
        serde_json::from_str(&raw).map_err(|e| Failure::internal(e.to_string()))?;
    let user_id = pairing
        .get("userId")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::internal("pairing data without a user"))?;
    // `deviceName || user-agent || 'Mobile App'`.
    let agent = device_name
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            headers
                .get(header::USER_AGENT)
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Mobile App".to_owned());
    let life = Lifetimes::of(native).await?;
    let created = create_session(
        db,
        user_id,
        ip.as_deref(),
        &format!("Mobile: {agent}"),
        life.mobile_ms,
        &life,
    )
    .await?;
    let (token, session) = match created {
        Ok(made) => made,
        Err(Refused::Inactive) => {
            return Ok(Reply::status(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Account is disabled" }),
            ));
        }
    };
    tracing::info!(user_id, device_name, "Mobile device paired successfully");
    Ok(Reply::ok(json!({
        "token": token,
        "user": {
            "id": pairing.get("userId"),
            "username": pairing.get("username"),
            "isAdmin": pairing.get("isAdmin"),
        },
        "expiresAt": session.get("expiresAt"),
    })))
}

/// `GET /api/devices`: the caller's live mobile sessions.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let db = &native(&state)?.db;
    let devices: Vec<Value> = list_with_hashes(db, &user.id)
        .await?
        .into_iter()
        .filter_map(|(hash, s)| {
            let agent = s.get("userAgent").and_then(Value::as_str)?;
            if !agent.starts_with("Mobile:") {
                return None;
            }
            let name = agent.replacen("Mobile: ", "", 1);
            let mut d = Map::new();
            d.insert("sessionId".into(), hash.into());
            d.insert(
                "deviceName".into(),
                if name.is_empty() {
                    "Unknown Device".into()
                } else {
                    name.into()
                },
            );
            // Absent keys stay absent, as `JSON.stringify` drops `undefined`.
            for (to, from) in [
                ("lastActivity", "lastActivityAt"),
                ("createdAt", "createdAt"),
                ("ipAddress", "ipAddress"),
            ] {
                if let Some(v) = s.get(from) {
                    d.insert(to.into(), v.clone());
                }
            }
            Some(Value::Object(d))
        })
        .collect();
    Ok(Reply::ok(json!({ "devices": devices })))
}

/// `DELETE /api/devices/{sessionId}`: revoke one of the caller's sessions by hash.
pub(crate) async fn revoke(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(session_id): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let life = Lifetimes::of(native).await?;
    if !revoke_by_hash(&native.db, &user.id, &session_id, &life).await? {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Device session not found or access denied" }),
        ));
    }
    tracing::info!(user_id = user.id, "Mobile device session revoked");
    Ok(Reply::ok(json!({ "success": true })))
}

/// `DELETE /api/devices/push-token`: Node's router sends it to
/// `/:sessionId` (only `PUT` is declared on the static path), so it revokes
/// a session named `push-token`.
pub(crate) async fn revoke_push_token_path(
    state: State<Arc<AppState>>,
    principal: Extension<Principal>,
) -> Result<Reply, Failure> {
    revoke(state, principal, Path("push-token".to_owned())).await
}

// ── push tokens ────────────────────────────────────────────────────────────

/// `AppwritePushConfig`.
#[derive(Clone)]
struct Appwrite {
    endpoint: String,
    project_id: String,
    provider_id: String,
    api_key: String,
}

/// Who sends a push: own Appwrite, else own FCM, else the hosted relay.
enum Sender<'a> {
    Appwrite(&'a Appwrite),
    Fcm(&'a Value),
    Relay,
}

#[derive(Clone)]
struct PushConfig {
    appwrite: Option<Appwrite>,
    /// The Firebase service account, when one is stored and usable.
    fcm: Option<Value>,
}

/// The push config this process loaded, with the `notifications.*` settings
/// it was loaded under: Node caches it per process and drops it when a
/// `notifications` setting changes (src/config/hot-reload.ts).
type Marks = Vec<(String, Value)>;
static PUSH: Mutex<Option<(Marks, PushConfig)>> = Mutex::const_new(None);

fn notification_settings(
    native_settings: Option<&crate::pipeline::settings::Settings>,
) -> Vec<(String, Value)> {
    let mut v: Vec<(String, Value)> = native_settings
        .map(|s| {
            s.service
                .iter()
                .filter(|(k, _)| k.starts_with("notifications."))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// `loadAppwriteConfig` / `loadFcmServiceAccount`: system vault entries; a
/// missing, unreadable or incomplete one is "not configured".
async fn load_push(native: &Native) -> PushConfig {
    // Node's warnings, error text only: never the stored secret.
    let read = |name: &'static str, what: &'static str| async move {
        let raw = match native.vault_keys().await {
            Ok(keys) => super::vault::get_by_name(&native.db, &keys, "system", name)
                .await
                .map_err(|err| err.to_string()),
            Err(err) => Err(err.to_string()),
        };
        let raw = raw
            .map_err(|err| tracing::warn!(err, "{what}"))
            .ok()
            .flatten()?;
        serde_json::from_str::<Value>(&raw)
            .map_err(|err| tracing::warn!(err = %err, "{what}"))
            .ok()
    };
    let appwrite = read("appwrite_push", "Appwrite push config unavailable")
        .await
        .and_then(|cfg| {
            let field = |k: &str| {
                cfg.get(k)
                    .filter(|v| js::truthy(v))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let out = (|| {
                Some(Appwrite {
                    endpoint: field("endpoint")?,
                    project_id: field("projectId")?,
                    provider_id: field("providerId")?,
                    api_key: field("apiKey")?,
                })
            })();
            if out.is_none() {
                tracing::warn!(
                    "Appwrite push config needs endpoint, projectId, providerId and apiKey; Appwrite push disabled"
                );
            }
            out
        });
    let fcm = read(
        "fcm_service_account",
        "FCM service account unavailable; push disabled",
    )
    .await
    .filter(|sa| {
        let shaped = sa.get("client_email").is_some_and(Value::is_string)
            && sa.get("private_key").is_some_and(Value::is_string);
        if !shaped {
            tracing::warn!("FCM service account unavailable; push disabled");
        } else if !sa.get("project_id").is_some_and(js::truthy) {
            tracing::warn!("FCM service account JSON has no project_id; push disabled");
            return false;
        }
        shaped
    });
    PushConfig { appwrite, fcm }
}

impl PushConfig {
    /// The hosted relay is only the fallback: an own Appwrite or FCM setup wins.
    fn sender(&self) -> Sender<'_> {
        match (&self.appwrite, &self.fcm) {
            (Some(aw), _) => Sender::Appwrite(aw),
            (None, Some(sa)) => Sender::Fcm(sa),
            (None, None) => Sender::Relay,
        }
    }
}

async fn push_config(native: &Native) -> PushConfig {
    let snap = native.settings().current().await;
    let marks = notification_settings(snap.as_deref());
    let mut cached = PUSH.lock().await;
    if let Some((seen, cfg)) = cached.as_ref()
        && *seen == marks
    {
        return cfg.clone();
    }
    let cfg = load_push(native).await;
    *cached = Some((marks, cfg.clone()));
    cfg
}

/// `appwriteTargetId`: the first 32 hex chars of the token's sha256.
pub(crate) fn target_id(token: &str) -> String {
    sha256_hex(token.as_bytes())[..32].to_owned()
}

async fn appwrite_call(
    cfg: &Appwrite,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut req = reqwest::Client::new()
        .request(
            method,
            format!("{}{path}", cfg.endpoint.trim_end_matches('/')),
        )
        .header("x-appwrite-project", &cfg.project_id)
        .header("x-appwrite-key", &cfg.api_key)
        .header("content-type", "application/json")
        .timeout(APPWRITE_TIMEOUT);
    if let Some(b) = body {
        req = req.body(b.to_string());
    }
    req.send().await
}

/// `HTTP <status> <first 200 chars of the body>`.
async fn http_error(what: &str, res: reqwest::Response) -> String {
    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    let cut: String = String::from_utf16_lossy(&text.encode_utf16().take(200).collect::<Vec<_>>());
    format!("{what}: HTTP {status} {cut}")
}

/// The Appwrite half of `register`: `None` on success, else why the target
/// could not be made (the row stays; the next login retries).
async fn appwrite_register(
    cfg: &Appwrite,
    prev_owner: Option<&str>,
    user_id: &str,
    token: &str,
    device_name: Option<&str>,
) -> Option<String> {
    let target = target_id(token);
    let run = async {
        if let Some(prev) = prev_owner.filter(|p| *p != user_id) {
            appwrite_call(
                cfg,
                reqwest::Method::DELETE,
                &format!("/users/{prev}/targets/{target}"),
                None,
            )
            .await?;
        }
        // 409 = user / target already exists, the normal re-login case.
        let u = appwrite_call(
            cfg,
            reqwest::Method::POST,
            "/users",
            Some(json!({ "userId": user_id })),
        )
        .await?;
        if !u.status().is_success() && u.status().as_u16() != 409 {
            return Ok(Some(http_error("Appwrite user", u).await));
        }
        let mut body = json!({
            "targetId": target,
            "providerType": "push",
            "identifier": token,
            "providerId": cfg.provider_id,
        });
        if let Some(name) = device_name.filter(|n| !n.is_empty()) {
            body["name"] = name.into();
        }
        let t = appwrite_call(
            cfg,
            reqwest::Method::POST,
            &format!("/users/{user_id}/targets"),
            Some(body),
        )
        .await?;
        if !t.status().is_success() && t.status().as_u16() != 409 {
            return Ok(Some(http_error("Appwrite target", t).await));
        }
        Ok::<_, reqwest::Error>(None)
    };
    match run.await {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!(%err, "Appwrite push target registration failed");
            Some(format!("Appwrite unreachable: {err}"))
        }
    }
}

/// `PUT /api/devices/push-token`: upsert this device's token for the caller.
pub(crate) async fn put_push_token(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let b = object(&bytes)?;
    let token = string(&b, "token", 16, 4096, true)?.unwrap_or_default();
    let Some(platform @ ("android" | "ios" | "web")) = b.get("platform").and_then(Value::as_str)
    else {
        return Err(invalid());
    };
    // A web token is the browser's subscription JSON; its endpoint is posted to.
    if platform == "web" && crate::web_push::parse(token).is_none() {
        return Err(invalid());
    }
    // Omitted keeps the stored name: Drizzle drops `undefined` from Node's
    // upsert `SET` (`null` is rejected above, so `None` means omitted).
    let device_name = string(&b, "deviceName", 0, 120, false)?;
    let Some(user) = principal.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let db = &native.db;
    let prev: Option<String> =
        sqlx::query_scalar("SELECT user_id::text FROM push_tokens WHERE token = $1")
            .bind(token)
            .fetch_optional(db)
            .await?;
    sqlx::query(
        "INSERT INTO push_tokens (user_id, token, platform, device_name) VALUES ($1::uuid, $2, $3, $4)
         ON CONFLICT (token) DO UPDATE SET user_id = EXCLUDED.user_id, platform = EXCLUDED.platform,
           device_name = COALESCE(EXCLUDED.device_name, push_tokens.device_name),
           last_seen_at = now()",
    )
    .bind(&user.id)
    .bind(token)
    .bind(platform)
    .bind(device_name)
    .execute(db)
    .await?;
    if platform == "web" {
        // Each browser profile and re-subscription adds a row: keep the newest.
        sqlx::query(
            "DELETE FROM push_tokens WHERE id IN (SELECT id FROM push_tokens
               WHERE user_id = $1::uuid AND platform = 'web'
               ORDER BY last_seen_at DESC, created_at DESC OFFSET $2)",
        )
        .bind(&user.id)
        .bind(MAX_WEB_SUBSCRIPTIONS)
        .execute(db)
        .await?;
    }
    let cfg = push_config(native).await;
    let error = match &cfg.appwrite {
        Some(aw) if platform != "web" => {
            appwrite_register(aw, prev.as_deref(), &user.id, token, device_name).await
        }
        _ => None,
    };
    let configured = match cfg.sender() {
        _ if platform == "web" => true,
        Sender::Relay => crate::hosted_relay::push_on(native).await,
        _ => true,
    };
    let mut out = json!({ "registered": error.is_none(), "pushConfigured": configured });
    if let Some(e) = error {
        out["error"] = e.into();
    }
    Ok(Reply::ok(out))
}

/// `FcmPushService.sendToUser`: push `title`/`body`/`data` to every paired
/// device of `user`, through Appwrite Messaging when configured, else FCM v1.
/// Best effort like Node: failures are logged, never returned. Returns the
/// number of accepted sends. Through the hosted relay, `relay_body` replaces
/// `body` when given: the relay operator and Google see what passes there.
/// Web (PWA) subscriptions get Web Push directly with the full `body`: it is
/// encrypted to the browser, so the push service cannot read it.
pub(crate) async fn send_to_user(
    native: &Native,
    user: &str,
    title: &str,
    body: &str,
    relay_body: Option<&str>,
    data: &Map<String, Value>,
) -> usize {
    let rows: Vec<(String, String)> =
        match sqlx::query_as("SELECT token, platform FROM push_tokens WHERE user_id = $1::uuid")
            .bind(user)
            .fetch_all(&native.db)
            .await
        {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!(%err, "Push tokens unreadable");
                return 0;
            }
        };
    let (web, mobile): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(_, p)| p == "web");
    let mut sent = 0;
    if !web.is_empty() {
        let web: Vec<String> = web.into_iter().map(|(t, _)| t).collect();
        let (accepted, dead) = crate::web_push::send(native, &web, title, body, data).await;
        drop_tokens(native, &dead).await;
        sent = accepted;
    }
    let tokens: Vec<String> = mobile.into_iter().map(|(t, _)| t).collect();
    if tokens.is_empty() {
        return sent;
    }
    sent + send_mobile(native, &tokens, title, body, relay_body, data).await
}

/// The Appwrite / FCM / relay half of [`send_to_user`].
async fn send_mobile(
    native: &Native,
    tokens: &[String],
    title: &str,
    body: &str,
    relay_body: Option<&str>,
    data: &Map<String, Value>,
) -> usize {
    let cfg = push_config(native).await;
    let aw = match cfg.sender() {
        Sender::Appwrite(aw) => aw,
        Sender::Fcm(sa) => return fcm_send(native, sa, tokens, title, body, data).await,
        Sender::Relay if crate::hosted_relay::push_on(native).await => {
            let (accepted, dead) =
                crate::hosted_relay::push(native, tokens, title, relay_body.unwrap_or(body), data)
                    .await;
            drop_tokens(native, &dead).await;
            return accepted;
        }
        Sender::Relay => return 0,
    };
    let msg = json!({
        "messageId": uuid::Uuid::new_v4().to_string(),
        "title": title,
        "body": body,
        "data": data,
        "targets": tokens.iter().map(|t| target_id(t)).collect::<Vec<_>>(),
        "priority": "high",
    });
    match appwrite_call(
        aw,
        reqwest::Method::POST,
        "/messaging/messages/push",
        Some(msg),
    )
    .await
    {
        Ok(res) if res.status().is_success() => return tokens.len(),
        Ok(res) => {
            let detail = http_error("Appwrite push", res).await;
            tracing::warn!(detail, "Appwrite push rejected");
        }
        Err(err) => tracing::warn!(%err, "Appwrite push failed"),
    }
    // ponytail: Appwrite delivers asynchronously, so dead tokens are not pruned here (as Node).
    0
}

/// The FCM v1 half of [`send_to_user`]: one send per device token; tokens
/// FCM reports as gone are deleted.
async fn fcm_send(
    native: &Native,
    sa: &Value,
    tokens: &[String],
    title: &str,
    body: &str,
    data: &Map<String, Value>,
) -> usize {
    let http = reqwest::Client::new();
    // ponytail: one token mint per send (Node caches it ~1 h); cache when push volume matters.
    let access = match super::health_checker::mint_vertex_token(&http, sa).await {
        Ok(t) => t,
        Err(err) => {
            tracing::error!(err, "FCM: could not mint an access token");
            return 0;
        }
    };
    let url = format!(
        "https://fcm.googleapis.com/v1/projects/{}/messages:send",
        sa["project_id"].as_str().unwrap_or_default()
    );
    let (mut accepted, mut dead) = (0, Vec::new());
    for token in tokens {
        let mut notification = json!({ "title": title });
        if !body.is_empty() {
            notification["body"] = body.into();
        }
        let message = json!({ "message": {
            "token": token, "notification": notification, "data": data,
            "android": { "priority": "high" },
            "apns": { "payload": { "aps": { "sound": "default", "interruption-level": "time-sensitive" } } },
        }});
        let sent = http
            .post(&url)
            .bearer_auth(&access)
            .json(&message)
            .timeout(APPWRITE_TIMEOUT)
            .send()
            .await;
        match sent {
            Ok(res) if res.status().is_success() => accepted += 1,
            Ok(res) => {
                let status = res.status().as_u16();
                let detail = res.text().await.unwrap_or_default();
                if unregistered(&detail) {
                    dead.push(token.clone());
                } else {
                    tracing::warn!(status, "FCM send rejected");
                }
            }
            Err(err) => tracing::warn!(%err, "FCM send failed"),
        }
    }
    drop_tokens(native, &dead).await;
    accepted
}

/// FCM's explicit `UNREGISTERED`. Not a bare 404: a wrong `project_id` answers
/// 404 for every token and must not wipe them all.
fn unregistered(detail: &str) -> bool {
    serde_json::from_str::<Value>(detail).is_ok_and(|v| {
        v["error"]["details"]
            .as_array()
            .is_some_and(|d| d.iter().any(|d| d["errorCode"] == "UNREGISTERED"))
    })
}

/// Deletes device tokens FCM or a push service reported as gone.
async fn drop_tokens(native: &Native, dead: &[String]) {
    if dead.is_empty() {
        return;
    }
    let removed = sqlx::query("DELETE FROM push_tokens WHERE token = ANY($1)")
        .bind(dead)
        .execute(&native.db)
        .await;
    if let Err(err) = removed {
        tracing::warn!(%err, "Could not drop unregistered device tokens");
    }
}

/// `GET /api/devices/web-push-key`: the VAPID public key a browser subscribes
/// with (`applicationServerKey`), made on first call.
pub(crate) async fn web_push_key(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
) -> Result<Reply, Failure> {
    if principal.user.is_none() {
        return Ok(unauthenticated());
    }
    let key = crate::web_push::public_key(native(&state)?)
        .await
        .map_err(Failure::internal)?;
    Ok(Reply::ok(json!({ "publicKey": key })))
}

/// `DELETE /api/devices/push-token/{token}`: forget the caller's token
/// (another user's token is "not removed", not deleted).
pub(crate) async fn delete_push_token(
    State(state): State<Arc<AppState>>,
    Extension(principal): Extension<Principal>,
    Path(token): Path<String>,
) -> Result<Reply, Failure> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(unauthenticated());
    };
    let native = native(&state)?;
    let deleted: Vec<String> = sqlx::query_scalar(
        "DELETE FROM push_tokens WHERE token = $1 AND user_id = $2::uuid RETURNING platform",
    )
    .bind(&token)
    .bind(&user.id)
    .fetch_all(&native.db)
    .await?;
    if deleted.iter().any(|p| p != "web")
        && let Some(aw) = push_config(native).await.appwrite
    {
        let path = format!("/users/{}/targets/{}", user.id, target_id(&token));
        if let Err(err) = appwrite_call(&aw, reqwest::Method::DELETE, &path, None).await {
            tracing::warn!(%err, "Appwrite push target removal failed");
        }
    }
    Ok(Reply::ok(json!({ "removed": !deleted.is_empty() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_unregistered_drops_a_token() {
        let gone = r#"{"error":{"status":"NOT_FOUND","details":[{"errorCode":"UNREGISTERED"}]}}"#;
        assert!(unregistered(gone));
        assert!(!unregistered(r#"{"error":{"status":"NOT_FOUND"}}"#));
        assert!(!unregistered("Not Found"));
    }

    #[test]
    fn own_push_setup_wins_over_the_relay() {
        let aw = Appwrite {
            endpoint: "e".into(),
            project_id: "p".into(),
            provider_id: "v".into(),
            api_key: "k".into(),
        };
        let cfg = |appwrite: Option<Appwrite>, fcm: Option<Value>| PushConfig { appwrite, fcm };
        let sa = Some(json!({"project_id": "p"}));
        assert!(matches!(
            cfg(Some(aw.clone()), sa.clone()).sender(),
            Sender::Appwrite(_)
        ));
        assert!(matches!(cfg(None, sa).sender(), Sender::Fcm(_)));
        assert!(matches!(cfg(None, None).sender(), Sender::Relay));
    }

    #[test]
    fn iso_and_target_ids_match_node() {
        assert_eq!(iso(1_790_000_000_123.0), "2026-09-21T14:13:20.123Z");
        assert!(
            (ms_of(Some(&json!("2026-09-21T14:13:20.123Z"))) - 1_790_000_000_123.0).abs() < 0.5
        );
        assert!(ms_of(Some(&json!("soon"))).is_nan());
        // createHash('sha256').update('abc').digest('hex').slice(0, 32)
        assert_eq!(target_id("abc"), "ba7816bf8f01cfea414140de5dae2223");
    }

    #[test]
    fn string_limits_count_utf16_and_reject_invalid_types() {
        for (value, accepted) in [
            (json!(""), false),
            (json!("a"), true),
            (json!("ab"), true),
            (json!("abc"), false),
            (json!("😀"), true),
            (json!("😀a"), false),
            (Value::Null, false),
            (json!(1), false),
            (json!(["a"]), false),
        ] {
            let body = Map::from_iter([("code".into(), value)]);
            assert_eq!(string(&body, "code", 1, 2, true).is_ok(), accepted);
        }
        let empty = Map::new();
        assert_eq!(string(&empty, "code", 1, 2, false).unwrap(), None);
        assert!(string(&empty, "code", 1, 2, true).is_err());
    }

    #[test]
    fn session_expiry_is_exclusive_and_invalid_dates_are_dead() {
        let now = 1_790_000_000_123.0;
        for (expires, expected) in [
            (json!(iso(now - 1.0)), false),
            (json!(iso(now)), false),
            (json!(iso(now + 1.0)), true),
            (json!("invalid"), false),
            (Value::Null, false),
            (json!(now + 1.0), false),
        ] {
            let session = Map::from_iter([("expiresAt".into(), expires)]);
            assert_eq!(live(&session, now), expected);
        }
        assert!(!live(&Map::new(), now));
    }

    #[test]
    fn index_ttl_is_the_longer_lifetime() {
        let life = Lifetimes {
            max_age_ms: 86_400_000.0,
            mobile_ms: 2_592_000_000.0,
        };
        assert_eq!(life.index_ttl(), 2_592_000);
    }
}
