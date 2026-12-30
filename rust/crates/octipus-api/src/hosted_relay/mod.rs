//! The instance side of the optional hosted relay (docs/RELAY.md): enroll
//! with an invite, long-poll the relay's queue, leave. Not the group-room
//! bridge of `routes/channels/relay.rs`.
//!
//! The token lives in the system vault (`relay_token`); the instance id and
//! the address it enrolled at in `kv_store` (`hosted_relay`), so changing
//! `relay.url` later only affects the next enrollment.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{MethodRouter, get, post};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Native, Principal, Reply};
use crate::routes::{notes::body_object, vault};
use crate::{AppState, NativeRoute};

pub(crate) const DEFAULT_URL: &str = "https://relay.octipus.cc";
const VAULT_NAME: &str = "relay_token";
const KV: &str = "hosted_relay";
/// The last queue id processed, sent as `after` (the relay's acknowledgement).
const KV_AFTER: &str = "hosted_relay:after";
/// `<prefix><link token>` → the user who asked for a Telegram link.
const KV_TG_LINK: &str = "hosted_relay:tg_link:";
/// The relay's link tokens work 15 minutes.
const TG_LINK_TTL_SECS: i64 = 15 * 60;
/// The relay holds a poll up to 25 s.
const POLL_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_BACKOFF: Duration = Duration::from_mins(1);
const MIN_POLL: Duration = Duration::from_millis(250);
/// The relay's public base for this install's webhooks, while `relay.ingress` is on.
const KV_INGRESS: &str = "hosted_relay:ingress_url";
/// A replayed webhook gets this long; the sender waits 10 s at the relay.
const REPLAY_TIMEOUT: Duration = Duration::from_secs(8);
/// Webhooks replayed at once.
const INGRESS_CONCURRENCY: usize = 4;
/// Older webhooks are dropped: their sender got 202 long ago and may have
/// retried already.
const STALE: Duration = Duration::from_mins(15);
/// The relay refuses larger replies.
const MAX_REPLY: usize = 1024 * 1024;
/// The public webhook routes a relay row may replay (`pipeline/guards.rs`),
/// the relay's own allow-list again: it is not trusted to reach other routes
/// over loopback. A prefix without a trailing `/` is exact.
const INGRESS_PATHS: &[&str] = &[
    "/api/webhooks/",
    "/api/hooks/incoming/",
    "/api/voice/webhook/",
    "/api/channels/whatsapp/webhook",
    "/api/channels/teams/webhook",
];

struct Runtime {
    task: Option<tokio::task::AbortHandle>,
    last_ok: Option<String>,
    last_error: Option<String>,
}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    task: None,
    last_ok: None,
    last_error: None,
});

fn runtime() -> MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(PoisonError::into_inner)
}

fn record(result: Result<(), String>) {
    let mut rt = runtime();
    match result {
        Ok(()) => {
            rt.last_ok = Some(chrono::Utc::now().to_rfc3339());
            rt.last_error = None;
        }
        Err(e) => rt.last_error = Some(e),
    }
}

/// The Telegram adapter runs against the relay's shared bot (set at start).
pub(crate) static TELEGRAM_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The Slack adapter runs on the relay's shared app (set at start).
pub(crate) static SLACK_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The chat adapters have started (or were not to start): a `slack` row with
/// no adapter to take it is dropped from then on instead of waiting.
pub(crate) static CHANNELS_STARTED: AtomicBool = AtomicBool::new(false);

/// `(relay token, Bot API base)` for the Telegram adapter when `relay.telegram`
/// is on and the install is enrolled. The caller checks that no own bot
/// token is set: an own bot wins.
pub(crate) async fn telegram(state: &AppState) -> Option<(String, String)> {
    adapter(state, "relay.telegram", "tg").await
}

/// `(relay token, <relay>/slack)` for the Slack adapter when `relay.slack` is
/// on and the install is enrolled; as [`telegram`], own tokens win.
pub(crate) async fn slack(state: &AppState) -> Option<(String, String)> {
    adapter(state, "relay.slack", "slack").await
}

async fn adapter(state: &AppState, key: &str, path: &str) -> Option<(String, String)> {
    if policy_off() {
        return None;
    }
    let native = state.native.as_ref()?;
    if setting(native, key).await != Some(Value::Bool(true)) {
        return None;
    }
    let e = enrollment(native).await.ok().flatten()?;
    Some((e.token, format!("{}/{path}", e.url)))
}

fn policy_off() -> bool {
    crate::policy::current().relay_off
}

/// `{"instanceId", "url"}` of the enrollment, without touching the vault.
async fn enrolled(db: &PgPool) -> Result<Option<Value>, Failure> {
    Ok(octipus_db::kv::get(db, KV)
        .await?
        .and_then(|raw| serde_json::from_str(&raw).ok()))
}

struct Enrollment {
    url: String,
    token: String,
}

/// The enrollment with its token (a vault read, audited: once per task).
async fn enrollment(native: &Native) -> Result<Option<Enrollment>, Failure> {
    let Some(e) = enrolled(&native.db).await? else {
        return Ok(None);
    };
    let keys = native.vault_keys().await?;
    let token = vault::install_secret(&native.db, &keys, VAULT_NAME).await?;
    Ok(token.map(|token| Enrollment {
        url: e["url"].as_str().unwrap_or(DEFAULT_URL).to_owned(),
        token,
    }))
}

/// Starts the poll task unless the policy forbids it or it runs already. It
/// ends by itself when the install is not enrolled.
pub(crate) fn spawn(state: &Arc<AppState>) {
    if policy_off() || state.native.is_none() {
        return;
    }
    let mut rt = runtime();
    if rt.task.as_ref().is_some_and(|t| !t.is_finished()) {
        return;
    }
    rt.task = Some(tokio::spawn(run(Arc::downgrade(state))).abort_handle());
}

pub(crate) fn stop() {
    if let Some(task) = runtime().task.take() {
        task.abort();
    }
}

