//! `/api/gateway/*`, dark (3j-3b-5): src/api/routes/gateway.ts over the Rust
//! socket layer ([`crate::gateway::Gateway`]) and its hub.
//!
//! Mounted only when the front's cutover groups (`gateway::CUTOVER_GROUPS`) name `gateway`, the same
//! switch that serves `/gateway` from Rust: the connections and bus counters
//! read here are those of the Rust socket layer, so the two flip together.

use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::AppState;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Principal, Reply};

/// `Date.prototype.toISOString` of epoch milliseconds.
fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// The gateway the router built for the dark group.
fn gateway(state: &AppState) -> Result<&Arc<crate::gateway::Gateway>, Failure> {
    state
        .gateway()
        .ok_or_else(|| Failure::internal("dark gateway routes without a gateway"))
}

/// `adminDenied` as a handler answer.
fn denied(p: &Principal) -> Option<Reply> {
    admin_denied(p).map(|(status, body)| Reply::status(status, body))
}

fn events(gw: &crate::gateway::Gateway) -> Value {
    let s = gw.hub().bus().stats();
    json!({
        "totalPublished": s.total_published,
        "activeSubscriptions": s.active_subscriptions,
        "replayBufferSessions": s.replay_buffer_sessions,
    })
}

/// `GET /api/gateway/status`: `hub.getStatus()`.
pub(crate) async fn status(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let gw = gateway(&state)?;
    let (total, authenticated, pre_auth) = gw.connection_count();
    Ok(Reply::ok(json!({
        // The hub is started before the router serves (`router` builds it).
        "started": true,
        "connections": { "total": total, "authenticated": authenticated, "preAuth": pre_auth },
        "events": events(gw),
    })))
}

/// `GET /api/gateway/connections`: the authenticated connections.
pub(crate) async fn connections(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let now = now_ms();
    let list: Vec<Value> = gateway(&state)?
        .active_connections()
        .into_iter()
        .map(|c| {
            json!({
                "connectionId": c.connection_id,
                "userId": c.user_id,
                "clientType": c.client_type,
                // Every authenticated connection is a user's (`connection-manager.ts`).
                "trustLevel": "user",
                "ip": c.ip,
                "connectedAt": iso(c.connected_at),
                "lastActivityAt": iso(c.last_activity_at),
                "idleMs": now - c.last_activity_at,
            })
        })
        .collect();
    let total = list.len();
    Ok(Reply::ok(json!({ "connections": list, "total": total })))
}

/// `GET /api/gateway/events/stats`: `eventBus.getStats()`.
pub(crate) async fn event_stats(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(events(gateway(&state)?)))
}

/// The registered channel adapters as `{ type, name, connected }` rows:
/// Node's `umi.getAllChannels()`, shared by `/api/gateway/adapters` and
/// `/api/health/channels`.
// ponytail: only the always-registered web chat; the messaging adapters
// (telegram, slack, …) join when the channels group goes native (4a-2,
// f3d28736), which owns the Rust channel registry.
pub(crate) fn channel_rows() -> Value {
    json!([{ "type": "webchat", "name": "Web Chat", "connected": true }])
}

/// `GET /api/gateway/adapters`: the registered channel adapters.
pub(crate) async fn adapters(Extension(p): Extension<Principal>) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    Ok(Reply::ok(json!({ "adapters": channel_rows() })))
}
