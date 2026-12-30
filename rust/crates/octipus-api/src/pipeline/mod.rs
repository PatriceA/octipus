//! The Node request pipeline for native `/api` routes.
//!
//! A native route answers like the Node route it replaces, including
//! everything `createServer` (src/api/server.ts) and the application layer
//! (src/api/http/app.ts) do around a handler, in Node's order:
//!
//! 1. non-canonical path → 400 (the after-steps still run);
//! 2. derives: who is asking ([`auth`]), in which workspace ([`workspace`]);
//! 3. before-hooks: module off → 404, workspace unresolved → 503, rate
//!    limits → 429, auth guard → 401, workspace denied → 404;
//! 4. the handler, which gets the [`Principal`] as an extension;
//! 5. after-hooks: CORS and security headers, rate-limit headers, audit shadow.
//!
//! Where a request needs Node state Rust does not own yet (the artifact host,
//! an admin impersonating a user), the
//! request is handed to Node untouched before any rate-limit counter moves;
//! Node then answers exactly as it would have. Without a database the
//! pipeline hands eligible requests to Node. Plugin routes and every CORS
//! preflight answer in Rust even when the shared pipeline cannot run a
//! handler.

pub mod audit;
pub mod auth;
pub(crate) mod client_ip;
pub mod guards;
pub(crate) mod settings;
pub mod workspace;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use octipus_core::config::Env;
use octipus_db::kv;
pub(crate) use octipus_security::crypto::js_trim;
use serde_json::{Value, json};
use sqlx::PgPool;

pub use auth::{Credential, Principal, PrincipalKind, User, Workspace};
use octipus_security::vault::VaultKeys;
use settings::{Live, Settings};

use crate::AppState;

/// What native routes need besides the proxy: the shared database and the
/// process environment (settings fall back to it like Node's registry).
pub struct Native {
    pub(crate) db: PgPool,
    /// `API_RATE_LIMIT_PER_MINUTE`, read once like Node's module constant.
    baseline_ip_limit: f64,
    settings: Live,
    quotas: QuotaCache,
    /// The vault keys, derived on first use (100 000 PBKDF2 rounds).
    vault: tokio::sync::OnceCell<Arc<VaultKeys>>,
    /// The mounted-skill snapshot and usage ticks (Node's skill registry).
    skills: crate::routes::skill_registry::Registry,
}

impl Native {
    #[must_use]
    pub fn new(db: PgPool, env: Env) -> Self {
        let baseline_ip_limit = env
            .get("API_RATE_LIMIT_PER_MINUTE")
            .and_then(|raw| settings::js_number(raw))
            .filter(|n| n.is_finite() && *n >= 0.0)
            .unwrap_or(600.0);
        Self {
            settings: Live::new(db.clone(), env),
            db,
            baseline_ip_limit,
            quotas: QuotaCache::default(),
            vault: tokio::sync::OnceCell::new(),
            skills: crate::routes::skill_registry::Registry::default(),
        }
    }

    /// `initializeVault`: the keys of `MASTER_KEY`, derived once. A missing
    /// key fails the request (Node does not start without one).
    pub(crate) async fn vault_keys(&self) -> Result<Arc<VaultKeys>, Failure> {
        let master = self
            .settings
            .env()
            .get("MASTER_KEY")
            .cloned()
            .unwrap_or_default();
        self.vault
            .get_or_try_init(|| async move {
                tokio::task::spawn_blocking(move || VaultKeys::new(&master).map(Arc::new))
                    .await
                    .map_err(|e| Failure::internal(e.to_string()))?
                    .map_err(|e| Failure::internal(e.to_string()))
            })
            .await
            .cloned()
    }

    /// The front's settings snapshot and listener.
    pub(crate) fn settings(&self) -> &Live {
        &self.settings
    }

    /// The swarm configuration as of now, `None` while no settings snapshot
    /// could be loaded. Native spawn tools call this once per spawn, as
    /// Node's `getLevelDefault` reads config on each call, so a
    /// `settings:changed` event for `swarm.levelDefaults.*` reaches the next
    /// spawn without a restart.
    pub async fn swarm_config(&self) -> Option<octipus_core::swarm::SwarmConfig> {
        let snapshot = self.settings.current().await?;
        Some(octipus_core::swarm::SwarmConfig::from_settings(
            &snapshot.service,
        ))
    }

    /// The skill registry's filesystem snapshot.
    pub(crate) fn skills(&self) -> &crate::routes::skill_registry::Registry {
        &self.skills
    }

