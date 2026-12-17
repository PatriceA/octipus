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
const DISCOVERY_ORDER: [&str; 6] = ["email", "slack", "teams", "telegram", "webchat", "whatsapp"];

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
    LazyLock::new(|| RwLock::new(vec![Arc::new(WebChat) as Arc<dyn Channel>]));

fn rank(kind: &str) -> usize {
    DISCOVERY_ORDER
        .iter()
        .position(|k| *k == kind)
        .unwrap_or(DISCOVERY_ORDER.len())
}

/// `umi.register(channel)`: replaces an adapter of the same type.
// ponytail: no adapter registers yet (row f3d28736 owns them); the
// webhooks and channel rows already read through here.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) fn register(channel: Arc<dyn Channel>) {
    let mut all = CHANNELS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    all.retain(|c| c.kind() != channel.kind());
    all.push(channel);
    all.sort_by_key(|c| rank(c.kind()));
}

/// `umi.unregister(type)`.
#[cfg(test)]
fn unregister(kind: &str) {
    CHANNELS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|c| c.kind() != kind);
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

    struct Fake(&'static str);

    #[async_trait]
    impl Channel for Fake {
        fn kind(&self) -> &'static str {
            self.0
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn connected(&self) -> bool {
            false
        }
        async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
            StatusCode::OK.into_response()
        }
    }

    #[test]
    fn registry_keeps_discovery_order_and_replaces_by_type() {
        assert_eq!(
            rows(),
            json!([{ "type": "webchat", "name": "Web Chat", "connected": true }])
        );
        register(Arc::new(Fake("whatsapp")));
        register(Arc::new(Fake("email")));
        register(Arc::new(Fake("email")));
        let kinds: Vec<String> = rows()
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["type"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds, ["email", "webchat", "whatsapp"]);
        assert!(get("whatsapp").is_some());
        unregister("whatsapp");
        unregister("email");
        assert!(get("whatsapp").is_none());
        assert_eq!(rows().as_array().unwrap().len(), 1);
    }
}