async fn run(weak: Weak<AppState>) {
    let start = async {
        let state = weak.upgrade()?;
        let native = state.native.as_ref()?;
        let e = enrollment(native).await.ok().flatten()?;
        let after = octipus_db::kv::get(&native.db, KV_AFTER)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0i64);
        Some((e, after))
    };
    let Some((e, mut after)) = start.await else {
        return;
    };
    let http = match client(POLL_TIMEOUT) {
        Ok(c) => c,
        Err(err) => return record(Err(err)),
    };
    tracing::info!(url = %e.url, "hosted relay: polling");
    let mut backoff = Duration::from_secs(1);
    // What the relay was last told about `relay.ingress`; settings changes
    // have no hook here, so each poll round reads the switch.
    let mut ingress_on: Option<bool> = None;
    loop {
        if let Some(state) = weak.upgrade()
            && let Some(native) = state.native.as_ref()
        {
            let want = setting(native, "relay.ingress").await == Some(Value::Bool(true));
            if ingress_on != Some(want) {
                match sync_ingress(&http, &e, &native.db, want).await {
                    Ok(()) => ingress_on = Some(want),
                    Err(err) => {
                        tracing::warn!(error = %err, "hosted relay: ingress not set up");
                        record(Err(err));
                    }
                }
            }
        }
        let started = tokio::time::Instant::now();
        let failure = match poll_once(&http, &e, after).await {
            Ok(Poll::Reset) => {
                // The relay's database was reset or restored: start over.
                tracing::warn!(
                    after,
                    "hosted relay: cursor ahead of the relay, starting from 0"
                );
                after = 0;
                if let Some(state) = weak.upgrade()
                    && let Ok(db) = state.db()
                {
                    let _ = octipus_db::kv::delete(db, KV_AFTER).await;
                }
                None
            }
            Ok(Poll::Rows(rows)) => {
                record(Ok(()));
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let last = after;
                let stuck = handle(&state, &e, &http, &rows, &mut after).await;
                if after != last
                    && let Ok(db) = state.db()
                    && let Err(err) = octipus_db::kv::set(db, KV_AFTER, &after.to_string(), 0).await
                {
                    tracing::warn!(%err, "hosted relay: cannot store the poll position");
                }
                if rows.is_empty() {
                    // An empty answer that came at once must not spin.
                    tokio::time::sleep_until(started + MIN_POLL).await;
                }
                stuck.map(|kind| {
                    format!("no handler for relay messages of kind {kind}; they wait at the relay")
                })
            }
            Err(err) => Some(err),
        };
        match failure {
            None => backoff = Duration::from_secs(1),
            Some(err) => {
                tracing::warn!(error = %err, "hosted relay: poll failed");
                record(Err(err));
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
        if weak.strong_count() == 0 {
            return;
        }
    }
}

/// Handles a poll's rows, moving `after` past each one handled; the kind
/// of the row nothing handles, which stops the batch there. Webhooks run up
/// to [`INGRESS_CONCURRENCY`] at a time; every other row in order, after the
/// webhooks queued before it.
async fn handle(
    state: &AppState,
    e: &Enrollment,
    http: &reqwest::Client,
    rows: &[Value],
    after: &mut i64,
) -> Option<String> {
    let live = match state.native.as_ref() {
        Some(native) => setting(native, "relay.ingress").await == Some(Value::Bool(true)),
        None => false,
    };
    let mut webhooks = Vec::new();
    for row in rows {
        if row["kind"] == "ingress" {
            webhooks.push(row);
            continue;
        }
        let done = ingress_batch(state.env(), e, http, &mut webhooks, live).await;
        *after = (*after).max(done.unwrap_or(*after));
        // At-least-once: a row is acknowledged only once handled.
        if !dispatch(state, row).await {
            return Some(row["kind"].as_str().unwrap_or_default().to_owned());
        }
        *after = (*after).max(row["seq"].as_i64().unwrap_or(*after));
    }
    let done = ingress_batch(state.env(), e, http, &mut webhooks, live).await;
    *after = (*after).max(done.unwrap_or(*after));
    None
}

/// No redirects: the token must only ever go to the relay's own address.
fn client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq)]
enum Poll {
    Rows(Vec<Value>),
    /// 409: `after` is past the relay's last seq.
    Reset,
}

/// One `GET /v1/poll`: the rows after `after`, or why not.
async fn poll_once(http: &reqwest::Client, e: &Enrollment, after: i64) -> Result<Poll, String> {
    let res = http
        .get(format!("{}/v1/poll?after={after}", e.url))
        .bearer_auth(&e.token)
        .send()
        .await
        .map_err(|err| format!("relay not reachable: {err}"))?;
    match res.status() {
        StatusCode::UNAUTHORIZED => {
            return Err("the relay does not know this install: leave and enroll again".into());
        }
        StatusCode::FORBIDDEN => return Err("the relay operator disabled this install".into()),
        StatusCode::CONFLICT => return Ok(Poll::Reset),
        s if !s.is_success() => return Err(format!("relay answered {s}")),
        _ => {}
    }
    let body = res.bytes().await.map_err(|err| err.to_string())?;
    let v: Value = serde_json::from_slice(&body).map_err(|_| "relay answer is not JSON")?;
    match v {
        Value::Object(mut m) => match m.remove("rows") {
            Some(Value::Array(rows)) => Ok(Poll::Rows(rows)),
            _ => Err("relay answer has no rows".into()),
        },
        _ => Err("relay answer has no rows".into()),
    }
}

/// One queued row, by kind; `false` when nothing handles it yet, which stops
/// the batch there (the row stays unacknowledged). Handlers are idempotent:
/// delivery is at least once. Never log bodies. `telegram` rows never come
/// here: the Telegram adapter fetches them with `getUpdates`.
async fn dispatch(state: &AppState, row: &Value) -> bool {
    let Ok(db) = state.db() else {
        return false;
    };
    let done = match row["kind"].as_str().unwrap_or_default() {
        "link" => telegram_link(db, &row["body"]).await,
        "unlink" => telegram_unlink(db, &row["body"]).await,
        "slack" => return slack_row(&row["body"]),
        _ => return false,
    };
    done.inspect_err(|err| tracing::warn!(%err, "hosted relay: row not handled"))
        .is_ok()
}