    /// Node answered a write the front proxied. Node's own caches already
    /// show it; catch up before the client sees the answer.
    pub(crate) async fn after_write(&self, path: &str, status: StatusCode) {
        // Node rescanned its mounted skills; rescan the front's copy too.
        // Elysia's loose paths: one trailing slash reaches the same route.
        let route = path.strip_suffix('/').unwrap_or(path);
        if route == "/api/skills/reload-mounted" && status == StatusCode::OK {
            // A failed rescan keeps the last snapshot, as Node's does.
            let _ = self.skills.reload(self).await;
        }
        // `setOverride`/`clearOverride` drop the user's entry (admin.ts).
        // ponytail: drops every user's entry, which only refills from the
        // same rows; parse the user id if refill load ever matters.
        if path.starts_with("/api/admin/quotas/") {
            self.quotas.clear();
        }
        self.settings.settle().await;
    }
}

/// `QUOTA_TTL_MS` of src/security/quotas.ts.
const QUOTA_TTL: Duration = Duration::from_secs(10);
/// `CACHE_MAX` of src/security/quotas.ts.
const QUOTA_CACHE_MAX: usize = 5_000;

/// Node's `quotaCache`: each user's effective per-minute cap (override, else
/// `api.rateLimitMax` at the time of the read) for [`QUOTA_TTL`]. A failed
/// read is not cached.
#[derive(Default)]
struct QuotaCache(Mutex<HashMap<String, (f64, Instant)>>);

impl QuotaCache {
    fn get(&self, user: &str, now: Instant) -> Option<f64> {
        let map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(user)
            .filter(|(_, expires)| *expires > now)
            .map(|(max, _)| *max)
    }

    /// `remember`: past the cap drop expired entries, then everything.
    fn remember(&self, user: &str, max: f64, now: Instant) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= QUOTA_CACHE_MAX {
            map.retain(|_, (_, expires)| *expires > now);
            if map.len() >= QUOTA_CACHE_MAX {
                map.clear();
            }
        }
        map.insert(user.to_owned(), (max, now + QUOTA_TTL));
    }

    fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// A failure inside the pipeline or a handler, answered like Node's error hook.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// A route schema rejected the input: 422 `Invalid request data`.
    #[error("invalid {0}")]
    Validation(String),
    /// A name or id that must be unique is in use: 409 `That already exists`.
    #[error("{0}")]
    Taken(String),
    /// No space left where the file goes: 507 `The server's disk is full`.
    #[error("{0}")]
    Full(String),
    /// Anything else: 500 `Internal server error`, logged.
    #[error("{0}")]
    Internal(String),
}

impl Failure {
    pub(crate) fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }
}

impl From<sqlx::Error> for Failure {
    fn from(err: sqlx::Error) -> Self {
        let taken = err
            .as_database_error()
            .is_some_and(sqlx::error::DatabaseError::is_unique_violation);
        if taken {
            Self::Taken(err.to_string())
        } else {
            Self::Internal(err.to_string())
        }
    }
}

impl From<std::io::Error> for Failure {
    fn from(err: std::io::Error) -> Self {
        use std::io::ErrorKind::{QuotaExceeded, StorageFull};
        if matches!(err.kind(), StorageFull | QuotaExceeded) {
            Self::Full(err.to_string())
        } else {
            Self::Internal(err.to_string())
        }
    }
}

impl From<octipus_models::workspace::ResolveError> for Failure {
    fn from(err: octipus_models::workspace::ResolveError) -> Self {
        Self::Internal(err.to_string())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        // Node's error hook never sets `set.status`: the audit row says 200.
        match self {
            Self::Validation(detail) => {
                tracing::debug!(detail, "Request rejected");
                json_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    &json!({ "error": "Invalid request data" }),
                )
            }
            Self::Taken(detail) => {
                tracing::warn!(detail, "Already exists");
                json_response(
                    StatusCode::CONFLICT,
                    &json!({ "error": "That already exists", "code": "already_exists" }),
                )
            }
            Self::Full(detail) => {
                tracing::error!(detail, "The disk is full");
                json_response(
                    StatusCode::INSUFFICIENT_STORAGE,
                    &json!({ "error": "The server's disk is full. Nothing was saved.", "code": "disk_full" }),
                )
            }
            Self::Internal(detail) => {
                tracing::error!(detail, "Request error");
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": "Internal server error" }),
                )
            }
        }
    }
}

/// Marks a response whose status a hook or handler set explicitly
/// (`ctx.set.status`); the audit row records it, others record 200.
#[derive(Clone, Copy)]
struct ExplicitStatus(StatusCode);

/// `recordedClientIp`: the caller's address under `security.trustedProxies`,
/// `None` when unknown.
#[derive(Clone)]
pub(crate) struct ClientAddr(pub Option<String>);

