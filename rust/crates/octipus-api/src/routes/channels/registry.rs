//! The channel registry (`UnifiedMessageInterface` of
//! src/channels/interface.ts): the adapters this process registered, read by
//! `/api/gateway/adapters`, `/api/health/channels` and the channel webhooks.
//!
//! Node registers an adapter only when its `isEnabled(config)` holds (its
//! credentials are set), so an install without channel settings has the web
//! chat alone, which is what this registry starts with.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

/// `CHANNEL_MODULES` of src/channels/discovery.ts: the registration order.
const DISCOVERY_ORDER: [&str; 6] = ["email", "slack", "teams", "telegram", "webchat", "whatsapp"];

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
// Boxed futures by hand, not `async_trait`: its outlives bounds make rustc
// prove `AppState: Send + Sync` again for every method (over a second each).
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
    fn webhook<'a>(&'a self, headers: &'a HeaderMap, body: Bytes) -> BoxFuture<'a, Response>;
    /// `send(channelId, response)`: the platform's id of the last message.
    fn send<'a>(
        &'a self,
        _channel_id: &'a str,
        _msg: &'a Outbound,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move { Err(format!("{} cannot send messages", self.name())) })
    }
    /// `sendTyping(channelId)`; failures are ignored, as in Node.
    fn typing<'a>(&'a self, _channel_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {})
    }
    /// `downloadAttachment`: an inbound file's bytes (the adapter adds its
    /// credentials where the platform needs them).
    fn fetch_media<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move { super::media::download(url, None).await })
    }
    /// `disconnect()`.
    fn stop(&self) {}
}

/// The always-registered web chat: it only bridges this process's gateway.
struct WebChat;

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
    fn webhook<'a>(&'a self, _: &'a HeaderMap, _: Bytes) -> BoxFuture<'a, Response> {
        Box::pin(async move { StatusCode::NOT_FOUND.into_response() })
    }
}

static CHANNELS: LazyLock<RwLock<Vec<Arc<dyn Channel>>>> =
    LazyLock::new(|| RwLock::new(vec![Arc::new(WebChat) as Arc<dyn Channel>]));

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
    all.push(channel);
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
        fn webhook<'a>(&'a self, _: &'a HeaderMap, _: Bytes) -> BoxFuture<'a, Response> {
            Box::pin(async move { StatusCode::OK.into_response() })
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