/// A `slack` row: to the adapter on the relay's app. While the chat adapters
/// are still starting it waits (the poll starts first); once they have
/// started without it (`relay.slack` off, an own Slack app, channels off)
/// it is dropped, so it cannot hold up the queue.
fn slack_row(body: &Value) -> bool {
    if crate::routes::channels::slack::relayed_frame(body) {
        return true;
    }
    if !CHANNELS_STARTED.load(Ordering::Acquire) {
        return false;
    }
    tracing::info!("hosted relay: Slack message dropped (Slack through the relay is not running)");
    true
}

/// Asks the relay for this install's public webhook base (or retires it) and
/// keeps it in `kv_store` for the pages that show it.
async fn sync_ingress(
    http: &reqwest::Client,
    e: &Enrollment,
    db: &PgPool,
    on: bool,
) -> Result<(), String> {
    let url = format!("{}/v1/ingress", e.url);
    if !on {
        let res = http
            .delete(url)
            .bearer_auth(&e.token)
            .send()
            .await
            .map_err(|err| format!("relay not reachable: {}", err.without_url()))?;
        if !res.status().is_success() && res.status() != StatusCode::NOT_FOUND {
            return Err(format!(
                "relay answered {} to retiring the webhook address",
                res.status()
            ));
        }
        return octipus_db::kv::delete(db, KV_INGRESS)
            .await
            .map_err(|err| err.to_string());
    }
    let res = http
        .post(url)
        .bearer_auth(&e.token)
        .send()
        .await
        .map_err(|err| format!("relay not reachable: {}", err.without_url()))?;
    if !res.status().is_success() {
        return Err(format!(
            "relay answered {} to the webhook address request",
            res.status()
        ));
    }
    let v: Value = res.json().await.map_err(|_| "relay answer is not JSON")?;
    let public = v["url"].as_str().ok_or("relay answer has no url")?;
    tracing::info!("hosted relay: public webhook address ready");
    octipus_db::kv::set(db, KV_INGRESS, public, 0)
        .await
        .map_err(|err| err.to_string())
}

/// Marks a request as a relay replay; per process, so nobody outside knows it.
fn replay_secret() -> &'static str {
    static SECRET: OnceLock<String> = OnceLock::new();
    SECRET.get_or_init(|| octipus_security::crypto::generate_token::<32>().unwrap_or_default())
}

/// Removes the replay mark, and the `X-Forwarded-For` it vouched for, once
/// the pipeline has taken the client address: no handler, hook record,
/// plugin or prompt sees the secret.
pub(crate) fn strip_replay(headers: &mut HeaderMap) {
    if replayed_sender(headers).is_some() {
        headers.remove("x-forwarded-for");
    }
    headers.remove("x-octipus-relay");
}

/// Marks `headers` as a replay from `ip`, as [`replay`] does.
#[cfg(test)]
pub(crate) fn mark_replay_for_test(headers: &mut HeaderMap, ip: &str) {
    headers.insert("x-octipus-relay", replay_secret().parse().unwrap());
    headers.insert("x-forwarded-for", ip.parse().unwrap());
}

/// The original sender's address of a relay replay, from its
/// `X-Forwarded-For`; `None` for every other request, so the header cannot
/// be spoofed past `security.trustedProxies`.
pub(crate) fn replayed_sender(headers: &HeaderMap) -> Option<String> {
    let secret = replay_secret();
    let mark = headers.get("x-octipus-relay")?.to_str().ok()?;
    if secret.is_empty() || !octipus_security::crypto::secure_compare(mark, secret) {
        return None;
    }
    let ip: std::net::IpAddr = headers
        .get("x-forwarded-for")?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(ip.to_string())
}

/// The relay's path check again, on the raw (still percent-encoded) path:
/// only plain path bytes and `%XX` escapes of printable ASCII other than
/// `.`, `/` and `\` pass, no segment is empty, `.` or `..`, and the path is
/// under [`INGRESS_PATHS`].
fn replayable(path: &str) -> bool {
    let b = path.as_bytes();
    if b.first() != Some(&b'/') {
        return false;
    }
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = |c: u8| char::from(c).to_digit(16);
                let (Some(hi), Some(lo)) = (
                    b.get(i + 1).and_then(|&c| hex(c)),
                    b.get(i + 2).and_then(|&c| hex(c)),
                ) else {
                    return false;
                };
                let c = hi * 16 + lo;
                if !(0x20..0x7f).contains(&c) || matches!(c, 0x2e | 0x2f | 0x5c) {
                    return false;
                }
                i += 3;
                continue;
            }
            c if c.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&c) => {}
            _ => return false,
        }
        i += 1;
    }
    path[1..]
        .split('/')
        .all(|s| !s.is_empty() && s != "." && s != "..")
        && INGRESS_PATHS.iter().any(|p| {
            if p.ends_with('/') {
                path.len() > p.len() && path.starts_with(p)
            } else {
                path == *p
            }
        })
}

/// Headers that do not pass: hop-by-hop and `Set-Cookie` both ways; towards
/// the listener also the address headers this install sets itself.
fn dropped(name: &str, reply: bool) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "set-cookie"
    ) || (!reply
        && matches!(
            name,
            "host" | "cookie" | "x-forwarded-for" | "x-real-ip" | "forwarded" | "x-octipus-relay"
        ))
}

/// Replays the collected `ingress` rows, a few at a time, and returns the
/// highest seq among them. With `relay.ingress` off they are dropped.
async fn ingress_batch(
    env: &octipus_core::config::Env,
    e: &Enrollment,
    http: &reqwest::Client,
    rows: &mut Vec<&Value>,
    live: bool,
) -> Option<i64> {
    use futures_util::StreamExt;
    let last = rows.iter().filter_map(|r| r["seq"].as_i64()).max();
    if live {
        futures_util::stream::iter(rows.drain(..))
            .for_each_concurrent(INGRESS_CONCURRENCY, |row| ingress(env, e, http, row))
            .await;
    } else if !rows.is_empty() {
        tracing::info!(
            count = rows.len(),
            "hosted relay: relay.ingress is off; webhooks dropped"
        );
        rows.clear();
    }
    last
}

