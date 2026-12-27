//! The channel registry (`UnifiedMessageInterface` of
//! src/channels/interface.ts): the adapters this process registered, read by
//! `/api/gateway/adapters`, `/api/health/channels` and the channel webhooks.
//!
//! Node registers an adapter only when its `isEnabled(config)` holds (its
//! credentials are set), so an install without channel settings has the web
//! chat alone, which is what this registry starts with.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

/// `CHANNEL_MODULES` of src/channels/discovery.ts: the registration order.
const DISCOVERY_ORDER: [&str; 8] = [
    "discord",
    "email",
    "mattermost",
    "slack",
    "teams",
    "telegram",
    "webchat",
    "whatsapp",
];

/// What an adapter sends (`ChannelResponse`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Outbound {
    pub(crate) content: String,
    pub(crate) thread_id: Option<String>,
    pub(crate) reply_to: Option<String>,
    /// Files sent with the text (images and speech a turn made).
    pub(crate) attachments: Vec<super::media::Attachment>,
}

impl Outbound {
    pub(crate) fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Self::default()
        }
    }
}

/// One registered adapter (`BaseChannel`).
#[async_trait]
pub(crate) trait Channel: Send + Sync {
    /// `type`.
    fn kind(&self) -> &'static str;
    /// `name`.
    fn name(&self) -> &'static str;
    /// `isConnected()`.
    fn connected(&self) -> bool;
    /// `GET /api/channels/<kind>/webhook` (`handleVerification` of `WhatsApp`):
    /// status and text body.
    fn verify(&self, _query: &HashMap<String, String>) -> (u16, String) {
        (404, "Channel not configured".into())
    }
    /// `POST /api/channels/<kind>/webhook`: the adapter's whole answer.
    async fn webhook(&self, headers: &HeaderMap, body: Bytes) -> Response;
    /// `send(channelId, response)`: the platform's id of the last message.
    async fn send(&self, _channel_id: &str, _msg: &Outbound) -> Result<String, String> {
        Err(format!("{} cannot send messages", self.name()))
    }
    /// `sendTyping(channelId)`; failures are ignored, as in Node.
    async fn typing(&self, _channel_id: &str) {}
    /// `downloadAttachment`: an inbound file's bytes (the adapter adds its
    /// credentials where the platform needs them).
    async fn fetch_media(&self, url: &str) -> Result<Vec<u8>, String> {
        super::media::download(url, None).await
    }
    /// `disconnect()`.
    fn stop(&self) {}
}

/// The always-registered web chat: it only bridges this process's gateway.
struct WebChat;

#[async_trait]
impl Channel for WebChat {
    fn kind(&self) -> &'static str {
        "webchat"
    }
    fn name(&self) -> &'static str {
        "Web Chat"
    }
    fn connected(&self) -> bool {
        true
    }
    async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
        StatusCode::NOT_FOUND.into_response()
    }
}

static CHANNELS: LazyLock<RwLock<Vec<Arc<dyn Channel>>>> =
    LazyLock::new(|| RwLock::new(vec![Arc::new(Traced(Arc::new(WebChat))) as Arc<dyn Channel>]));

/// An adapter as the registry hands it out: every `send` is a
/// `channel.deliver` span that records the channel type and the number of
/// attachments only, never the recipient or the text.
struct Traced(Arc<dyn Channel>);

#[async_trait]
impl Channel for Traced {
    fn kind(&self) -> &'static str {
        self.0.kind()
    }
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn connected(&self) -> bool {
        self.0.connected()
    }
    fn verify(&self, query: &HashMap<String, String>) -> (u16, String) {
        self.0.verify(query)
    }
    async fn webhook(&self, headers: &HeaderMap, body: Bytes) -> Response {
        self.0.webhook(headers, body).await
    }
    async fn send(&self, channel_id: &str, msg: &Outbound) -> Result<String, String> {
        let span = octipus_core::telemetry::channel_deliver(
            self.0.kind(),
            u64::try_from(msg.attachments.len()).unwrap_or(u64::MAX),
        );
        let sent =
            tracing::Instrument::instrument(self.0.send(channel_id, msg), span.clone()).await;
        if sent.is_err() {
            octipus_core::telemetry::fail(&span, "DeliveryFailed");
        }
        sent
    }
    async fn typing(&self, channel_id: &str) {
        self.0.typing(channel_id).await;
    }
    async fn fetch_media(&self, url: &str) -> Result<Vec<u8>, String> {
        self.0.fetch_media(url).await
    }
    fn stop(&self) {
        self.0.stop();
    }
}

