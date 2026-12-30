//! The optional hosted relay (docs/RELAY.md): instances enroll with an invite,
//! then long-poll their own queue. Later phases (Telegram, push, ingress) add
//! a module each that merges its routes in [`router`] and feeds [`enqueue`].
//!
//! Message bodies are never logged: only instance ids, kinds and counts.

pub mod ingress;
pub mod slack;
pub mod telegram;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use sqlx::postgres::{PgListener, PgPoolOptions};
use tokio::sync::broadcast::{self, error::RecvError};

pub mod push;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

/// Telegram rows an instance may have waiting; `limits.telegram_depth`
/// overrides it. Kinds other than telegram, slack and ingress (link, unlink, the
/// relay's own) are never refused for depth: they are few and must not be lost.
pub const DEFAULT_TELEGRAM_DEPTH: i64 = 900;
/// Slack rows an instance may have waiting; `limits.slack_depth` overrides it.
pub const DEFAULT_SLACK_DEPTH: i64 = 900;
/// Ingress rows an instance may have waiting; `limits.ingress_depth`
/// overrides it. Past it, webhook senders get 429.
pub const DEFAULT_INGRESS_DEPTH: i64 = 500;
/// Bytes of ingress rows an instance may have waiting.
pub const MAX_INGRESS_BYTES: i64 = 32 * 1024 * 1024;
/// Bytes of row bodies in one poll answer (at least one row).
pub const MAX_POLL_BYTES: i64 = 4 * 1024 * 1024;
/// Longest hold of `GET /v1/poll`, below Cloudflare's 100 s.
pub const MAX_WAIT_SECS: u64 = 25;
const BATCH: i64 = 100;
/// Request bodies; a module with larger uploads sets its own limit.
pub const MAX_BODY: usize = 2 * 1024 * 1024;
const CHANNEL: &str = "relay_queue";

/// Shared state of every route.
#[derive(Clone)]
pub struct Relay {
    pub db: PgPool,
    /// `RELAY_PUBLIC_URL`, for links later phases hand out.
    pub public_url: String,
    /// FCM sender; `None` answers `/v1/push` with 404.
    pub push: Option<Arc<push::Push>>,
    /// The shared Telegram bot, when `TELEGRAM_BOT_TOKEN` is set.
    pub telegram: Option<Arc<telegram::Bot>>,
    /// The shared Slack app, when its `SLACK_*` settings are set.
    pub slack: Option<Arc<slack::App>>,
    /// `RELAY_BEHIND_CLOUDFLARE=1`: `CF-Connecting-IP` names the sender.
    pub behind_cloudflare: bool,
    /// Ingress limits and waiting senders.
    ingress: Arc<ingress::Shared>,
    /// Instance ids from `LISTEN relay_queue`; an empty id wakes every poll.
    wake: broadcast::Sender<String>,
}

impl Relay {
    /// Connects and applies the embedded migrations.
    ///
    /// # Errors
    /// The connection or a migration failed.
    pub async fn connect(database_url: &str, public_url: String) -> anyhow::Result<Self> {
        let db = PgPoolOptions::new()
            .max_connections(20)
            .connect(database_url)
            .await?;
        MIGRATOR.run(&db).await?;
        Ok(Self::new(db, public_url))
    }

    #[must_use]
    pub fn new(db: PgPool, public_url: String) -> Self {
        let (wake, _) = broadcast::channel(256);
        Self {
            db,
            public_url,
            push: None,
            telegram: None,
            slack: None,
            behind_cloudflare: false,
            ingress: Arc::default(),
            wake,
        }
    }

    /// Turns on the shared Telegram bot; `api_base` is
    /// `https://api.telegram.org` outside tests.
    #[must_use]
    pub fn with_telegram(mut self, token: String, api_base: &str) -> Self {
        self.telegram = Some(Arc::new(telegram::Bot::new(token, api_base)));
        self
    }

    /// Turns on the shared Slack app.
    #[must_use]
    pub fn with_slack(mut self, app: slack::App) -> Self {
        self.slack = Some(Arc::new(app));
        self
    }
}

