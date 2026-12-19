//! The `WhatsApp` adapter (src/channels/whatsapp/index.ts) over the Cloud
//! API: the webhook verification, the signed webhook of incoming messages,
//! and `messages` sends in 4096-unit chunks.
//!
//! Deviation: with an app secret configured, a webhook without an
//! `X-Hub-Signature-256` header is refused (403); Node processes it.
//!
//! Not ported (row f3d28736): media in and out (image, document, audio,
//! video), so such messages carry only their caption.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::inbound::{self, Inbound};
use super::registry::{Channel, Outbound};
use crate::AppState;

const MAX_LEN: usize = 4096;
const DEFAULT_VERIFY_TOKEN: &str = "octipus-whatsapp-verify";

pub(crate) struct WhatsApp {
    token: String,
    phone_number_id: String,
    verify_token: String,
    app_secret: Option<String>,
    base: String,
    http: reqwest::Client,
    state: Weak<AppState>,
    me: Weak<Self>,
}

fn text(status: u16, body: &str) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        [("content-type", "text/plain;charset=utf-8")],
        body.to_owned(),
    )
        .into_response()
}

impl WhatsApp {
    pub(crate) fn new(
        token: String,
        phone_number_id: String,
        verify_token: Option<String>,
        app_secret: Option<String>,
        base: Option<String>,
        state: Weak<AppState>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            token,
            phone_number_id,
            verify_token: verify_token
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| DEFAULT_VERIFY_TOKEN.into()),
            app_secret: app_secret.filter(|s| !s.is_empty()),
            base: base.unwrap_or_else(|| "https://graph.facebook.com/v21.0".into()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            state,
        })
    }

    /// `verifySignature(rawBody, header)`.
    fn signed(&self, body: &[u8], header: Option<&str>) -> bool {
        let Some(secret) = &self.app_secret else {
            return true;
        };
        let Some((alg, hex)) = header.and_then(|h| h.split_once('=')) else {
            return false;
        };
        if alg != "sha256" || hex.contains('=') {
            return false;
        }
        let Ok(mut mac) = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()) else {
            return false;
        };
        mac.update(body);
        let expected = mac.finalize().into_bytes();
        let provided: Option<Vec<u8>> = (0..hex.len() / 2)
            .map(|i| {
                hex.get(i * 2..i * 2 + 2)
                    .and_then(|b| u8::from_str_radix(b, 16).ok())
            })
            .collect();
        provided.is_some_and(|p| p.len() == expected.len() && bool::from(p.ct_eq(&expected)))
    }

    /// `sendTextMessage`.
    async fn send_text(
        &self,
        to: &str,
        body: &str,
        reply_to: Option<&str>,
    ) -> Result<String, String> {
        let mut payload = json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": to,
            "type": "text",
            "text": { "preview_url": true, "body": body },
        });
        if let Some(r) = reply_to {
            payload["context"] = json!({ "message_id": r });
        }
        let res = self
            .http
            .post(format!("{}/{}/messages", self.base, self.phone_number_id))
            .bearer_auth(&self.token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            tracing::error!(status = status.as_u16(), body, "WhatsApp API error");
            return Err(format!("WhatsApp API error: {} {body}", status.as_u16()));
        }
        let v: Value = res.json().await.unwrap_or(Value::Null);
        Ok(v.pointer("/messages/0/id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    async fn reply(&self, to: &str, body: &str) {
        if let Err(err) = self.send_text(to, body, None).await {
            tracing::warn!(%err, "WhatsApp reply failed");
        }
    }

    /// `processWebhook(body)`.
    async fn process(self: Arc<Self>, body: Value) {
        if body.get("object").and_then(Value::as_str) != Some("whatsapp_business_account") {
            return;
        }
        let list = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
        for entry in list(body.get("entry")) {
            for change in list(entry.get("changes")) {
                if change.get("field").and_then(Value::as_str) != Some("messages") {
                    continue;
                }
                let value = change.get("value").cloned().unwrap_or(Value::Null);
                for msg in list(value.get("messages")) {
                    Arc::clone(&self)
                        .incoming(&msg, value.get("contacts"))
                        .await;
                }
            }
        }
    }

    /// `handleIncomingMessage`.
    async fn incoming(self: Arc<Self>, msg: &Value, contacts: Option<&Value>) {
        let s = |p: &str| msg.pointer(p).and_then(Value::as_str).map(str::to_owned);
        let Some(from) = s("/from") else {
            return;
        };
        let name = contacts
            .and_then(Value::as_array)
            .and_then(|cs| {
                cs.iter()
                    .find(|c| c.get("wa_id").and_then(Value::as_str) == Some(from.as_str()))
            })
            .and_then(|c| c.pointer("/profile/name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(content) = message_text(msg) else {
            return;
        };
        if content.is_empty() {
            return;
        }
        let sent: f64 = msg
            .get("timestamp")
            .and_then(|t| {
                t.as_str()
                    .and_then(|s| s.parse().ok())
                    .or_else(|| t.as_f64())
            })
            .unwrap_or(f64::NAN);
        #[allow(clippy::cast_precision_loss)]
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        if now - sent > 60.0 {
            tracing::debug!(from, "Ignoring old/retried WhatsApp message");
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(db) = state.db() else {
            return;
        };
        let linked = match inbound::find_user(db, "whatsapp", &from).await {
            Ok(u) => u,
            Err(err) => {
                tracing::error!(%err, "WhatsApp user lookup failed");
                return;
            }
        };
        if content.starts_with("/link") {
            if linked.is_some() {
                self.reply(&from, inbound::ALREADY_LINKED).await;
                return;
            }
            match inbound::link_code(db, "whatsapp", &from, name.as_deref()).await {
                Ok(code) => self.reply(&from, &inbound::link_reply(&code)).await,
                Err(err) => tracing::error!(%err, "WhatsApp link code failed"),
            }
            return;
        }
        let Some(user) = linked else {
            tracing::info!(from, "New WhatsApp user - needs linking");
            self.reply(&from, inbound::WELCOME).await;
            return;
        };
        if content.starts_with("/start") {
            self.reply(&from, inbound::HELLO).await;
            return;
        }
        let me: Arc<dyn Channel> = self.clone();
        inbound::route(
            Arc::clone(&state),
            me,
            Inbound {
                chat: from,
                user,
                text: content,
                message_id: s("/id"),
            },
        )
        .await;
    }
}

/// The text of an incoming message (`handleIncomingMessage`); `None` for
/// audio, video and reactions, which are dropped.
fn message_text(msg: &Value) -> Option<String> {
    let s = |p: &str| msg.pointer(p).and_then(Value::as_str).map(str::to_owned);
    Some(match s("/type").as_deref() {
        Some("text") => s("/text/body").unwrap_or_default(),
        Some("image") => s("/image/caption").unwrap_or_default(),
        Some("document") => s("/document/caption").unwrap_or_default(),
        Some("audio" | "video" | "reaction") => return None,
        Some("location") => {
            let n = |p: &str| {
                msg.pointer(p)
                    .map_or_else(|| "undefined".into(), ToString::to_string)
            };
            let mut c = format!(
                "Location: {}, {}",
                n("/location/latitude"),
                n("/location/longitude")
            );
            if let Some(place) = s("/location/name").filter(|p| !p.is_empty()) {
                let _ = write!(c, " ({place})");
            }
            c
        }
        other => format!(
            "[Unsupported message type: {}]",
            other.unwrap_or("undefined")
        ),
    })
}

#[async_trait]
impl Channel for WhatsApp {
    fn kind(&self) -> &'static str {
        "whatsapp"
    }
    fn name(&self) -> &'static str {
        "WhatsApp"
    }
    fn connected(&self) -> bool {
        true
    }

    fn verify(&self, query: &HashMap<String, String>) -> (u16, String) {
        let mode = query.get("hub.mode").map(String::as_str);
        let token = query.get("hub.verify_token").map(String::as_str);
        if mode == Some("subscribe") && token == Some(self.verify_token.as_str()) {
            tracing::info!("WhatsApp webhook verified");
            return (200, query.get("hub.challenge").cloned().unwrap_or_default());
        }
        tracing::warn!(?mode, "WhatsApp webhook verification failed");
        (403, "Forbidden".into())
    }

    async fn webhook(&self, headers: &HeaderMap, body: Bytes) -> Response {
        let signature = headers
            .get("x-hub-signature-256")
            .and_then(|v| v.to_str().ok());
        if !self.signed(&body, signature) {
            tracing::warn!("WhatsApp webhook signature mismatch — rejecting");
            return text(403, "Forbidden");
        }
        let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
            return text(200, "OK");
        };
        if let Some(me) = self.me.upgrade() {
            tokio::spawn(async move { me.process(parsed).await });
        }
        text(200, "OK")
    }

    async fn send(&self, channel_id: &str, msg: &Outbound) -> Result<String, String> {
        if msg.content.is_empty() {
            return Ok(String::new());
        }
        let mut last = String::new();
        for chunk in inbound::split_message(&msg.content, MAX_LEN) {
            last = self
                .send_text(channel_id, &chunk, msg.reply_to.as_deref())
                .await?;
        }
        Ok(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KI #68: media is not fetched natively (row f3d28736); an image or
    /// document arrives as its caption only, audio and video are dropped,
    /// never forwarded as an empty turn.
    #[test]
    fn media_messages_carry_their_caption_only() {
        let msg = |v: Value| message_text(&v);
        assert_eq!(
            msg(json!({"type": "image", "image": {"id": "m1", "caption": "receipt"}})),
            Some("receipt".into())
        );
        assert_eq!(
            msg(json!({"type": "document", "document": {"id": "m2", "caption": "contract"}})),
            Some("contract".into())
        );
        assert_eq!(
            msg(json!({"type": "image", "image": {"id": "m3"}})),
            Some(String::new())
        );
        assert_eq!(msg(json!({"type": "audio", "audio": {"id": "m4"}})), None);
        assert_eq!(msg(json!({"type": "video", "video": {"id": "m5"}})), None);
    }

    fn wa(secret: Option<&str>) -> WhatsApp {
        WhatsApp {
            token: "t".into(),
            phone_number_id: "p".into(),
            verify_token: DEFAULT_VERIFY_TOKEN.into(),
            app_secret: secret.map(str::to_owned),
            base: String::new(),
            http: reqwest::Client::new(),
            state: Weak::new(),
            me: Weak::new(),
        }
    }

    #[test]
    fn signatures_and_verification() {
        let w = wa(Some("s3cret"));
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"s3cret").unwrap();
        mac.update(b"{}");
        let hex = mac
            .finalize()
            .into_bytes()
            .iter()
            .fold(String::new(), |mut h, b| {
                let _ = write!(h, "{b:02x}");
                h
            });
        assert!(w.signed(b"{}", Some(&format!("sha256={hex}"))));
        assert!(!w.signed(b"{} ", Some(&format!("sha256={hex}"))));
        assert!(!w.signed(b"{}", None));
        assert!(!w.signed(b"{}", Some(&format!("sha1={hex}"))));
        assert!(wa(None).signed(b"x", None));
        let q: HashMap<String, String> = [
            ("hub.mode", "subscribe"),
            ("hub.verify_token", DEFAULT_VERIFY_TOKEN),
            ("hub.challenge", "42"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        assert_eq!(w.verify(&q), (200, "42".into()));
        let mut bad = q.clone();
        bad.insert("hub.verify_token".into(), "no".into());
        assert_eq!(w.verify(&bad), (403, "Forbidden".into()));
    }
}