/// A handler's JSON answer.
pub struct Reply {
    status: Option<StatusCode>,
    body: Value,
}

impl Reply {
    /// 200, status not set explicitly (Node returns the object).
    #[must_use]
    pub fn ok(body: Value) -> Self {
        Self { status: None, body }
    }

    /// The JSON body.
    #[must_use]
    pub(crate) fn body(&self) -> &Value {
        &self.body
    }

    /// Whether the handler answered with an error status (4xx/5xx).
    #[must_use]
    pub(crate) fn is_error(&self) -> bool {
        self.status.is_some_and(|s| s.as_u16() >= 400)
    }

    /// `ctx.set.status = status; return body`.
    #[must_use]
    pub fn status(status: StatusCode, body: Value) -> Self {
        Self {
            status: Some(status),
            body,
        }
    }
}

impl IntoResponse for Reply {
    fn into_response(self) -> Response {
        // `set.status = 204; return null`: no body, no content type.
        let mut res = if self.status == Some(StatusCode::NO_CONTENT) && self.body.is_null() {
            StatusCode::NO_CONTENT.into_response()
        } else {
            json_response(self.status.unwrap_or(StatusCode::OK), &self.body)
        };
        if let Some(s) = self.status {
            res.extensions_mut().insert(ExplicitStatus(s));
        }
        res
    }
}

/// A non-JSON answer whose status the handler set (`set.status`), so the
/// audit row records it as Node's does.
pub(crate) fn explicit(status: StatusCode, mut res: Response) -> Response {
    *res.status_mut() = status;
    res.extensions_mut().insert(ExplicitStatus(status));
    res
}

/// `toResponse` for an object: `JSON.stringify` with Node's content type.
pub(crate) fn json_response(status: StatusCode, body: &Value) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json;charset=utf-8"),
        )],
        body.to_string(),
    )
        .into_response()
}

fn refusal((status, body): guards::Refusal) -> Response {
    Reply::status(status, body).into_response()
}

/// Request facts every step reads.
struct Facts {
    method: Method,
    path: String,
    query: Option<String>,
    headers: HeaderMap,
    peer: Option<IpAddr>,
}

impl Facts {
    fn from_request(req: &Request) -> Self {
        Self {
            method: req.method().clone(),
            path: req.uri().path().to_owned(),
            query: req.uri().query().map(str::to_owned),
            headers: req.headers().clone(),
            peer: req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(a)| a.ip()),
        }
    }
}

/// The middleware around every native `/api` route.
#[allow(clippy::too_many_lines)] // Node's hook order, read top to bottom
pub(crate) async fn node_pipeline(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    // Node's CORS preflight answers in every state (no database, settings
    // still loading, a hand-over, a user without a default workspace): no
    // preflight reaches Node (D14).
    if req.method() == Method::OPTIONS {
        return preflight(&state, req).await;
    }
    let Some(native) = state.native.as_ref() else {
        // Without a database the public probes still answer from Rust (the
        // database ones as unhealthy); the rest of the health and metrics
        // groups refuse rather than reach Node (D14).
        let (method, path) = (req.method(), req.uri().path());
        let settings = Settings::resolve(&[], state.env());
        if blocked_artifact_request(state.env(), &settings, &req) {
            return json_response(StatusCode::NOT_FOUND, &json!({"error":"Not found"}));
        }
        if crate::routes::health::probe_wait(method, path).is_some() {
            return next.run(req).await;
        }
        return unavailable();
    };
    let started = Instant::now();
    let facts = Facts::from_request(&req);
    // Public probes wait for the settings snapshot at most their bound
    // (liveness not at all): a stalled database must not hold them.
    let probe = crate::routes::health::probe_wait(&facts.method, &facts.path);
    let current = match probe {
        Some(wait) => tokio::time::timeout(wait, native.settings.current())
            .await
            .ok()
            .flatten(),
        None => native.settings.current().await,
    };
    let Some(settings) = current else {
        if probe.is_some() {
            // Answer from the environment's settings; the artifact host
            // stays closed as far as they configure it.
            // ponytail: an `artifacts.host` stored only in the database is
            // unknown until the first snapshot loads; the probes set no
            // cookie and read no user data, so the gap is a status body.
            let settings = Settings::resolve(&[], native.settings.env());
            if on_artifact_host(native.settings.env(), &settings, &req) {
                return json_response(StatusCode::NOT_FOUND, &json!({"error": "Not found"}));
            }
            // The token-gated scrape needs more: an `artifacts.host` stored
            // only in the database is unknown here, so it answers only on
            // the app's own `PUBLIC_URL` host until the snapshot loads.
            if facts.path.starts_with("/api/metrics") && !on_app_host(native, &req) {
                return unavailable();
            }
            return after(
                native,
                &settings,
                &facts,
                Principal::ANONYMOUS,
                vec![],
                started,
                next.run(req).await,
            );
        }
        return unavailable();
    };
    let artifact = on_artifact_host(native.settings.env(), &settings, &req);
    if blocked_artifact_request(native.settings.env(), &settings, &req) {
        return json_response(StatusCode::NOT_FOUND, &json!({"error":"Not found"}));
    }
    let mut req = req;
    let facts = if artifact {
        req.headers_mut().remove(header::AUTHORIZATION);
        req.headers_mut().remove(header::COOKIE);
        Facts::from_request(&req)
    } else {
        facts
    };
    // Route groups that read their body up front (Node's body parsing).
    let req = crate::routes::read_group_body(req).await;
    let mut principal = Principal::ANONYMOUS;
    let mut extra: Vec<(HeaderName, String)> = vec![];
    let mut res = if guards::is_non_canonical_path(&facts.path) {
        refusal((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Bad request path", "code": "non_canonical_path" }),
        ))
    } else {
        match before(
            native,
            &settings,
            &facts,
            &mut principal,
            &mut extra,
            req,
            next,
        )
        .await
        {
            Ok(res) => res,
            Err(failure) => failure.into_response(),
        }
    };
    if artifact {
        res.headers_mut().remove(header::SET_COOKIE);
    }
    after(native, &settings, &facts, principal, extra, started, res)
}

