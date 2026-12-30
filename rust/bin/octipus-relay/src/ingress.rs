//! Public webhook ingress (docs/RELAY.md, "Webhooks"): `ANY /in/<slug>/<path>`
//! is queued for the instance the slug belongs to, which replays it against
//! its own listener and posts the answer back. The sender gets that answer
//! when it comes within [`SYNC_WINDOW`], else `202 {"queued": true}`.
//!
//! Bodies and headers are never logged.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Extension, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{Error, Instance, Relay, random_code};

/// Requests per instance and minute; `limits.ingress_per_min` overrides it.
pub const DEFAULT_PER_MIN: i64 = 60;
/// Requests per sender address and minute, before the slug is looked up.
pub const PER_PEER_PER_MIN: i64 = 120;
/// Request bodies.
pub const MAX_BODY: usize = 256 * 1024;
/// Reply bodies.
pub const MAX_REPLY: usize = 1024 * 1024;
/// How long the sender waits for the instance's answer.
pub const SYNC_WINDOW: Duration = Duration::from_secs(10);
/// Senders waiting at once; above it they get 202 at once.
pub const MAX_WAITERS: usize = 64;

/// Path prefixes (after `/in/<slug>/`) of the instance's public webhook
/// routes (`pipeline/guards.rs`); a prefix without a trailing `/` is exact.
pub const ALLOWED: &[&str] = &[
    "api/webhooks/",
    "api/hooks/incoming/",
    "api/voice/webhook/",
    "api/channels/whatsapp/webhook",
    "api/channels/teams/webhook",
];

/// Whether the raw (still percent-encoded) `path`, without its leading `/`,
/// may be forwarded. Only plain path bytes and `%XX` escapes of printable
/// ASCII other than `.`, `/` and `\` pass, and no segment is empty, `.` or
/// `..`: no URL parser can then resolve it out of the allowed prefix.
#[must_use]
pub fn allowed(path: &str) -> bool {
    let b = path.as_bytes();
    let mut i = 0;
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
    path.split('/')
        .all(|s| !s.is_empty() && s != "." && s != "..")
        && ALLOWED.iter().any(|p| {
            if p.ends_with('/') {
                path.len() > p.len() && path.starts_with(p)
            } else {
                path == *p
            }
        })
}

/// Headers that do not pass the relay: hop-by-hop and `Set-Cookie` both
/// ways; towards the instance also cookies and what names hosts or client
/// addresses (the instance sets its own). `Authorization` is kept:
/// `/api/hooks/incoming` takes bearer secrets.
#[must_use]
pub fn dropped(name: &str, reply: bool) -> bool {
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
        && (matches!(
            name,
            "host" | "cookie" | "forwarded" | "x-real-ip" | "cdn-loop" | "x-octipus-relay"
        ) || name.starts_with("x-forwarded-")
            || name.starts_with("cf-")))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Per key: start of the current minute and requests in it.
// ponytail: in memory, resets on restart like the Telegram limit; Postgres
// when the relay runs more than one process.
#[derive(Default)]
struct Limiter(Mutex<HashMap<String, (Instant, i64)>>);

impl Limiter {
    fn spend(&self, key: &str, per_min: i64) -> bool {
        let mut m = lock(&self.0);
        let now = Instant::now();
        let (start, n) = m.entry(key.to_owned()).or_insert((now, 0));
        if now.duration_since(*start) >= Duration::from_mins(1) {
            (*start, *n) = (now, 0);
        }
        if *n >= per_min {
            return false;
        }
        *n += 1;
        true
    }

    fn prune(&self) {
        let now = Instant::now();
        lock(&self.0).retain(|_, (start, _)| now.duration_since(*start) < Duration::from_mins(1));
    }
}

/// The relay process's ingress state: limits and the waiting senders.
// ponytail: waiters are woken in process, so `/v1/ingress/reply` must reach
// the process the sender waits in; NOTIFY on `replies` for more processes.
#[derive(Default)]
pub(crate) struct Shared {
    per_instance: Limiter,
    per_peer: Limiter,
    waiters: Mutex<HashMap<i64, Arc<Notify>>>,
}

impl Shared {
    pub(crate) fn prune(&self) {
        self.per_instance.prune();
        self.per_peer.prune();
    }

    fn wait(&self, queue_id: i64) -> Option<Waiter<'_>> {
        let mut w = lock(&self.waiters);
        if w.len() >= MAX_WAITERS {
            return None;
        }
        let notify = Arc::new(Notify::new());
        w.insert(queue_id, notify.clone());
        Some(Waiter {
            shared: self,
            queue_id,
            notify,
        })
    }

    fn wake(&self, queue_id: i64) {
        if let Some(n) = lock(&self.waiters).get(&queue_id) {
            n.notify_one();
        }
    }
}