/// An `ingress` row: replays the webhook against this install's own
/// listener and posts the answer back to the relay. Never fails the row: a
/// webhook that cannot be replayed answers 4xx/5xx to its sender instead of
/// blocking the queue. Never logs bodies or headers.
async fn ingress(
    env: &octipus_core::config::Env,
    e: &Enrollment,
    http: &reqwest::Client,
    row: &Value,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if now.saturating_sub(row["body"]["queued_at"].as_u64().unwrap_or(0)) > STALE.as_secs() {
        tracing::info!("hosted relay: webhook older than 15 minutes dropped");
        return;
    }
    let (status, headers, body) = replay(env, http, &row["body"]).await;
    let res = http
        .post(format!("{}/v1/ingress/reply", e.url))
        .bearer_auth(&e.token)
        .json(&json!({
            "seq": row["seq"], "status": status, "headers": headers,
            "body_b64": STANDARD.encode(body),
        }))
        .send()
        .await;
    if !res.is_ok_and(|r| r.status().is_success()) {
        tracing::warn!(
            status,
            "hosted relay: webhook answer not delivered to the relay"
        );
    }
}

type Answer = (u16, Vec<(String, String)>, Vec<u8>);

async fn replay(env: &octipus_core::config::Env, http: &reqwest::Client, b: &Value) -> Answer {
    let refuse = |status: u16| (status, Vec::new(), Vec::new());
    let path = b["path"].as_str().unwrap_or_default();
    if !replayable(path) {
        return refuse(404);
    }
    let (Ok(method), Ok(body)) = (
        Method::from_bytes(b["method"].as_str().unwrap_or_default().as_bytes()),
        STANDARD.decode(b["body_b64"].as_str().unwrap_or_default()),
    ) else {
        return refuse(400);
    };
    let Ok(config) = octipus_core::config::Config::from_env_requiring(env, &[]) else {
        return refuse(502);
    };
    let host = match config.api.host.as_str() {
        "" | "0.0.0.0" | "::" | "localhost" => "127.0.0.1".to_owned(),
        h if h.contains(':') => format!("[{h}]"),
        h => h.to_owned(),
    };
    let mut url = format!("http://{host}:{}{path}", config.api.port);
    if let Some(q) = b["query"].as_str().filter(|q| !q.is_empty()) {
        url = format!("{url}?{q}");
    }
    // What is sent is what was checked: the parsed URL keeps the path as is.
    let Ok(url) = reqwest::Url::parse(&url) else {
        return refuse(400);
    };
    if url.path() != path || !replayable(url.path()) {
        return refuse(404);
    }
    let mut req = http.request(method, url).timeout(REPLAY_TIMEOUT).body(body);
    for pair in b["headers"].as_array().into_iter().flatten() {
        if let (Some(n), Some(v)) = (pair[0].as_str(), pair[1].as_str()) {
            let n = n.to_ascii_lowercase();
            if !dropped(&n, false) {
                req = req.header(n, v);
            }
        }
    }
    if let Some(ip) = b["client_ip"].as_str() {
        req = req.header("x-forwarded-for", ip);
    }
    let res = match req.header("x-octipus-relay", replay_secret()).send().await {
        Ok(res) => res,
        Err(err) if err.is_timeout() => return refuse(504),
        Err(_) => return refuse(502),
    };
    let status = res.status().as_u16();
    let headers = res
        .headers()
        .iter()
        .filter(|(n, _)| !dropped(n.as_str(), true))
        .filter_map(|(n, v)| Some((n.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    match res.bytes().await {
        Ok(body) if body.len() <= MAX_REPLY => (status, headers, body.to_vec()),
        _ => refuse(502),
    }
}

/// The Telegram user id of a link or unlink row (private chats only).
fn telegram_user(body: &Value) -> Option<String> {
    body["user_id"].as_i64().map(|id| id.to_string())
}

/// A chat opened this install's link: bind the Telegram user to whoever asked
/// for the link, as redeeming a link code does.
async fn telegram_link(db: &PgPool, body: &Value) -> Result<(), sqlx::Error> {
    let key = format!("{KV_TG_LINK}{}", body["token"].as_str().unwrap_or_default());
    let (Some(user), Some(external)) = (octipus_db::kv::get(db, &key).await?, telegram_user(body))
    else {
        tracing::info!("hosted relay: Telegram link with an unknown or expired token");
        return Ok(());
    };
    let handle = body["username"]
        .as_str()
        .or_else(|| body["first_name"].as_str());
    // A user deleted meanwhile links nobody (and must not block the queue).
    let id: Option<String> = sqlx::query_scalar(
        "INSERT INTO channel_identities (user_id, channel_type, external_id, external_handle, verified_at)
         SELECT id, 'telegram', $2, $3, now() FROM users WHERE id = $1::uuid
         ON CONFLICT DO NOTHING RETURNING id::text",
    )
    .bind(&user)
    .bind(&external)
    .bind(handle)
    .fetch_optional(db)
    .await?;
    if let Some(id) = &id {
        let details = json!({ "channelType": "telegram", "externalId": external, "via": "relay" });
        if let Err(err) = crate::routes::auth_rest::audit(
            db,
            &user,
            "credential_created",
            ("channel_binding", id),
            &details,
        )
        .await
        {
            tracing::warn!(?err, "hosted relay: link not audited");
        }
    } else {
        tracing::info!(
            "hosted relay: Telegram user already linked (or the user is gone); link ignored"
        );
    }
    octipus_db::kv::delete(db, &key).await
}

/// `/unlink` in the chat: the Telegram user is no longer bound here.
async fn telegram_unlink(db: &PgPool, body: &Value) -> Result<(), sqlx::Error> {
    let Some(external) = telegram_user(body) else {
        return Ok(());
    };
    let gone: Option<(String, String)> = sqlx::query_as(
        "DELETE FROM channel_identities WHERE channel_type = 'telegram' AND external_id = $1
         RETURNING id::text, user_id::text",
    )
    .bind(&external)
    .fetch_optional(db)
    .await?;
    if let Some((id, user)) = gone {
        let details = json!({ "channelType": "telegram", "externalId": external, "via": "relay" });
        if let Err(err) = crate::routes::auth_rest::audit(
            db,
            &user,
            "credential_deleted",
            ("channel_binding", &id),
            &details,
        )
        .await
        {
            tracing::warn!(?err, "hosted relay: unlink not audited");
        }
    }
    Ok(())
}

/// A user unbound a Telegram chat in Octipus: the relay stops routing it to
/// this install (best effort; the adapter ignores unbound chats anyway).
pub(crate) async fn telegram_revoke(state: Arc<AppState>, external: String) {
    if !TELEGRAM_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let Some(native) = state.native.as_ref() else {
        return;
    };
    let Ok(Some(e)) = enrollment(native).await else {
        return;
    };
    let Ok(http) = client(Duration::from_secs(15)) else {
        return;
    };
    let res = http
        .delete(format!("{}/v1/telegram/chats/{external}", e.url))
        .bearer_auth(&e.token)
        .send()
        .await;
    if !res.is_ok_and(|r| r.status().is_success() || r.status() == StatusCode::NOT_FOUND) {
        tracing::warn!("hosted relay: Telegram chat not revoked at the relay");
    }
}

/// Whether mobile pushes go through the relay: `relay.push` on, the policy
/// allows the relay and the install is enrolled (no vault read).
pub(crate) async fn push_on(native: &Native) -> bool {
    setting(native, "relay.push").await == Some(Value::Bool(true))
        && !policy_off()
        && matches!(enrolled(&native.db).await, Ok(Some(_)))
}

/// The relay half of `devices::send_to_user`: one `POST /v1/push` per device
/// token. Returns the accepted count and the tokens the relay reported as
/// unregistered. Never logs tokens, titles or bodies.
pub(crate) async fn push(
    native: &Native,
    tokens: &[String],
    title: &str,
    body: &str,
    data: &serde_json::Map<String, Value>,
) -> (usize, Vec<String>) {
    let (mut accepted, mut dead) = (0, Vec::new());
    let e = match enrollment(native).await {
        Ok(Some(e)) => e,
        Ok(None) => return (0, dead),
        Err(err) => {
            tracing::warn!(err = %err, "relay push: no relay token");
            return (0, dead);
        }
    };
    // Above the relay's worst case: four 8 s FCM calls (mint, send, mint, send).
    let Ok(http) = client(POLL_TIMEOUT) else {
        return (0, dead);
    };
    // FCM data values are strings.
    let data: serde_json::Map<String, Value> = data
        .iter()
        .map(|(k, v)| {
            let s = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
            (k.clone(), Value::String(s))
        })
        .collect();
    for token in tokens {
        let res = http
            .post(format!("{}/v1/push", e.url))
            .bearer_auth(&e.token)
            .json(&json!({ "token": token, "title": title, "body": body, "data": data }))
            .send()
            .await;
        let res = match res {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(err = %err.without_url(), "relay push: relay not reachable");
                break;
            }
        };
        let status = res.status();
        let answer: Value = res.json().await.unwrap_or_default();
        match status {
            s if s.is_success() && answer["unregistered"] == true => dead.push(token.clone()),
            s if s.is_success() => accepted += 1,
            // The same answer for every token: relay without push, limit, auth.
            StatusCode::NOT_FOUND
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::UNAUTHORIZED
            | StatusCode::FORBIDDEN => {
                tracing::warn!(status = status.as_u16(), "relay push refused");
                break;
            }
            // 502 without an FCM status: the relay cannot reach or log in to
            // FCM, the same for every token.
            StatusCode::BAD_GATEWAY if answer["fcm_status"].is_null() => {
                tracing::warn!("relay push: the relay cannot reach FCM");
                break;
            }
            s => tracing::warn!(
                status = s.as_u16(),
                fcm_status = answer["fcm_status"].as_u64(),
                "relay push rejected"
            ),
        }
    }
    (accepted, dead)
}

pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    let route = |method, path| NativeRoute {
        method,
        path,
        group: Some("admin"),
    };
    vec![
        (route("GET", "/api/admin/relay"), get(status)),
        (route("POST", "/api/admin/relay/enroll"), post(enroll)),
        (route("POST", "/api/admin/relay/leave"), post(leave)),
        (route("POST", "/api/admin/relay/slack"), post(slack_link)),
        (
            route("DELETE", "/api/admin/relay/slack"),
            axum::routing::delete(slack_unlink),
        ),
        (
            NativeRoute {
                method: "GET",
                path: "/api/me/relay/telegram-link",
                group: Some("channels"),
            },
            get(telegram_link_status),
        ),
        (
            NativeRoute {
                method: "POST",
                path: "/api/me/relay/telegram-link",
                group: Some("channels"),
            },
            post(telegram_link_url),
        ),
        (
            NativeRoute {
                method: "GET",
                path: "/api/me/relay/ingress",
                group: Some("hooks"),
            },
            get(ingress_base),
        ),
    ]
}

/// `GET /api/me/relay/ingress`: the relay's webhook base, when senders
/// should use it: `relay.ingress` is on and no public address
/// (`oauth.publicUrl`, `PUBLIC_URL`) is set.
async fn ingress_base(State(state): State<Arc<AppState>>) -> Result<Reply, Failure> {
    let native = native(&state)?;
    let public = setting(native, "oauth.publicUrl")
        .await
        .and_then(|v| v.as_str().map(str::to_owned))
        .or_else(|| native.settings().env().get("PUBLIC_URL").cloned())
        .is_some_and(|u| !u.trim().is_empty());
    let on = setting(native, "relay.ingress").await == Some(Value::Bool(true)) && !policy_off();
    let url = if on && !public {
        octipus_db::kv::get(&native.db, KV_INGRESS).await?
    } else {
        None
    };
    Ok(Reply::ok(json!({ "url": url })))
}

/// `GET /api/me/relay/telegram-link`: whether the button applies.
async fn telegram_link_status() -> Reply {
    Reply::ok(json!({ "active": TELEGRAM_ACTIVE.load(Ordering::Acquire) }))
}

/// `POST /api/me/relay/telegram-link`: a one-use `t.me` link that binds the
/// chat opening it to the signed-in user.
async fn telegram_link_url(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some((user, account)) = p.user.as_ref().map(|u| (u.id.clone(), u.username.clone())) else {
        return Ok(refused(StatusCode::UNAUTHORIZED, "Authentication required"));
    };
    let native = native(&state)?;
    let e = match enrollment(native).await? {
        Some(e) if TELEGRAM_ACTIVE.load(Ordering::Acquire) => e,
        _ => {
            return Ok(refused(
                StatusCode::CONFLICT,
                "Telegram through the relay is not active on this install",
            ));
        }
    };
    let http = client(Duration::from_secs(15)).map_err(Failure::internal)?;
    let answer = async {
        let res = http
            .post(format!("{}/v1/telegram/link-token", e.url))
            .json(&json!({ "account": account }))
            .bearer_auth(&e.token)
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        res.json::<Value>().await.ok()
    }
    .await;
    let Some((token, url)) = answer
        .as_ref()
        .and_then(|a| Some((a["token"].as_str()?, a["url"].as_str()?)))
    else {
        return Ok(refused(
            StatusCode::BAD_GATEWAY,
            "The relay did not hand out a Telegram link",
        ));
    };
    octipus_db::kv::set(
        &native.db,
        &format!("{KV_TG_LINK}{token}"),
        &user,
        TG_LINK_TTL_SECS,
    )
    .await?;
    Ok(Reply::ok(
        json!({ "url": url, "expiresAt": answer.as_ref().map(|a| a["expires_at"].clone()) }),
    ))
}

/// The enrollment while Slack runs on the relay's shared app, else the refusal.
async fn slack_enrollment(
    state: &AppState,
    p: &Principal,
) -> Result<Result<Enrollment, Reply>, Failure> {
    if let Some((status, body)) = admin_denied(p) {
        return Ok(Err(Reply::status(status, body)));
    }
    match enrollment(native(state)?).await? {
        Some(e) if SLACK_ACTIVE.load(Ordering::Acquire) => Ok(Ok(e)),
        _ => Ok(Err(refused(
            StatusCode::CONFLICT,
            "Slack through the relay is not active on this install",
        ))),
    }
}

/// `POST /api/admin/relay/slack`: a one-use link that installs the relay's
/// Slack app into a workspace and links that workspace to this install.
async fn slack_link(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let e = match slack_enrollment(&state, &p).await? {
        Ok(e) => e,
        Err(r) => return Ok(r),
    };
    let account = p.user.as_ref().map(|u| u.username.clone());
    let http = client(Duration::from_secs(15)).map_err(Failure::internal)?;
    let answer = async {
        let res = http
            .post(format!("{}/v1/slack/link-token", e.url))
            .json(&json!({ "account": account }))
            .bearer_auth(&e.token)
            .send()
            .await
            .ok()?;
        if !res.status().is_success() {
            return None;
        }
        res.json::<Value>().await.ok()
    }
    .await;
    match answer.as_ref().and_then(|a| a["url"].as_str()) {
        Some(url) => Ok(Reply::ok(
            json!({ "url": url, "expiresAt": answer.as_ref().map(|a| a["expires_at"].clone()) }),
        )),
        None => Ok(refused(
            StatusCode::BAD_GATEWAY,
            "The relay did not hand out a Slack link",
        )),
    }
}

/// `DELETE /api/admin/relay/slack`: unlinks this install's workspace at the
/// relay, which uninstalls its app there.
async fn slack_unlink(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let e = match slack_enrollment(&state, &p).await? {
        Ok(e) => e,
        Err(r) => return Ok(r),
    };
    let http = client(Duration::from_secs(15)).map_err(Failure::internal)?;
    let res = http
        .delete(format!("{}/v1/slack/team", e.url))
        .bearer_auth(&e.token)
        .send()
        .await;
    match res.map(|r| r.status()) {
        Ok(s) if s.is_success() => Ok(Reply::ok(json!({ "unlinked": true }))),
        Ok(StatusCode::NOT_FOUND) => Ok(Reply::ok(json!({ "unlinked": false }))),
        _ => Ok(refused(
            StatusCode::BAD_GATEWAY,
            "The relay did not unlink the Slack workspace",
        )),
    }
}

fn native(state: &AppState) -> Result<&Native, Failure> {
    state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("relay route without a database"))
}

