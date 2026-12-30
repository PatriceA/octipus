//! Public webhook ingress (docs/RELAY.md, "Webhooks"): `ANY /in/<slug>/<path>`
//! is queued for the instance the slug belongs to, which replays it against
//! its own listener and posts the answer back. The sender gets that answer
//! when it comes within [`SYNC_WINDOW`], else `202 {"queued": true}`.
//!
//! Bodies and headers are never logged.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Extension, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Error, Instance, Relay, random_code};

/// Requests per instance and minute; `limits.ingress_per_min` overrides it.
pub const DEFAULT_PER_MIN: i64 = 60;
/// Request and reply bodies.
pub const MAX_BODY: usize = 1024 * 1024;
/// How long the sender waits for the instance's answer.
pub const SYNC_WINDOW: Duration = Duration::from_secs(10);
// ponytail: the waiting request polls `replies` every 100 ms (≤ 100 cheap
// lookups per request); NOTIFY on `replies` if ingress traffic grows.
const REPLY_POLL: Duration = Duration::from_millis(100);

/// Path prefixes (after `/in/<slug>/`) of the instance's public webhook
/// routes (`pipeline/guards.rs`); a prefix without a trailing `/` is exact.
pub const ALLOWED: &[&str] = &[
    "api/webhooks/",
    "api/hooks/incoming/",
    "api/voice/webhook/",
    "api/channels/whatsapp/webhook",
    "api/channels/teams/webhook",
];

/// Whether `path` (no leading `/`) may be forwarded. Dot segments in any
/// spelling are refused: the instance's URL parser would resolve them out
/// of the allowed prefix.
#[must_use]
pub fn allowed(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.contains("..") || lower.contains("%2e") || lower.contains('\\') {
        return false;
    }
    ALLOWED.iter().any(|p| {
        if p.ends_with('/') {
            path.len() > p.len() && path.starts_with(p)
        } else {
            path == *p
        }
    })
}

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
];

/// Request headers that are not forwarded: hop-by-hop, cookies, and what
/// names hosts or client addresses (the instance sets its own).
/// `Authorization` is kept: `/api/hooks/incoming` takes bearer secrets.
#[must_use]
pub fn dropped_request(name: &str) -> bool {
    HOP_BY_HOP.contains(&name)
        || matches!(
            name,
            "host" | "cookie" | "forwarded" | "x-real-ip" | "cdn-loop" | "x-octipus-relay"
        )
        || name.starts_with("x-forwarded-")
        || name.starts_with("cf-")
}

/// Reply headers that do not go back to the sender.
#[must_use]
pub fn dropped_reply(name: &str) -> bool {
    HOP_BY_HOP.contains(&name) || name == "set-cookie"
}

/// Per instance: start of the current minute and requests in it.
// ponytail: in memory, resets on restart like the Telegram limit; Postgres
// when the relay runs more than one process.
#[derive(Default)]
pub(crate) struct Limiter(Mutex<HashMap<String, (Instant, i64)>>);

impl Limiter {
    fn spend(&self, instance: &str, per_min: i64) -> bool {
        let mut m = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        m.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_mins(1));
        let (_, n) = m.entry(instance.to_owned()).or_insert((now, 0));
        if *n >= per_min {
            return false;
        }
        *n += 1;
        true
    }
}

