//! The socket half of `GatewayHub` (src/core/gateway/hub.ts) and
//! `resource-access.ts`: message routing, subscriptions, the
//! `permission.pending` snapshot with its hydration queue, per-user event
//! fan-out from the [`Hub`](octipus_agent::hub::Hub) bus, `only` delivery and
//! resource delivery.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;

use octipus_agent::hub::{GatewayEvent, matches_pattern};
use serde_json::{Map, Value, json};

use super::connections::error_frame;
use super::protocol::CHAT_INBOX_RESOURCE;
use super::{ConnState, ConnectionContext, Gateway, iso, lock};
use crate::reply_push::VIEWING;

/// `HYDRATED_EVENT_TYPES`: held while a connection's snapshot is read.
const HYDRATED_EVENT_TYPES: [&str; 4] = [
    "permission.request",
    "permission.resolved",
    "agent.approval_required",
    "approval.resolved",
];

/// `GLOBAL_EVENT_TYPES`: they belong to no user and never reach a socket
/// through the user fan-out (resources, or the internal bus only).
const GLOBAL_EVENT_TYPES: [&str; 13] = [
    "audit",
    "extension.notify",
    "artifact.data_updated",
    "artifact.version_updated",
    "artifact.source_error",
    "room.message",
    "room.turn",
    "room.presence",
    "room.typing",
    "room.read",
    "room.removed",
    "space.presence",
    "task.changed",
];

/// Generic UUID, case-insensitive (`UUID_RE` of resource-access.ts).
fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// `only` of `publishEvent`: the one narrowed publisher, the narrator's
/// `voice.speak`, goes to the connections holding its session in voice mode.
fn only(event: &GatewayEvent, ctx: &ConnectionContext) -> bool {
    event.kind() != "voice.speak" || ctx.voice_session_id == event.event.session_id
}