/// A sender waiting for its answer; leaves the table when dropped (answered,
/// timed out or disconnected).
struct Waiter<'a> {
    shared: &'a Shared,
    queue_id: i64,
    notify: Arc<Notify>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        lock(&self.shared.waiters).remove(&self.queue_id);
    }
}

pub(crate) fn router(relay: &Relay) -> Router {
    let authed = Router::new()
        .route("/v1/ingress", post(ensure).delete(remove))
        .route("/v1/ingress/reply", post(reply))
        .route_layer(middleware::from_fn_with_state(relay.clone(), crate::auth));
    Router::new()
        .route("/in/{slug}/{*path}", any(inbound))
        .layer(middleware::map_response(harden))
        .merge(authed)
        .with_state(relay.clone())
}

/// Whatever an `/in/…` answer carries, a browser must not run it on the
/// relay's origin.
async fn harden(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    res
}

/// `POST /v1/ingress`: the instance's public base, created on first call.
async fn ensure(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
) -> Result<Json<Value>, Error> {
    // The partial unique index keeps one slug per instance under races.
    sqlx::query(
        "INSERT INTO routes (kind, key, instance_id) VALUES ('ingress', $1, $2::uuid)
         ON CONFLICT DO NOTHING",
    )
    .bind(random_code(16)?)
    .bind(&i.id)
    .execute(&relay.db)
    .await?;
    let slug: String = sqlx::query_scalar(
        "SELECT key FROM routes WHERE kind = 'ingress' AND instance_id = $1::uuid",
    )
    .bind(&i.id)
    .fetch_one(&relay.db)
    .await?;
    let base = relay.public_url.trim_end_matches('/');
    Ok(Json(json!({ "url": format!("{base}/in/{slug}") })))
}

/// `DELETE /v1/ingress`: the slug stops working; the next one differs.
async fn remove(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
) -> Result<StatusCode, Error> {
    sqlx::query("DELETE FROM routes WHERE kind = 'ingress' AND instance_id = $1::uuid")
        .bind(&i.id)
        .execute(&relay.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn accepted() -> Response {
    (StatusCode::ACCEPTED, Json(json!({ "queued": true }))).into_response()
}

/// The sender's address: `CF-Connecting-IP` only behind Cloudflare
/// (`RELAY_BEHIND_CLOUDFLARE=1`), else the TCP peer.
fn sender(relay: &Relay, headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<IpAddr> {
    relay
        .behind_cloudflare
        .then(|| {
            headers
                .get("cf-connecting-ip")?
                .to_str()
                .ok()?
                .trim()
                .parse()
                .ok()
        })
        .flatten()
        .or_else(|| peer.map(|a| a.ip()))
}

/// Everything is checked before the body is read: path, sender limit, slug,
/// instance limit.
async fn inbound(
    State(relay): State<Relay>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    req: Request,
) -> Result<Response, Error> {
    let raw = req.uri().path().to_owned();
    let Some((slug, path)) = raw.strip_prefix("/in/").and_then(|r| r.split_once('/')) else {
        return Err(Error::NotFound("not found"));
    };
    if !allowed(path) {
        return Err(Error::NotFound("not found"));
    }
    let client = sender(
        &relay,
        req.headers(),
        peer.map(|Extension(ConnectInfo(a))| a),
    );
    let peer_key = client.map_or_else(|| "unknown".to_owned(), |ip| ip.to_string());
    if !relay.ingress.per_peer.spend(&peer_key, PER_PEER_PER_MIN) {
        return Err(Error::TooMany("too many requests from this address"));
    }
    let target: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT i.id::text, (i.limits->>'ingress_per_min')::bigint
         FROM routes r JOIN instances i ON i.id = r.instance_id
         WHERE r.kind = 'ingress' AND r.key = $1 AND i.disabled_at IS NULL",
    )
    .bind(slug)
    .fetch_optional(&relay.db)
    .await?;
    let Some((id, per_min)) = target else {
        return Err(Error::NotFound("not found"));
    };
    if !relay
        .ingress
        .per_instance
        .spend(&id, per_min.unwrap_or(DEFAULT_PER_MIN))
    {
        tracing::warn!(instance_id = %id, "ingress limit reached");
        return Err(Error::TooMany("ingress limit per minute reached"));
    }
    let (parts, body) = req.into_parts();
    let Ok(body) = axum::body::to_bytes(body, MAX_BODY).await else {
        return Ok((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "body over 256 KiB" })),
        )
            .into_response());
    };
    let headers: Vec<(&str, &str)> = parts
        .headers
        .iter()
        .filter(|(n, _)| !dropped(n.as_str(), false))
        .filter_map(|(n, v)| Some((n.as_str(), v.to_str().ok()?)))
        .collect();
    let queued_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let row = json!({
        "method": parts.method.as_str(),
        // Raw, as the sender wrote it: signatures over the path still verify.
        "path": format!("/{path}"),
        "query": parts.uri.query(),
        "headers": headers,
        "body_b64": STANDARD.encode(&body),
        "client_ip": client.map(|ip| ip.to_string()),
        "queued_at": queued_at,
    });
    let (_, queue_id) =
        crate::insert(&relay.db, &id, "ingress", row.to_string().as_bytes(), true).await?;
    let Some(waiter) = relay.ingress.wait(queue_id) else {
        return Ok(accepted());
    };
    // Checked before and after the wait: a reply stored before the waiter
    // registered left a permit in the Notify or is found here.
    if let Some(res) = take_reply(&relay, queue_id).await? {
        return Ok(res);
    }
    let _ = tokio::time::timeout(SYNC_WINDOW, waiter.notify.notified()).await;
    Ok(take_reply(&relay, queue_id).await?.unwrap_or_else(accepted))
}