/// Errors as HTTP answers (`{"error": "..."}`).
#[derive(Debug)]
pub enum Error {
    Unauthorized,
    Forbidden(&'static str),
    NotFound(&'static str),
    TooMany(&'static str),
    Conflict(&'static str),
    BadRequest(&'static str),
    Internal(String),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Self::Internal(e.to_string())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("missing or unknown token"),
            Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::TooMany(m)
            | Self::Conflict(m)
            | Self::BadRequest(m) => f.write_str(m),
            Self::Internal(m) => write!(f, "internal error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::TooMany(_) => StatusCode::TOO_MANY_REQUESTS,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Internal(e) => {
                tracing::error!(error = %e, "request failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": "internal error"})),
                )
                    .into_response();
            }
        };
        (status, Json(json!({"error": self.to_string()}))).into_response()
    }
}

/// `bytes` random bytes, base64url without padding.
///
/// # Errors
/// The system random source failed.
pub fn random_code(bytes: usize) -> Result<String, Error> {
    let mut b = vec![0u8; bytes];
    getrandom::fill(&mut b).map_err(|e| Error::Internal(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

/// What is stored for a token or code: its SHA-256.
#[must_use]
pub fn hash(code: &str) -> Vec<u8> {
    Sha256::digest(code.trim().as_bytes()).to_vec()
}

/// The authenticated caller, in the request's extensions.
#[derive(Clone, Debug)]
pub struct Instance {
    pub id: String,
}

/// The enabled instance a bearer token belongs to.
///
/// # Errors
/// [`Error::Unauthorized`] for an unknown token, [`Error::Forbidden`] for a
/// disabled instance.
pub async fn instance_for_token(db: &PgPool, token: &str) -> Result<Instance, Error> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT id::text, disabled_at IS NOT NULL FROM instances WHERE token_hash = $1",
    )
    .bind(hash(token))
    .fetch_optional(db)
    .await?;
    match row {
        None => Err(Error::Unauthorized),
        Some((_, true)) => Err(Error::Forbidden("instance disabled")),
        Some((id, false)) => Ok(Instance { id }),
    }
}

pub(crate) async fn auth(
    State(relay): State<Relay>,
    mut req: Request,
    next: Next,
) -> Result<Response, Error> {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(Error::Unauthorized)?;
    let instance = instance_for_token(&relay.db, token).await?;
    req.extensions_mut().insert(instance);
    Ok(next.run(req).await)
}

/// Every route. Later phases merge theirs here.
pub fn router(relay: Relay) -> Router {
    let tg = telegram::router(&relay);
    let slack = slack::router(&relay);
    let ingress = ingress::router(&relay);
    let authed = Router::new()
        .route("/v1/me", get(me).delete(leave))
        .route("/v1/poll", get(poll))
        .route("/v1/push", post(push::send))
        .route_layer(middleware::from_fn_with_state(relay.clone(), auth));
    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/enroll", post(enroll))
        .merge(authed)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(relay)
        .merge(ingress);
    [tg, slack].into_iter().flatten().fold(app, Router::merge)
}

/// Serves until `shutdown` resolves, with the queue listener and sweeper.
///
/// # Errors
/// The listener failed.
pub async fn serve(
    relay: Relay,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    tokio::spawn(listen(relay.clone()));
    tokio::spawn(sweep(relay.db.clone()));
    tokio::spawn({
        let ingress = relay.ingress.clone();
        async move {
            let mut tick = tokio::time::interval(Duration::from_mins(1));
            loop {
                tick.tick().await;
                ingress.prune();
            }
        }
    });
    if let Some(bot) = relay.telegram.clone() {
        tokio::spawn(telegram::run(relay.clone(), bot));
    }
    // The peer address is the ingress client's address without Cloudflare.
    let app = router(relay).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}

/// Forwards `NOTIFY relay_queue` to the waiting polls, reconnecting forever.
async fn listen(relay: Relay) {
    loop {
        match PgListener::connect_with(&relay.db).await {
            Ok(mut l) => match l.listen(CHANNEL).await {
                Ok(()) => {
                    // Anything queued while not listening: every poll looks again.
                    let _ = relay.wake.send(String::new());
                    loop {
                        match l.recv().await {
                            Ok(n) => {
                                let _ = relay.wake.send(n.payload().to_owned());
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "queue listener lost");
                                break;
                            }
                        }
                    }
                }
                Err(e) => tracing::warn!(error = %e, "LISTEN failed"),
            },
            Err(e) => tracing::warn!(error = %e, "queue listener cannot connect"),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Deletes queue rows nobody fetched within 24 hours (ingress rows, which
/// may carry webhook secrets, within an hour), ingress replies nobody took
/// within an hour, Slack event ids older than an hour and expired link tokens.
async fn sweep(db: PgPool) {
    let mut tick = tokio::time::interval(Duration::from_mins(10));
    loop {
        tick.tick().await;
        if let Err(e) = sqlx::query("DELETE FROM pending_links WHERE expires_at < now()")
            .execute(&db)
            .await
        {
            tracing::warn!(error = %e, "link sweep failed");
        }
        if let Err(e) =
            sqlx::query("DELETE FROM slack_seen WHERE seen_at < now() - interval '1 hour'")
                .execute(&db)
                .await
        {
            tracing::warn!(error = %e, "slack event sweep failed");
        }
        if let Err(e) =
            sqlx::query("DELETE FROM replies WHERE created_at < now() - interval '1 hour'")
                .execute(&db)
                .await
        {
            tracing::warn!(error = %e, "reply sweep failed");
        }
        match sqlx::query(
            "DELETE FROM queue WHERE created_at < now() - interval '24 hours'
                OR (kind = 'ingress' AND created_at < now() - interval '1 hour')",
        )
        .execute(&db)
        .await
        {
            Ok(r) if r.rows_affected() > 0 => {
                tracing::info!(rows = r.rows_affected(), "swept expired queue rows");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "queue sweep failed"),
        }
    }
}

/// Appends raw bytes (a forwarded webhook, an upload) to an instance's
/// queue; the poll hands them out as `body_b64`, byte for byte.
///
/// # Errors
/// [`Error::NotFound`] unknown instance, [`Error::Forbidden`] disabled,
/// [`Error::TooMany`] queue full.
pub async fn enqueue(
    db: &PgPool,
    instance_id: &str,
    kind: &str,
    body: &[u8],
) -> Result<i64, Error> {
    Ok(insert(db, instance_id, kind, body, false).await?.0)
}

/// [`enqueue`] of a JSON value the relay built; the poll hands it out as `body`.
///
/// # Errors
/// As [`enqueue`].
pub async fn enqueue_json(
    db: &PgPool,
    instance_id: &str,
    kind: &str,
    body: &Value,
) -> Result<i64, Error> {
    Ok(
        insert(db, instance_id, kind, body.to_string().as_bytes(), true)
            .await?
            .0,
    )
}

/// Returns the row's seq and id. The instance row stays locked until commit, so the
/// depth check is exact and an instance's rows commit in seq order (a poll's
/// `after` can never acknowledge a row that commits later).
pub(crate) async fn insert(
    db: &PgPool,
    instance_id: &str,
    kind: &str,
    body: &[u8],
    is_json: bool,
) -> Result<(i64, i64), Error> {
    let capped = match kind {
        "telegram" => Some(("telegram_depth", DEFAULT_TELEGRAM_DEPTH)),
        "ingress" => Some(("ingress_depth", DEFAULT_INGRESS_DEPTH)),
        "slack" => Some(("slack_depth", DEFAULT_SLACK_DEPTH)),
        _ => None,
    };
    let (limit_key, default) = capped.unwrap_or_default();
    let mut tx = db.begin().await?;
    let state: Option<(bool, i64)> = sqlx::query_as(
        "SELECT disabled_at IS NOT NULL, COALESCE((limits->>$3)::bigint, $2)
         FROM instances WHERE id = $1::uuid FOR UPDATE",
    )
    .bind(instance_id)
    .bind(default)
    .bind(limit_key)
    .fetch_optional(&mut *tx)
    .await?;
    let max = match state {
        None => return Err(Error::NotFound("unknown instance")),
        Some((true, _)) => return Err(Error::Forbidden("instance disabled")),
        Some((false, max)) => max,
    };
    // ponytail: count per insert, fine at ≤ 1000 rows per instance on the
    // (instance_id, seq) index; keep a counter column if limits grow large.
    if capped.is_some() {
        let (queued, bytes): (i64, i64) = sqlx::query_as(
            "SELECT count(*), COALESCE(sum(octet_length(body)), 0)::bigint
             FROM queue WHERE instance_id = $1::uuid AND kind = $2",
        )
        .bind(instance_id)
        .bind(kind)
        .fetch_one(&mut *tx)
        .await?;
        let too_big = kind == "ingress"
            && bytes.saturating_add(i64::try_from(body.len()).unwrap_or(i64::MAX))
                > MAX_INGRESS_BYTES;
        if queued >= max || too_big {
            tracing::warn!(instance_id, kind, "queue full");
            return Err(Error::TooMany("queue full"));
        }
    }
    let seq: i64 = sqlx::query_scalar(
        "UPDATE instances SET next_seq = next_seq + 1 WHERE id = $1::uuid RETURNING next_seq",
    )
    .bind(instance_id)
    .fetch_one(&mut *tx)
    .await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO queue (instance_id, seq, kind, body, is_json)
         VALUES ($1::uuid, $2, $3, $4, $5) RETURNING id",
    )
    .bind(instance_id)
    .bind(seq)
    .bind(kind)
    .bind(body)
    .bind(is_json)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((seq, id))
}

/// Removes an instance with its routes, links, queue and replies; `false`
/// when there is none.
///
/// # Errors
/// The database error (an id that is no UUID included).
pub async fn delete_instance(db: &PgPool, id: &str) -> Result<bool, Error> {
    let n = sqlx::query("DELETE FROM instances WHERE id = $1::uuid")
        .bind(id)
        .execute(db)
        .await?
        .rows_affected();
    if n > 0 {
        tracing::info!(instance_id = id, "instance removed");
    }
    Ok(n > 0)
}

#[derive(Deserialize)]
struct EnrollBody {
    invite: String,
    name: String,
}

// ponytail: no rate limit on enroll; codes are 128-bit random and Cloudflare
// rate-limits in front. Add a per-IP limit when the relay leaves Cloudflare.
async fn enroll(
    State(relay): State<Relay>,
    Json(b): Json<EnrollBody>,
) -> Result<Json<Value>, Error> {
    let name = b.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(Error::BadRequest("name: 1 to 100 characters"));
    }
    let token = random_code(32)?;
    let code = hash(&b.invite);
    let mut tx = relay.db.begin().await?;
    // The row lock makes the invite single use under concurrent enrolls.
    let spent = sqlx::query(
        "UPDATE invites SET used_at = now()
         WHERE code_hash = $1 AND used_at IS NULL AND expires_at > now()",
    )
    .bind(&code)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if spent == 0 {
        return Err(Error::Forbidden("invite unknown, used or expired"));
    }
    let id: String = sqlx::query_scalar(
        "INSERT INTO instances (name, token_hash) VALUES ($1, $2) RETURNING id::text",
    )
    .bind(name)
    .bind(hash(&token))
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("UPDATE invites SET used_by_instance = $2::uuid WHERE code_hash = $1")
        .bind(&code)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(instance_id = %id, "instance enrolled");
    Ok(Json(json!({"instance_id": id, "token": token})))
}

async fn me(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
) -> Result<Json<Value>, Error> {
    let (name, created, last, queued): (String, String, Option<String>, i64) = sqlx::query_as(
        "SELECT name, to_json(created_at)#>>'{}', to_json(last_poll_at)#>>'{}',
                (SELECT count(*) FROM queue q WHERE q.instance_id = i.id)
         FROM instances i WHERE id = $1::uuid",
    )
    .bind(&i.id)
    .fetch_one(&relay.db)
    .await?;
    Ok(Json(json!({
        "instance_id": i.id, "name": name, "created_at": created,
        "last_poll_at": last, "queued": queued, "push": relay.push.is_some(),
    })))
}

/// Removes the instance with its routes, links, queue and replies.
async fn leave(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
) -> Result<StatusCode, Error> {
    delete_instance(&relay.db, &i.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct PollQuery {
    /// Last seq the instance processed: it and everything before is deleted.
    after: Option<i64>,
    /// Seconds to hold an empty answer, at most [`MAX_WAIT_SECS`].
    timeout: Option<u64>,
}

/// One row: `body` for JSON the relay built, else `body_b64` (standard base64).
fn row_json((seq, kind, body, is_json): Row) -> Value {
    match is_json
        .then(|| serde_json::from_slice::<Value>(&body).ok())
        .flatten()
    {
        Some(v) => json!({"seq": seq, "kind": kind, "body": v}),
        None => json!({"seq": seq, "kind": kind, "body_b64": STANDARD.encode(body)}),
    }
}

async fn poll(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    Query(q): Query<PollQuery>,
) -> Result<Json<Value>, Error> {
    let after = q.after.unwrap_or(0);
    let wait = Duration::from_secs(q.timeout.unwrap_or(MAX_WAIT_SECS).min(MAX_WAIT_SECS));
    let rows = rows_after(&relay, &i.id, after, false, wait).await?;
    let rows: Vec<Value> = rows.into_iter().map(row_json).collect();
    Ok(Json(json!({"rows": rows})))
}

/// A queue row: seq, kind, body, `is_json`.
pub(crate) type Row = (i64, String, Vec<u8>, bool);

/// Acknowledges up to `after` and returns the rows past it, holding an empty
/// answer up to `wait`.
///
/// Two consumers share an instance's queue: `/v1/poll` (`telegram = false`)
/// never sees, acknowledges or waits behind `telegram` rows, and the Bot API
/// emulation's `getUpdates` (`telegram = true`) sees and acknowledges only
/// those. Both cursors walk the same seq, each skipping the other's rows.
pub(crate) async fn rows_after(
    relay: &Relay,
    id: &str,
    after: i64,
    telegram: bool,
    wait: Duration,
) -> Result<Vec<Row>, Error> {
    // Subscribed before the first look, so a row queued in between wakes us.
    let mut wake = relay.wake.subscribe();
    let last: i64 = sqlx::query_scalar(
        "UPDATE instances SET last_poll_at = now() WHERE id = $1::uuid RETURNING next_seq",
    )
    .bind(id)
    .fetch_one(&relay.db)
    .await?;
    // A cursor from before a restore of the relay's database would delete
    // rows the instance never saw.
    if after > last {
        return Err(Error::Conflict(
            "cursor ahead of the relay: poll again with after=0",
        ));
    }
    if after > 0 {
        sqlx::query(
            "DELETE FROM queue WHERE instance_id = $1::uuid AND seq <= $2 AND (kind = 'telegram') = $3",
        )
        .bind(id)
        .bind(after)
        .bind(telegram)
        .execute(&relay.db)
        .await?;
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        // At most BATCH rows and MAX_POLL_BYTES of bodies, at least one row.
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT seq, kind, body, is_json FROM (
                 SELECT seq, kind, body, is_json,
                        sum(octet_length(body)) OVER (ORDER BY seq) AS total,
                        row_number() OVER (ORDER BY seq) AS n
                 FROM queue
                 WHERE instance_id = $1::uuid AND seq > $2 AND (kind = 'telegram') = $4
                 ORDER BY seq LIMIT $3
             ) q WHERE total <= $5 OR n = 1 ORDER BY seq",
        )
        .bind(id)
        .bind(after)
        .bind(BATCH)
        .bind(telegram)
        .bind(MAX_POLL_BYTES)
        .fetch_all(&relay.db)
        .await?;
        if !rows.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(rows);
        }
        let _ = tokio::time::timeout_at(deadline, async {
            loop {
                match wake.recv().await {
                    Ok(w) if w.is_empty() || w == id => return,
                    Err(RecvError::Lagged(_)) => return,
                    Ok(_) => {}
                    Err(RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        })
        .await;
    }
}

/// Stores a new invite valid for `expires` and returns its code (shown once).
///
/// # Errors
/// The database error.
pub async fn create_invite(db: &PgPool, expires: Duration, by: &str) -> Result<String, Error> {
    let code = random_code(16)?;
    sqlx::query(
        "INSERT INTO invites (code_hash, created_by, expires_at)
         VALUES ($1, $2, now() + make_interval(secs => $3))",
    )
    .bind(hash(&code))
    .bind(by)
    .bind(expires.as_secs_f64())
    .execute(db)
    .await?;
    Ok(code)
}

/// Disables or enables an instance; `false` when there is no such instance.
///
/// # Errors
/// The database error (an id that is no UUID included).
pub async fn set_disabled(db: &PgPool, id: &str, disabled: bool) -> Result<bool, Error> {
    let n = sqlx::query(
        "UPDATE instances SET disabled_at = CASE WHEN $2 THEN COALESCE(disabled_at, now()) END
         WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(disabled)
    .execute(db)
    .await?
    .rows_affected();
    if n > 0 {
        tracing::info!(instance_id = id, disabled, "instance state changed");
    }
    Ok(n > 0)
}

/// Every instance, one tab-separated line each: id, name, created,
/// last poll, disabled, queued.
///
/// # Errors
/// The database error.
pub async fn list(db: &PgPool) -> Result<Vec<String>, Error> {
    let rows: Vec<(String, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT id::text, name, to_char(created_at, 'YYYY-MM-DD HH24:MI'),
                COALESCE(to_char(last_poll_at, 'YYYY-MM-DD HH24:MI:SS'), '-'),
                COALESCE(to_char(disabled_at, 'YYYY-MM-DD HH24:MI'), '-'),
                (SELECT count(*) FROM queue q WHERE q.instance_id = i.id)
         FROM instances i ORDER BY created_at",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, c, p, d, q)| format!("{id}\t{name}\t{c}\t{p}\t{d}\t{q}"))
        .collect())
}