/// `isArtifactHostRequest`: `req` is addressed to the configured artifact
/// host (and that host is not the app's own).
pub(crate) fn on_artifact_host(env: &Env, settings: &Settings, req: &Request) -> bool {
    if settings.artifacts_host.is_empty() {
        return false;
    }
    crate::routes::settings::matches_artifact_host(
        &settings.artifacts_host,
        public_url(env, settings),
        request_host(req),
    )
}

pub(crate) fn public_url<'a>(env: &'a Env, settings: &'a Settings) -> &'a str {
    settings
        .service
        .get("oauth.publicUrl")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| env.get("PUBLIC_URL").map(String::as_str))
        .unwrap_or_default()
}

fn root_artifact_page(path: &str) -> bool {
    let path = path.strip_suffix('/').unwrap_or(path);
    let Some(rest) = path.strip_prefix("/a/") else {
        return false;
    };
    let parts: Vec<_> = rest.split('/').collect();
    match parts.as_slice() {
        [slug] | [slug, "embed"] => !slug.is_empty(),
        [slug, "export" | "data", value] => !slug.is_empty() && !value.is_empty(),
        _ => false,
    }
}

fn blocked_artifact_request(env: &Env, settings: &Settings, req: &Request) -> bool {
    let path = req.uri().path();
    if on_artifact_host(env, settings, req) {
        !matches!(*req.method(), Method::GET | Method::HEAD)
            || (path != "/octipus-artifact-client.js" && !root_artifact_page(path))
    } else {
        root_artifact_page(path)
            && crate::routes::settings::artifact_host_name(
                &settings.artifacts_host,
                public_url(env, settings),
            )
            .is_some()
    }
}

/// Apply artifact-origin restrictions before serving unmatched paths.
pub(crate) async fn fallback_host(state: &AppState, req: Request) -> Result<Request, Response> {
    let (env, current) = match &state.native {
        Some(native) => (
            native.settings.env(),
            tokio::time::timeout(
                crate::routes::health::PROBE_TIMEOUT,
                native.settings.current(),
            )
            .await
            .ok()
            .flatten(),
        ),
        None => (state.env(), None),
    };
    let settings = current.unwrap_or_else(|| Arc::new(Settings::resolve(&[], env)));
    if blocked_artifact_request(env, &settings, &req) {
        return Err(json_response(
            StatusCode::NOT_FOUND,
            &json!({"error":"Not found"}),
        ));
    }
    Ok(req)
}

/// The request is addressed to the host of the environment's `PUBLIC_URL`,
/// which can never be the artifact host (`artifactHostSettingRefusal`).
fn on_app_host(native: &Native, req: &Request) -> bool {
    let public_url = native
        .settings
        .env()
        .get("PUBLIC_URL")
        .map_or("", String::as_str);
    crate::routes::settings::matches_app_host(public_url, request_host(req))
}

fn request_host(req: &Request) -> Option<&str> {
    req.headers().get(header::HOST).map_or_else(
        || {
            req.uri()
                .authority()
                .map(axum::http::uri::Authority::as_str)
        },
        |value| value.to_str().ok(),
    )
}