async fn setting(native: &Native, key: &str) -> Option<Value> {
    native.settings().current().await?.service.get(key).cloned()
}

fn refused(status: StatusCode, error: &str) -> Reply {
    Reply::status(status, json!({ "error": error }))
}

/// `GET /api/admin/relay`.
async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    let native = native(&state)?;
    let e = enrolled(&native.db).await?;
    let mut features = json!({});
    for f in ["telegram", "slack", "push", "ingress"] {
        features[f] = setting(native, &format!("relay.{f}"))
            .await
            .unwrap_or(Value::Bool(false));
    }
    let url = match &e {
        Some(e) => e["url"].clone(),
        None => setting(native, "relay.url")
            .await
            .unwrap_or_else(|| DEFAULT_URL.into()),
    };
    let ingress_url = octipus_db::kv::get(&native.db, KV_INGRESS).await?;
    // null: Slack does not run on the relay, or the relay did not answer.
    let slack_linked = tokio::time::timeout(
        Duration::from_secs(5),
        crate::routes::channels::slack::relayed_linked(),
    )
    .await
    .ok()
    .flatten();
    let rt = runtime();
    Ok(Reply::ok(json!({
        "enrolled": e.is_some(),
        "instanceId": e.as_ref().map(|e| e["instanceId"].clone()),
        "url": url,
        "policyDisabled": policy_off(),
        "running": rt.task.as_ref().is_some_and(|t| !t.is_finished()),
        "lastPollOk": rt.last_ok,
        "lastError": rt.last_error,
        "features": features,
        "telegramActive": TELEGRAM_ACTIVE.load(Ordering::Acquire),
        "slackActive": SLACK_ACTIVE.load(Ordering::Acquire),
        "slackLinked": slack_linked,
        "ingressUrl": ingress_url,
    })))
}