async fn take_reply(relay: &Relay, queue_id: i64) -> Result<Option<Response>, Error> {
    let answer: Option<(i32, Value, Vec<u8>)> =
        sqlx::query_as("DELETE FROM replies WHERE queue_id = $1 RETURNING status, headers, body")
            .bind(queue_id)
            .fetch_optional(&relay.db)
            .await?;
    Ok(answer.map(|(status, headers, body)| response(status, &headers, body)))
}

fn response(status: i32, headers: &Value, body: Vec<u8>) -> Response {
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = u16::try_from(status)
        .ok()
        .and_then(|s| StatusCode::from_u16(s).ok())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    let pairs: Vec<(String, String)> = serde_json::from_value(headers.clone()).unwrap_or_default();
    for (n, v) in pairs {
        if let (Ok(n), Ok(v)) = (HeaderName::try_from(n), HeaderValue::try_from(v))
            && !dropped(n.as_str(), true)
        {
            res.headers_mut().append(n, v);
        }
    }
    res
}

#[derive(Deserialize)]
struct ReplyBody {
    seq: i64,
    status: u16,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    body_b64: String,
}

/// `POST /v1/ingress/reply`: the instance's answer to one of its own
/// ingress rows, kept until the waiting sender takes it (swept after 1 h).
async fn reply(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    Json(b): Json<ReplyBody>,
) -> Result<Response, Error> {
    if !(200..=599).contains(&b.status) {
        return Err(Error::BadRequest("status: 200 to 599"));
    }
    let body = STANDARD
        .decode(&b.body_b64)
        .map_err(|_| Error::BadRequest("body_b64 is not base64"))?;
    if body.len() > MAX_REPLY {
        return Ok((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "reply body over 1 MiB" })),
        )
            .into_response());
    }
    let headers: Vec<(String, String)> = b
        .headers
        .into_iter()
        .map(|(n, v)| (n.to_ascii_lowercase(), v))
        .filter(|(n, _)| !dropped(n, true))
        .collect();
    let queue_id: Option<i64> = sqlx::query_scalar(
        "INSERT INTO replies (queue_id, instance_id, status, headers, body)
         SELECT id, instance_id, $3, $4, $5 FROM queue
         WHERE instance_id = $1::uuid AND seq = $2 AND kind = 'ingress'
         ON CONFLICT (queue_id) DO UPDATE
           SET status = EXCLUDED.status, headers = EXCLUDED.headers, body = EXCLUDED.body
         RETURNING queue_id",
    )
    .bind(&i.id)
    .bind(b.seq)
    .bind(i32::from(b.status))
    .bind(json!(headers))
    .bind(body)
    .fetch_optional(&relay.db)
    .await?;
    let Some(queue_id) = queue_id else {
        return Err(Error::NotFound("no such ingress request"));
    };
    relay.ingress.wake(queue_id);
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_webhook_paths_pass() {
        for ok in [
            "api/webhooks/github",
            "api/webhooks/a%20b",
            "api/hooks/incoming/abc",
            "api/voice/webhook/twilio",
            "api/channels/whatsapp/webhook",
            "api/channels/teams/webhook",
        ] {
            assert!(allowed(ok), "{ok}");
        }
        for bad in [
            "api/webhooks/",
            "api/channels/teams/webhook/x",
            "api/admin/relay",
            "api/webhooks/../admin/relay",
            "api/webhooks/%2E%2E/admin",
            "api/webhooks/.%2e/admin",
            "api/webhooks/.%09./.%09./api/admin/x",
            "api/webhooks/%09",
            "api/webhooks/%0a",
            "api/webhooks/%0D",
            "api/webhooks/a%2fb",
            "api/webhooks/a%5Cb",
            "api/webhooks/a%00",
            "api/webhooks/a%zz",
            "api/webhooks/a%+f",
            "api/webhooks/a%",
            "api/webhooks/./x",
            "api/webhooks//x",
            "api/webhooks\\..\\admin",
            "api/webhooks/a\tb",
            "api/webhooks/é",
            "api/webhooks/a?b",
            "api/webhooks/a#b",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }
}