/// The CORS preflight (api/http/cors.ts) in Node's order: non-canonical path
/// → 400, artifact host → 404 (`createServer`'s first before-hook), else 204.
/// The after-hooks (CORS, security headers) run on all three. Settings are the
/// snapshot, else the environment's (no database, or not loaded within
/// [`PROBE_TIMEOUT`](crate::routes::health::PROBE_TIMEOUT)).
///
/// ponytail: Node runs its derives (session lookup, default workspace
/// creation) before this hook; a preflight carries no credentials, so they
/// are skipped. Run them here if a credentialed OPTIONS caller ever matters.
async fn preflight(state: &AppState, req: Request) -> Response {
    let facts = Facts::from_request(&req);
    let (env, snapshot) = match state.native.as_ref() {
        Some(native) => (
            native.settings.env(),
            tokio::time::timeout(
                crate::routes::health::PROBE_TIMEOUT,
                native.settings.current(),
            )
            .await
            .ok()
            .flatten(),
        ),
        None => (state.env(), None),
    };
    let settings = snapshot.unwrap_or_else(|| Arc::new(Settings::resolve(&[], env)));
    let mut extra = vec![];
    let res = if guards::is_non_canonical_path(&facts.path) {
        refusal((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Bad request path", "code": "non_canonical_path" }),
        ))
    } else if blocked_artifact_request(env, &settings, &req) {
        json_response(StatusCode::NOT_FOUND, &json!({"error": "Not found"}))
    } else {
        let requested = client_ip::header(&facts.headers, "access-control-request-headers");
        extra.extend([
            (
                HeaderName::from_static("access-control-allow-methods"),
                "GET,POST,PUT,PATCH,DELETE,OPTIONS".to_owned(),
            ),
            (
                HeaderName::from_static("access-control-allow-headers"),
                requested.unwrap_or_else(|| "*".to_owned()),
            ),
            (
                HeaderName::from_static("access-control-max-age"),
                "86400".to_owned(),
            ),
        ]);
        StatusCode::NO_CONTENT.into_response()
    };
    after_headers(&settings, &facts, extra, res)
}

/// No request context (no database, settings still loading, a scrape off
/// the app host): Rust refuses; nothing is handed to another process (D14).
fn unavailable() -> Response {
    let principal_unavailable = json!({"error": "Request context unavailable. Try again shortly."});
    json_response(StatusCode::SERVICE_UNAVAILABLE, &principal_unavailable)
}

async fn before(
    native: &Native,
    settings: &Settings,
    facts: &Facts,
    principal: &mut Principal,
    extra: &mut Vec<(HeaderName, String)>,
    mut req: Request,
    next: Next,
) -> Result<Response, Failure> {
    let cfg = auth::SessionConfig {
        #[allow(clippy::cast_possible_truncation)] // milliseconds of a configured age
        index_ttl_secs: (settings.session_max_age_ms.max(settings.mobile_session_max_age_ms) / 1000.0) as i64,
    };
    *principal = auth::derive(&native.db, &facts.headers, &cfg).await?;
    let mut unresolved = false;
    let mut denied = false;
    if let Some(user) = &principal.user {
        let resolved = workspace::resolve(
            &native.db,
            &user.id,
            &facts.headers,
            &facts.method,
            &facts.path,
            facts.query.as_deref(),
        )
        .await;
        match resolved {
            Ok(workspace::Resolved::Use(ws)) => principal.workspace = ws,
            Ok(workspace::Resolved::Denied) => denied = true,
            Err(err) => {
                tracing::error!(%err, user_id = user.id, "Workspace resolution failed; refusing the request");
                unresolved = true;
            }
        }
    }
    if let Some(off) = guards::module_off(&facts.path, &settings.modules_enabled) {
        return Ok(refusal(off));
    }
    if unresolved {
        return Ok(refusal((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "Workspace unavailable. Try again shortly." }),
        )));
    }
    if let Some(limited) = rate_limit(native, settings, facts, principal, extra).await? {
        return Ok(refusal(limited));
    }
    // The configured Teams adapter authenticates Bot Framework requests
    // with its own issuer, audience, signature, and service URL checks.
    let teams_callback = facts.method == Method::POST
        && facts.path == "/api/channels/teams/webhook"
        && crate::routes::channels::accepts_teams_callback(&facts.headers);
    if !teams_callback
        && let Some(refused) = guards::auth_guard(&facts.method, &facts.path, principal)
    {
        return Ok(refusal(refused));
    }
    if denied && (facts.path.starts_with("/api/") || facts.path.starts_with("/v1/")) {
        let mut body = json!({ "error": "Workspace not found", "code": "workspace_denied" });
        // Its owner deleted it: what is kept elsewhere for it goes too.
        if let (Some(user), Some(ws)) = (
            &principal.user,
            client_ip::header(&facts.headers, "x-octipus-workspace"),
        ) && let Some(state) =
            crate::routes::workspace_deletion::denied(&native.db, &user.id, &ws).await?
        {
            body["deletion"] = state.into();
        }
        return Ok(refusal((StatusCode::NOT_FOUND, body)));
    }
    let addr = client_ip::parse_trusted(&settings.trusted_proxies)
        .ok()
        .and_then(|list| client_ip::client_ip(&facts.headers, facts.peer, &list));
    req.extensions_mut().insert(ClientAddr(addr));
    crate::hosted_relay::strip_replay(req.headers_mut());
    req.extensions_mut().insert(principal.clone());
    Ok(next.run(req).await)
}