fn trimmed<'a>(
    b: &'a serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<&'a str>, Failure> {
    match b.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().len() <= max => {
            Ok(Some(s.trim()).filter(|s| !s.is_empty()))
        }
        _ => Err(Failure::Validation(key.into())),
    }
}

/// The relay gets the bearer token, so plain http only for this machine.
/// ponytail: `OCTIPUS_RELAY_ALLOW_HTTP=1` admits any http address, for a relay
/// on the LAN before its DNS name exists; drop it once nobody needs that.
fn relay_url_ok(url: &str, allow_http: bool) -> Result<(), &'static str> {
    let parsed = url::Url::parse(url).map_err(|_| "The relay address is not a URL")?;
    let loopback = match parsed.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if loopback || allow_http => Ok(()),
        "http" => Err("The relay address must use https://"),
        _ => Err("The relay address must start with https://"),
    }
}

/// `POST /api/admin/relay/enroll` `{ invite, url?, name? }`.
async fn enroll(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    if policy_off() {
        return Ok(refused(
            StatusCode::FORBIDDEN,
            "The policy file of this Octipus turns the relay off",
        ));
    }
    let b = body_object(&bytes)?;
    let invite = trimmed(&b, "invite", 200)?.ok_or_else(|| Failure::Validation("invite".into()))?;
    let name = trimmed(&b, "name", 100)?.unwrap_or("octipus");
    let native = native(&state)?;
    if enrolled(&native.db).await?.is_some() {
        return Ok(refused(
            StatusCode::CONFLICT,
            "Already enrolled. Leave the relay first.",
        ));
    }
    let url = match trimmed(&b, "url", 500)? {
        Some(u) => u.to_owned(),
        None => setting(native, "relay.url")
            .await
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| DEFAULT_URL.into()),
    };
    let url = url.trim_end_matches('/').to_owned();
    let allow_http = state
        .env()
        .get("OCTIPUS_RELAY_ALLOW_HTTP")
        .is_some_and(|v| v.trim() == "1");
    if let Err(why) = relay_url_ok(&url, allow_http) {
        return Ok(refused(StatusCode::UNPROCESSABLE_ENTITY, why));
    }
    let http = client(Duration::from_secs(15)).map_err(Failure::internal)?;
    let Ok(res) = http
        .post(format!("{url}/v1/enroll"))
        .json(&json!({ "invite": invite, "name": name }))
        .send()
        .await
    else {
        return Ok(refused(
            StatusCode::BAD_GATEWAY,
            &format!("The relay at {url} is not reachable"),
        ));
    };
    let ok = res.status().is_success();
    let code = res.status();
    let answer: Value =
        serde_json::from_slice(&res.bytes().await.unwrap_or_default()).unwrap_or_default();
    let (Some(id), Some(token)) = (answer["instance_id"].as_str(), answer["token"].as_str()) else {
        let why = answer["error"]
            .as_str()
            .map_or_else(|| code.to_string(), str::to_owned);
        let status = if ok {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::BAD_REQUEST
        };
        return Ok(refused(status, &format!("The relay refused: {why}")));
    };
    let keys = native.vault_keys().await?;
    crate::routes::settings::set_system_secret(
        &native.db,
        &keys,
        VAULT_NAME,
        token,
        "Hosted relay token (docs/RELAY.md)",
        &["system"],
    )
    .await?
    .map_err(Failure::internal)?;
    octipus_db::kv::delete(&native.db, KV_AFTER).await?;
    octipus_db::kv::set(
        &native.db,
        KV,
        &json!({ "instanceId": id, "url": url }).to_string(),
        0,
    )
    .await?;
    tracing::info!(instance_id = id, %url, "hosted relay: enrolled");
    stop();
    spawn(&state);
    Ok(Reply::ok(json!({ "enrolled": true, "instanceId": id })))
}