impl Gateway {
    /// `routeMessage`. The synchronous part runs now, in frame order; what
    /// Node awaits is spawned.
    pub(crate) fn route_message(
        self: &Arc<Self>,
        id: &str,
        ctx: &ConnectionContext,
        message: Value,
    ) {
        let kind = message["type"].as_str().unwrap_or_default().to_owned();
        if ctx.artifact_id.is_some()
            && !matches!(kind.as_str(), "ping" | "subscribe" | "unsubscribe")
        {
            self.send_to_connection(
                id,
                &error_frame(
                    "FORBIDDEN",
                    &format!("An artifact connection cannot send {kind}"),
                    Map::new(),
                ),
            );
            return;
        }
        let strings = |key: &str| -> Vec<String> {
            message[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        match kind.as_str() {
            "ping" => {
                // The chat this client shows now; without one, none.
                let viewing = message.get(VIEWING).filter(|v| v.is_string());
                self.with_context(id, |c| match viewing {
                    Some(v) => {
                        let v = v.as_str().unwrap_or_default().to_ascii_lowercase();
                        c.metadata.insert(VIEWING.into(), v.into());
                    }
                    None => {
                        c.metadata.remove(VIEWING);
                    }
                });
                self.send_to_connection(
                    id,
                    &json!({ "type": "pong", "serverTime": iso(self.now()) }),
                );
            }
            "subscribe" => {
                let patterns = strings("patterns");
                let resources = strings("resources");
                self.with_context(id, |c| {
                    for p in &patterns {
                        if !c.event_subscriptions.contains(p) {
                            c.event_subscriptions.push(p.clone());
                        }
                    }
                });
                if resources.is_empty() {
                    if !patterns.is_empty()
                        && let Some(read) = self.begin_snapshot(id)
                    {
                        self.spawn_guarded(id, &kind, read);
                    }
                    return;
                }
                let me = Arc::clone(self);
                let cid = id.to_owned();
                self.spawn_guarded(id, &kind, async move {
                    me.subscribe_resources(&cid, &resources).await?;
                    if !patterns.is_empty()
                        && let Some(read) = me.begin_snapshot(&cid)
                    {
                        read.await?;
                    }
                    Ok(())
                });
            }
            "unsubscribe" => {
                let patterns = strings("patterns");
                let resources = strings("resources");
                self.with_context(id, |c| {
                    c.event_subscriptions.retain(|p| !patterns.contains(p));
                    for r in &resources {
                        c.resources.remove(r);
                    }
                });
            }
            _ => {
                let handler = lock(&self.handler).clone();
                match handler {
                    Some(h) => {
                        if let Some(fut) = h.handle(self, id, ctx, message) {
                            self.spawn_guarded(id, &kind, fut);
                        }
                    }
                    None => self.send_to_connection(
                        id,
                        &error_frame(
                            "NO_HANDLER",
                            &format!("No handler for message type: {kind}"),
                            Map::new(),
                        ),
                    ),
                }
            }
        }
    }

    /// Run the awaited tail of a route; a failure is Node's catch-all
    /// `INTERNAL_ERROR`.
    fn spawn_guarded(
        self: &Arc<Self>,
        id: &str,
        kind: &str,
        fut: impl Future<Output = Result<(), String>> + Send + 'static,
    ) {
        let me = Arc::clone(self);
        let cid = id.to_owned();
        let kind = kind.to_owned();
        tokio::spawn(async move {
            if let Err(err) = fut.await {
                tracing::error!(%err, connection_id = cid, message_type = kind, "Error routing message");
                me.send_to_connection(
                    &cid,
                    &error_frame("INTERNAL_ERROR", "Internal server error", Map::new()),
                );
            }
        });
    }

    /// `subscribeResources`: grant what `canSubscribeToResource` allows.
    async fn subscribe_resources(&self, id: &str, resources: &[String]) -> Result<(), String> {
        let mut granted = vec![];
        for resource in resources {
            let Some(ctx) = self.with_context(id, |c| c.clone()) else {
                return Ok(());
            };
            if !self.can_subscribe(&ctx, resource).await? {
                tracing::warn!(
                    connection_id = id,
                    user_id = ctx.user_id,
                    resource,
                    "Gateway resource subscribe denied"
                );
                self.send_to_connection(
                    id,
                    &error_frame(
                        "FORBIDDEN",
                        &format!("Not allowed to subscribe to {resource}"),
                        Map::new(),
                    ),
                );
                continue;
            }
            self.with_context(id, |c| c.resources.insert(resource.clone()));
            granted.push(resource.clone());
        }
        if !granted.is_empty() {
            self.send_to_connection(id, &json!({ "type": "subscribed", "resources": granted }));
        }
        Ok(())
    }

    /// `canSubscribeToResource`: the one gate in front of
    /// `ConnectionContext.resources`. Unknown kinds are refused.
    async fn can_subscribe(&self, ctx: &ConnectionContext, resource: &str) -> Result<bool, String> {
        let Some((kind, id)) = resource.split_once(':') else {
            return Ok(false);
        };
        if kind.is_empty() || id.is_empty() {
            return Ok(false);
        }
        if let Some(own) = &ctx.artifact_id {
            return Ok(kind == "artifact" && id == own);
        }
        match kind {
            "artifact" if is_uuid(id) => self.backend.may_read_artifact(&ctx.user_id, id).await,
            "chat" => Ok(resource == CHAT_INBOX_RESOURCE),
            _ => Ok(false),
        }
    }

    /// `sendPendingSnapshot`, split at its first await: start holding the
    /// hydrated events now and return the read (`None`: no provider, an
    /// artifact viewer, or a snapshot already on its way).
    fn begin_snapshot(
        self: &Arc<Self>,
        id: &str,
    ) -> Option<impl Future<Output = Result<(), String>> + Send + 'static> {
        let provider = lock(&self.snapshot).clone()?;
        let user_id = self.with_context(id, |c| {
            if c.artifact_id.is_some() || c.hydration_queue.is_some() {
                return None;
            }
            c.hydration_queue = Some(vec![]);
            Some(c.user_id.clone())
        })??;
        let me = Arc::clone(self);
        let cid = id.to_owned();
        Some(async move {
            let snapshot = provider(user_id.clone()).await;
            me.finish_snapshot(&cid, &user_id, snapshot);
            Ok(())
        })
    }

    /// `sendPendingSnapshot` for a handler (a `permission.respond` that
    /// lost the race reconciles the client).
    pub(crate) async fn send_pending_snapshot(self: &Arc<Self>, id: &str) -> Result<(), String> {
        match self.begin_snapshot(id) {
            Some(snapshot) => snapshot.await,
            None => Ok(()),
        }
    }

    fn finish_snapshot(&self, id: &str, user_id: &str, snapshot: Result<Value, String>) {
        // One lock: no event slips between the snapshot and the held ones.
        let mut reg = lock(&self.registry);
        let Some(conn2) = reg.conns.get_mut(id) else {
            return;
        };
        let mut queue = conn2
            .context
            .as_mut()
            .and_then(|c| c.hydration_queue.take())
            .unwrap_or_default();
        match snapshot {
            Ok(snapshot) => {
                let ids = |key: &str| -> Vec<String> {
                    snapshot[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r["requestId"].as_str().map(str::to_owned))
                        .collect()
                };
                let in_snapshot: HashSet<String> = ids("requests")
                    .into_iter()
                    .chain(ids("approvals"))
                    .collect();
                let mut frame = Map::new();
                frame.insert("type".into(), "permission.pending".into());
                if let Value::Object(s) = snapshot {
                    frame.extend(s);
                }
                conn2.send(&Value::Object(frame).to_string());
                queue.retain(|e| {
                    let raised = matches!(
                        e["type"].as_str(),
                        Some("permission.request" | "agent.approval_required")
                    );
                    !(raised
                        && e["payload"]["requestId"]
                            .as_str()
                            .is_some_and(|r| in_snapshot.contains(r)))
                });
            }
            Err(err) => {
                tracing::warn!(%err, connection_id = id, user_id, "Pending permission snapshot failed");
                conn2.send(
                    &error_frame(
                        "PENDING_SNAPSHOT_FAILED",
                        "Could not read your pending permission requests",
                        Map::new(),
                    )
                    .to_string(),
                );
            }
        }
        // The held events are still true: deliver them.
        for event in queue {
            conn2.send(&json!({ "type": "event", "event": event }).to_string());
        }
    }

    /// The bus subscriber: deliver a user's event to that user's
    /// connections whose patterns match (`publishEvent` → `deliver`).
    pub(crate) fn fan_out(&self, event: &GatewayEvent) {
        let kind = event.kind();
        if GLOBAL_EVENT_TYPES.contains(&kind) {
            return;
        }
        let Some(user_id) = event.event.user_id.as_deref() else {
            return;
        };
        let mut frame: Option<String> = None;
        let hydrated = HYDRATED_EVENT_TYPES.contains(&kind);
        let mut reg = lock(&self.registry);
        let ids = reg.by_user.get(user_id).cloned().unwrap_or_default();
        for id in ids {
            let Some(conn) = reg.conns.get_mut(&id) else {
                continue;
            };
            if conn.state != ConnState::Active {
                continue;
            }
            let open = conn.open;
            let Some(ctx) = conn.context.as_mut() else {
                continue;
            };
            if ctx.user_id != user_id
                || !only(event, ctx)
                || !ctx
                    .event_subscriptions
                    .iter()
                    .any(|p| matches_pattern(kind, p))
            {
                continue;
            }
            if hydrated && let Some(queue) = ctx.hydration_queue.as_mut() {
                queue.push(event.to_json());
                continue;
            }
            if open {
                let text = frame.get_or_insert_with(|| {
                    json!({ "type": "event", "event": event.to_json() }).to_string()
                });
                conn.send(text);
            }
        }
    }

    /// `publishToResource`: a message for every connection granted
    /// `resource`. Held streamed text goes out first.
    pub fn publish_to_resource(&self, resource: &str, message: &Value) {
        self.hub.flush_deltas();
        self.broadcast(message, |ctx| ctx.resources.contains(resource));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_uuid_check_is_case_insensitive_and_versionless() {
        assert!(is_uuid("123E4567-E89B-02D3-0456-426614174000"));
        assert!(!is_uuid("123e4567e89b12d3a456426614174000"));
        assert!(!is_uuid("x"));
    }
}