/// `String(n)` for the integral and simple decimal values the limits hold.
fn js_num(n: f64) -> String {
    #[allow(clippy::cast_possible_truncation)]
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// A JS number as `JSON.stringify` writes it (integral values without `.0`).
fn js_json_num(n: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)]
    if n.fract() == 0.0 && n.abs() < 9e15 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// `RateLimiter.check`: `(allowed, remaining, retry_after)`.
pub(crate) async fn check(
    db: &PgPool,
    key: &str,
    limit: f64,
    window: i64,
) -> Result<(bool, f64, i64), Failure> {
    let key = format!("ratecount:{key}");
    let count = kv::increment(db, &key, 1).await?;
    if count == 1 {
        kv::expire(db, &key, window).await?;
    }
    #[allow(clippy::cast_precision_loss)]
    let count = count as f64;
    if count <= limit {
        return Ok((true, limit - count, 0));
    }
    let mut ttl = kv::ttl(db, &key).await?;
    if ttl == -1 {
        tracing::warn!(
            key,
            "Rate-limit counter had no expiry; restarting its window"
        );
        kv::expire(db, &key, window).await?;
        ttl = window;
    }
    Ok((false, 0.0, ttl.max(1)))
}

const TOO_MANY: &str = "Too many requests. Please try again later.";

/// The extra per-address limits of the links a stranger holds: a public
/// form, and a guest link, whose page reads every few seconds and whose
/// guest writes far less often. `Some(retry)` when one is spent.
async fn link_limit(
    db: &sqlx::PgPool,
    facts: &Facts,
    ip: impl Fn() -> Result<String, Failure>,
) -> Result<Option<i64>, Failure> {
    let path = facts.path.as_str();
    let mut limits: Vec<(&str, f64)> = Vec::new();
    if path.starts_with("/api/forms/") {
        limits.push(("form", 30.0));
    }
    if path.starts_with(crate::routes::guest_links::PATH) {
        limits.push(("guest", 60.0));
        if facts.method == axum::http::Method::POST {
            limits.push(("guest-post", 10.0));
        }
    }
    for (bucket, limit) in limits {
        let (ok, _, retry) = check(db, &format!("{bucket}:ip:{}", ip()?), limit, 60).await?;
        if !ok {
            return Ok(Some(retry));
        }
    }
    Ok(None)
}