/// `POST /api/admin/relay/leave`: tells the relay (best effort), then forgets
/// the token and the enrollment.
async fn leave(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((status, body)) = admin_denied(&p) {
        return Ok(Reply::status(status, body));
    }
    stop();
    // The shared bot's adapter would keep calling with the forgotten token.
    if TELEGRAM_ACTIVE.swap(false, Ordering::AcqRel) {
        crate::routes::channels::registry::unregister("telegram");
    }
    if SLACK_ACTIVE.swap(false, Ordering::AcqRel) {
        crate::routes::channels::registry::unregister("slack");
    }
    let native = native(&state)?;
    let instance = enrolled(&native.db).await?.map(|e| e["instanceId"].clone());
    let mut notified = false;
    if let Some(e) = enrollment(native).await?
        && let Ok(http) = client(Duration::from_secs(15))
    {
        let res = http
            .delete(format!("{}/v1/me", e.url))
            .bearer_auth(&e.token)
            .send()
            .await;
        // 401: the relay already forgot this install.
        notified =
            res.is_ok_and(|r| r.status().is_success() || r.status() == StatusCode::UNAUTHORIZED);
    }
    let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE vault SET is_active = false, updated_at = {}
         WHERE name = $1 AND user_id = 'system' AND scope = 'system' AND is_active
         RETURNING id::text",
        vault::NOW_MS
    )))
    .bind(VAULT_NAME)
    .fetch_all(&native.db)
    .await?;
    for id in ids {
        vault::audit(&native.db, "system", "credential_deleted", &id, None).await?;
    }
    octipus_db::kv::delete(&native.db, KV).await?;
    octipus_db::kv::delete(&native.db, KV_AFTER).await?;
    octipus_db::kv::delete(&native.db, KV_INGRESS).await?;
    {
        let mut rt = runtime();
        rt.last_ok = None;
        rt.last_error = None;
    }
    tracing::info!(notified, "hosted relay: left");
    let message = match (&instance, notified) {
        (Some(id), false) => Some(format!(
            "The relay was not notified. Ask its operator to remove instance {}.",
            id.as_str().unwrap_or_default()
        )),
        _ => None,
    };
    Ok(Reply::ok(json!({
        "left": true, "relayNotified": notified, "instanceId": instance, "message": message,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in relay answering `/v1/poll` with `status` and `body`.
    async fn fake(status: u16, body: &'static str) -> String {
        let app = axum::Router::new().route(
            "/v1/poll",
            get(
                move |headers: axum::http::HeaderMap, q: axum::extract::RawQuery| async move {
                    assert_eq!(headers["authorization"], "Bearer tok");
                    assert_eq!(q.0.as_deref(), Some("after=7"));
                    (StatusCode::from_u16(status).unwrap(), body)
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        url
    }

    #[test]
    fn the_token_goes_over_https_or_to_this_machine() {
        assert!(relay_url_ok("https://relay.octipus.cc", false).is_ok());
        assert!(relay_url_ok("http://localhost:8100", false).is_ok());
        assert!(relay_url_ok("http://127.0.0.1:8100", false).is_ok());
        assert!(relay_url_ok("http://[::1]:8100", false).is_ok());
        assert!(relay_url_ok("http://192.168.1.10:8100", false).is_err());
        assert!(relay_url_ok("http://localhost.evil.example", false).is_err());
        assert!(relay_url_ok("http://192.168.1.10:8100", true).is_ok());
        assert!(relay_url_ok("ftp://relay.octipus.cc", true).is_err());
        assert!(relay_url_ok("relay.octipus.cc", false).is_err());
    }

    /// An `ingress` row is replayed against the install's own listener with
    /// the sender's address, and the answer goes to the (fake) relay.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one scenario, in order
    async fn an_ingress_row_is_replayed_and_answered() {
        use axum::http::HeaderMap;
        let local = axum::Router::new().route(
            "/api/webhooks/github",
            post(
                |headers: HeaderMap, q: axum::extract::RawQuery, body: Bytes| async move {
                    assert_eq!(q.0.as_deref(), Some("a=1"));
                    assert_eq!(&body[..], b"{\"n\":1}");
                    assert_eq!(headers["x-hub-signature-256"], "sha256=ab");
                    assert!(
                        headers.get("x-real-ip").is_none(),
                        "relay-sent address headers dropped"
                    );
                    assert_eq!(replayed_sender(&headers).as_deref(), Some("203.0.113.7"));
                    let list = crate::pipeline::client_ip::parse_trusted(&[]).unwrap();
                    let ip = crate::pipeline::client_ip::client_ip(
                        &headers,
                        Some([127, 0, 0, 1].into()),
                        &list,
                    );
                    assert_eq!(ip.as_deref(), Some("203.0.113.7"));
                    (
                        StatusCode::CREATED,
                        [("x-test", "1"), ("set-cookie", "s=1")],
                        "done",
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, local).await });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let relay = axum::Router::new().route(
            "/v1/ingress/reply",
            post(move |axum::Json(v): axum::Json<Value>| async move {
                tx.send(v).unwrap();
                StatusCode::NO_CONTENT
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, relay).await });

        let env: octipus_core::config::Env = [
            ("API_HOST", "0.0.0.0".to_owned()),
            ("API_PORT", port.to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let e = Enrollment {
            url,
            token: "tok".into(),
        };
        let http = client(Duration::from_secs(10)).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let row = |path: &str| {
            json!({"seq": 5, "kind": "ingress", "body": {
                "method": "POST", "path": path, "query": "a=1", "client_ip": "203.0.113.7",
                "queued_at": now,
                "headers": [["x-hub-signature-256", "sha256=ab"], ["x-real-ip", "6.6.6.6"],
                            ["x-octipus-relay", "guess"]],
                "body_b64": STANDARD.encode(b"{\"n\":1}"),
            }})
        };
        ingress(&env, &e, &http, &row("/api/webhooks/github")).await;
        let reply = rx.recv().await.unwrap();
        assert_eq!(reply["seq"], 5);
        assert_eq!(reply["status"], 201);
        let headers: Vec<(String, String)> =
            serde_json::from_value(reply["headers"].clone()).unwrap();
        assert!(headers.contains(&("x-test".into(), "1".into())));
        assert!(!headers.iter().any(|(n, _)| n == "set-cookie"));
        assert_eq!(
            STANDARD
                .decode(reply["body_b64"].as_str().unwrap())
                .unwrap(),
            b"done"
        );

        // Outside the public webhook routes: refused here too, never replayed.
        ingress(&env, &e, &http, &row("/api/webhooks/../admin/relay")).await;
        assert_eq!(rx.recv().await.unwrap()["status"], 404);
        for bad in [
            "/api/admin/relay",
            "/api/webhooks/.%09./.%09./api/admin/x",
            "/api/webhooks/%09",
            "/api/webhooks/%0a",
            "/api/webhooks/%0D",
            "/api/webhooks/a%2Fb",
            "/api/webhooks/a%5cb",
            "/api/webhooks/%2E%2e/admin",
            "/api/webhooks/./x",
            "/api/webhooks/a\tb",
        ] {
            ingress(&env, &e, &http, &row(bad)).await;
            assert_eq!(rx.recv().await.unwrap()["status"], 404, "{bad}");
        }

        // Older than 15 minutes, or with relay.ingress off: dropped unanswered.
        let mut stale = row("/api/webhooks/github");
        stale["body"]["queued_at"] = json!(now - 16 * 60);
        ingress(&env, &e, &http, &stale).await;
        let fresh = row("/api/webhooks/github");
        let mut off = vec![&fresh];
        assert_eq!(
            ingress_batch(&env, &e, &http, &mut off, false).await,
            Some(5)
        );
        assert!(rx.try_recv().is_err());

        // Without the per-process mark, X-Forwarded-For is no relay replay.
        let mut spoofed = HeaderMap::new();
        spoofed.insert("x-octipus-relay", "1".parse().unwrap());
        spoofed.insert("x-forwarded-for", "203.0.113.7".parse().unwrap());
        assert_eq!(replayed_sender(&spoofed), None);
        strip_replay(&mut spoofed);
        assert!(spoofed.get("x-octipus-relay").is_none());
        assert!(
            spoofed.get("x-forwarded-for").is_some(),
            "kept: it was no replay"
        );
    }

    #[tokio::test]
    async fn a_poll_returns_rows_or_says_why_not() {
        let http = reqwest::Client::new();
        let e = |url| Enrollment {
            url,
            token: "tok".into(),
        };
        let rows = poll_once(
            &http,
            &e(fake(200, r#"{"rows":[{"seq":8,"kind":"x","body":{}}]}"#).await),
            7,
        )
        .await;
        assert!(matches!(rows, Ok(Poll::Rows(r)) if r.len() == 1));
        let stale = poll_once(&http, &e(fake(409, "{}").await), 7).await;
        assert_eq!(stale, Ok(Poll::Reset));
        let disabled = poll_once(&http, &e(fake(403, "{}").await), 7).await;
        assert!(disabled.is_err_and(|m| m.contains("disabled")));
        let unknown = poll_once(&http, &e(fake(401, "{}").await), 7).await;
        assert!(unknown.is_err_and(|m| m.contains("enroll again")));
        let broken = poll_once(&http, &e(fake(200, "nope").await), 7).await;
        assert!(broken.is_err());
    }
}

#[cfg(test)]
mod pg_tests;