fn rank(kind: &str) -> usize {
    DISCOVERY_ORDER
        .iter()
        .position(|k| *k == kind)
        .unwrap_or(DISCOVERY_ORDER.len())
}

/// `umi.register(channel)`: replaces an adapter of the same type.
pub(crate) fn register(channel: Arc<dyn Channel>) {
    let mut all = CHANNELS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.retain(|c| c.kind() != channel.kind());
    all.push(Arc::new(Traced(channel)));
    all.sort_by_key(|c| rank(c.kind()));
}

/// `umi.unregister(type)`: the adapter is stopped.
pub(crate) fn unregister(kind: &str) {
    let mut all = CHANNELS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for c in all.iter().filter(|c| c.kind() == kind) {
        c.stop();
    }
    all.retain(|c| c.kind() != kind);
}

/// `umi.getChannel(type)`.
pub(crate) fn get(kind: &str) -> Option<Arc<dyn Channel>> {
    CHANNELS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|c| c.kind() == kind)
        .cloned()
}

/// `umi.getAllChannels().map(ch => ({ type, name, connected: ch.isConnected() }))`:
/// the rows of `/api/gateway/adapters` and `/api/health/channels`.
pub(crate) fn rows() -> Value {
    let all = CHANNELS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Value::Array(
        all.iter()
            .map(|c| json!({ "type": c.kind(), "name": c.name(), "connected": c.connected() }))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{Credential, Principal, User};
    use axum::Extension;

    struct Fake(&'static str, bool);

    #[async_trait]
    impl Channel for Fake {
        fn kind(&self) -> &'static str {
            self.0
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn connected(&self) -> bool {
            self.1
        }
        async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
            StatusCode::OK.into_response()
        }
    }

    #[tokio::test]
    async fn registry_keeps_discovery_order_and_reports_live_channel_health() {
        let channel_rows = |rows: &Value| {
            rows.as_array()
                .expect("channel rows")
                .iter()
                .filter(|row| {
                    matches!(
                        row["type"].as_str(),
                        Some("email" | "webchat" | "registry-test-last")
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            channel_rows(&rows()),
            vec![json!({ "type": "webchat", "name": "Web Chat", "connected": true })]
        );
        register(Arc::new(Fake("registry-test-last", false)));
        register(Arc::new(Fake("email", false)));
        register(Arc::new(Fake("email", true)));
        let principal = Principal {
            user: Some(User {
                id: "admin".into(),
                username: "admin".into(),
                is_admin: true,
                scopes: vec![],
                credential: Credential::Session { user_agent: None },
                actor_user_id: None,
            }),
            workspace: None,
        };
        let health = crate::routes::health::channels(Extension(principal.clone())).await;
        let gateway = crate::routes::gateway_routes::adapters(Extension(principal))
            .await
            .expect("gateway adapters");
        let expected = vec![
            json!({ "type": "email", "name": "Fake", "connected": true }),
            json!({ "type": "webchat", "name": "Web Chat", "connected": true }),
            json!({ "type": "registry-test-last", "name": "Fake", "connected": false }),
        ];
        assert_eq!(channel_rows(&health.body()["channels"]), expected);
        assert_eq!(channel_rows(&gateway.body()["adapters"]), expected);
        assert!(get("registry-test-last").is_some());
        unregister("registry-test-last");
        unregister("email");
        assert!(get("registry-test-last").is_none());
        assert_eq!(channel_rows(&rows()).len(), 1);
    }
}