/// The rate-limit before-hook (src/api/middleware/rate-limit.ts).
async fn rate_limit(
    native: &Native,
    settings: &Settings,
    facts: &Facts,
    principal: &Principal,
    extra: &mut Vec<(HeaderName, String)>,
) -> Result<Option<guards::Refusal>, Failure> {
    let path = facts.path.as_str();
    let db = &native.db;
    let ip = || -> Result<String, Failure> {
        let list = client_ip::parse_trusted(&settings.trusted_proxies)
            .map_err(|e| Failure::internal(e.to_string()))?;
        Ok(client_ip::client_ip(&facts.headers, facts.peer, &list)
            .unwrap_or_else(|| "unknown".to_owned()))
    };
    let limited = |retry: i64, extra: &mut Vec<(HeaderName, String)>| {
        extra.push((header::RETRY_AFTER, retry.to_string()));
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": TOO_MANY, "retryAfter": retry }),
        )
    };
    let limit_name = HeaderName::from_static("x-ratelimit-limit");
    let remaining_name = HeaderName::from_static("x-ratelimit-remaining");

    if guards::is_credential_attempt(path) {
        let (ok, remaining, retry) = check(db, &format!("auth:ip:{}", ip()?), 20.0, 60).await?;
        extra.push((limit_name, "20".into()));
        extra.push((remaining_name, js_num(remaining)));
        return Ok((!ok).then(|| limited(retry, extra)));
    }
    if let Some(retry) = link_limit(db, facts, ip).await? {
        return Ok(Some(limited(retry, extra)));
    }
    if !path.starts_with("/api/")
        || path.starts_with("/api/health")
        || path.starts_with("/api/metrics")
    {
        return Ok(None);
    }
    if native.baseline_ip_limit > 0.0 {
        let (ok, _, retry) = check(
            db,
            &format!("api:ip:{}", ip()?),
            native.baseline_ip_limit,
            60,
        )
        .await?;
        if !ok {
            let path = octipus_core::telemetry::redact_path(path);
            tracing::warn!(path, retry, "Baseline per-IP API rate limit exceeded");
            return Ok(Some(limited(retry, extra)));
        }
    }
    let Some(user) = &principal.user else {
        return Ok(None);
    };
    // A failed quota lookup allows the request (Node: logged at debug).
    let Some(max) = user_cap(native, settings, &user.id).await else {
        return Ok(None);
    };
    if !max.is_finite() || max <= 0.0 {
        return Ok(None);
    }
    let (ok, remaining, retry) = match check(db, &format!("user:rl:{}", user.id), max, 60).await {
        Ok(r) => r,
        Err(err) => {
            tracing::debug!(%err, "Per-user rate-limit lookup failed; allowing request");
            return Ok(None);
        }
    };
    extra.push((limit_name, js_num(max)));
    extra.push((remaining_name, js_num(remaining)));
    if ok {
        return Ok(None);
    }
    extra.push((header::RETRY_AFTER, retry.to_string()));
    let max_s = js_num(max);
    Ok(Some((
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "error": format!("API request quota reached ({max_s} requests per minute). Retry in {retry} seconds. An admin can change your per-user limit in Settings → System → Administration → Quotas & budgets (/admin/quotas), or the installation default api.rateLimitMax in Settings → System → Advanced configuration → API."),
            "retryAfter": retry,
            "quota": { "kind": "apiCallsPerMinute", "max": js_json_num(max) },
        }),
    )))
}