pub(crate) fn router(relay: &Relay) -> Router {
    let authed = Router::new()
        .route("/v1/ingress", post(ensure).delete(remove))
        .route("/v1/ingress/reply", post(reply))
        .route_layer(middleware::from_fn_with_state(relay.clone(), crate::auth));
    Router::new()
        .route("/in/{slug}/{*path}", any(inbound))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .merge(authed)
        .with_state(relay.clone())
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

fn pairs(headers: &HeaderMap, drop: fn(&str) -> bool) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(n, _)| !drop(n.as_str()))
        .filter_map(|(n, v)| Some((n.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect()
}

async fn inbound(
    State(relay): State<Relay>,
    Path((slug, path)): Path<(String, String)>,
    method: Method,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Result<Response, Error> {
    if !allowed(&path) {
        return Err(Error::NotFound("not found"));
    }
    let target: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT i.id::text, (i.limits->>'ingress_per_min')::bigint
         FROM routes r JOIN instances i ON i.id = r.instance_id
         WHERE r.kind = 'ingress' AND r.key = $1 AND i.disabled_at IS NULL",
    )
    .bind(&slug)
    .fetch_optional(&relay.db)
    .await?;
    let Some((id, per_min)) = target else {
        return Err(Error::NotFound("not found"));
    };
    if !relay.ingress.spend(&id, per_min.unwrap_or(DEFAULT_PER_MIN)) {
        tracing::warn!(instance_id = %id, "ingress limit reached");
        return Err(Error::TooMany("ingress limit per minute reached"));
    }
    // ponytail: CF-Connecting-IP is trusted as set by Cloudflare in front;
    // take only the peer once the relay is reachable without Cloudflare.
    let client_ip = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| peer.map(|Extension(ConnectInfo(a))| a.ip().to_string()));
    let row = json!({
        "method": method.as_str(),
        "path": format!("/{path}"),
        "query": query,
        "headers": pairs(&headers, dropped_request),
        "body_b64": STANDARD.encode(&body),
        "client_ip": client_ip,
    });
    let (_, queue_id) =
        crate::insert(&relay.db, &id, "ingress", row.to_string().as_bytes(), true).await?;
    let deadline = tokio::time::Instant::now() + SYNC_WINDOW;
    loop {
        let answer: Option<(i32, Value, Vec<u8>)> = sqlx::query_as(
            "DELETE FROM replies WHERE queue_id = $1 RETURNING status, headers, body",
        )
        .bind(queue_id)
        .fetch_optional(&relay.db)
        .await?;
        if let Some((status, headers, body)) = answer {
            return Ok(response(status, &headers, body));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok((StatusCode::ACCEPTED, Json(json!({ "queued": true }))).into_response());
        }
        tokio::time::sleep(REPLY_POLL).await;
    }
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
            && !dropped_reply(n.as_str())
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
    if !(100..=599).contains(&b.status) {
        return Err(Error::BadRequest("status: 100 to 599"));
    }
    let body = STANDARD
        .decode(&b.body_b64)
        .map_err(|_| Error::BadRequest("body_b64 is not base64"))?;
    if body.len() > MAX_BODY {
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
        .filter(|(n, _)| !dropped_reply(n))
        .collect();
    let stored = sqlx::query(
        "INSERT INTO replies (queue_id, instance_id, status, headers, body)
         SELECT id, instance_id, $3, $4, $5 FROM queue
         WHERE instance_id = $1::uuid AND seq = $2 AND kind = 'ingress'
         ON CONFLICT (queue_id) DO UPDATE
           SET status = EXCLUDED.status, headers = EXCLUDED.headers, body = EXCLUDED.body
         RETURNING 1",
    )
    .bind(&i.id)
    .bind(b.seq)
    .bind(i32::from(b.status))
    .bind(json!(headers))
    .bind(body)
    .fetch_optional(&relay.db)
    .await?;
    if stored.is_none() {
        return Err(Error::NotFound("no such ingress request"));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_webhook_paths_pass() {
        assert!(allowed("api/webhooks/github"));
        assert!(allowed("api/hooks/incoming/abc"));
        assert!(allowed("api/voice/webhook/twilio"));
        assert!(allowed("api/channels/whatsapp/webhook"));
        assert!(allowed("api/channels/teams/webhook"));
        assert!(!allowed("api/webhooks/"));
        assert!(!allowed("api/channels/teams/webhook/x"));
        assert!(!allowed("api/admin/relay"));
        assert!(!allowed("api/webhooks/../admin/relay"));
        assert!(!allowed("api/webhooks/%2E%2E/admin"));
        assert!(!allowed("api/webhooks/.%2e/admin"));
        assert!(!allowed("api/webhooks\\..\\admin"));
    }
}