/// `getEffectiveQuota(userId).maxApiCallsPerMinute`, through the cache;
/// `None` when the lookup failed.
async fn user_cap(native: &Native, settings: &Settings, user_id: &str) -> Option<f64> {
    if let Some(max) = native.quotas.get(user_id, Instant::now()) {
        return Some(max);
    }
    let quota: Result<Option<Option<i32>>, sqlx::Error> = sqlx::query_scalar(
        "SELECT max_api_calls_per_minute FROM user_quotas WHERE user_id = $1::uuid LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&native.db)
    .await;
    match quota {
        Ok(row) => {
            let max = row.flatten().map_or(settings.rate_limit_max, f64::from);
            native.quotas.remember(user_id, max, Instant::now());
            Some(max)
        }
        Err(err) => {
            tracing::debug!(%err, "Per-user rate-limit lookup failed; allowing request");
            None
        }
    }
}

fn after(
    native: &Native,
    settings: &Settings,
    facts: &Facts,
    principal: Principal,
    extra: Vec<(HeaderName, String)>,
    started: Instant,
    res: Response,
) -> Response {
    let res = after_headers(settings, facts, extra, res);
    if settings.audit_shadow && audit::should_audit(&facts.method, &facts.path) {
        let status = res
            .extensions()
            .get::<ExplicitStatus>()
            .map_or(200, |s| s.0.as_u16());
        let ip = client_ip::parse_trusted(&settings.trusted_proxies)
            .ok()
            .and_then(|list| client_ip::client_ip(&facts.headers, facts.peer, &list));
        audit::record(
            &native.db,
            audit::Entry {
                principal,
                method: facts.method.clone(),
                path: facts.path.clone(),
                status,
                duration_ms: started.elapsed().as_millis(),
                ip,
                user_agent: client_ip::header(&facts.headers, "user-agent"),
            },
        );
    }
    res
}

/// The header after-hooks: the step's `extra`, CORS, security headers.
fn after_headers(
    settings: &Settings,
    facts: &Facts,
    extra: Vec<(HeaderName, String)>,
    mut res: Response,
) -> Response {
    let origin = client_ip::header(&facts.headers, "origin");
    let headers = res.headers_mut();
    for (name, value) in extra.into_iter().chain(guards::cors_headers(
        &settings.cors_origins,
        origin.as_deref(),
    )) {
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    }
    guards::security_headers(&facts.path, headers);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_num_formats_like_string_of_number() {
        assert_eq!(js_num(600.0), "600");
        assert_eq!(js_num(0.0), "0");
        assert_eq!(js_num(1.5), "1.5");
    }

    #[tokio::test]
    async fn baseline_limit_follows_number_semantics() {
        let env = |v: Option<&str>| -> Env {
            v.map(|v| ("API_RATE_LIMIT_PER_MINUTE".to_owned(), v.to_owned()))
                .into_iter()
                .collect()
        };
        let lazy = || sqlx::PgPool::connect_lazy("postgres://x@127.0.0.1:1/x").unwrap();
        assert!((Native::new(lazy(), env(None)).baseline_ip_limit - 600.0).abs() < f64::EPSILON);
        assert!(Native::new(lazy(), env(Some(""))).baseline_ip_limit.abs() < f64::EPSILON);
        assert!(
            (Native::new(lazy(), env(Some("-1"))).baseline_ip_limit - 600.0).abs() < f64::EPSILON
        );
        assert!(
            (Native::new(lazy(), env(Some("abc"))).baseline_ip_limit - 600.0).abs() < f64::EPSILON
        );
        // `Number.isFinite(raw) && raw >= 0`: Infinity is refused, hex is a number.
        for (raw, want) in [
            ("Infinity", 600.0),
            ("1e999", 600.0),
            ("0x10", 16.0),
            ("0b11", 3.0),
        ] {
            let got = Native::new(lazy(), env(Some(raw))).baseline_ip_limit;
            assert!((got - want).abs() < f64::EPSILON, "{raw}: {got}");
        }
    }

    #[test]
    fn quota_cache_keeps_a_cap_for_node_ttl_and_clears_on_demand() {
        let cache = QuotaCache::default();
        let t0 = Instant::now();
        assert_eq!(cache.get("u", t0), None);
        cache.remember("u", 7.0, t0);
        assert_eq!(cache.get("u", t0 + Duration::from_millis(9_999)), Some(7.0));
        assert_eq!(cache.get("u", t0 + QUOTA_TTL), None);
        cache.remember("u", f64::INFINITY, t0);
        assert_eq!(cache.get("u", t0), Some(f64::INFINITY));
        cache.clear();
        assert_eq!(cache.get("u", t0), None);

        // Past CACHE_MAX: expired entries go first, then everything.
        for i in 0..QUOTA_CACHE_MAX {
            cache.remember(&i.to_string(), 1.0, t0);
        }
        let later = t0 + QUOTA_TTL;
        cache.remember("fresh", 2.0, later);
        assert_eq!(cache.get("fresh", later), Some(2.0));
        assert_eq!(cache.0.lock().unwrap().len(), 1);
        for i in 0..QUOTA_CACHE_MAX - 1 {
            cache.remember(&i.to_string(), 1.0, later);
        }
        cache.remember("full", 3.0, later);
        assert_eq!(cache.0.lock().unwrap().len(), 1);
        assert_eq!(cache.get("full", later), Some(3.0));
    }

    #[test]
    fn failures_answer_like_node_and_leave_the_audit_status_unset() {
        let res = Failure::Validation("query".into()).into_response();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(res.extensions().get::<ExplicitStatus>().is_none());
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            "application/json;charset=utf-8"
        );
        let res = Reply::status(StatusCode::UNAUTHORIZED, json!({})).into_response();
        assert_eq!(
            res.extensions().get::<ExplicitStatus>().map(|s| s.0),
            Some(StatusCode::UNAUTHORIZED)
        );
    }

    #[test]
    fn quota_reads_do_not_extend_ttl_or_mix_users_and_clear_drops_all_caps() {
        let cache = QuotaCache::default();
        let start = Instant::now();
        let staggered = start + Duration::from_secs(3);
        cache.remember("alice", 7.0, start);
        cache.remember("bob", 11.0, staggered);
        assert_eq!(
            cache.get(
                "alice",
                start + QUOTA_TTL.checked_sub(Duration::from_nanos(1)).unwrap(),
            ),
            Some(7.0)
        );
        assert_eq!(cache.get("alice", start + QUOTA_TTL), None);
        assert_eq!(cache.get("bob", start + QUOTA_TTL), Some(11.0));
        // Refill starts a new window only for this user. NaN is an unlimited cap.
        cache.remember("alice", f64::NAN, start + QUOTA_TTL);
        assert!(cache.get("alice", staggered + QUOTA_TTL).unwrap().is_nan());
        assert_eq!(cache.get("bob", staggered + QUOTA_TTL), None);
        cache.remember("bob", 0.0, staggered + QUOTA_TTL);
        cache.clear();
        assert_eq!(cache.get("alice", staggered + QUOTA_TTL), None);
        assert_eq!(cache.get("bob", staggered + QUOTA_TTL), None);
    }
}
