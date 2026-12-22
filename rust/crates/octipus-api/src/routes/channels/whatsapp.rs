//! The `WhatsApp` adapter (src/channels/whatsapp/index.ts) over the Cloud
//! API: the webhook verification, the signed webhook of incoming messages,
//! and `messages` sends in 4096-unit chunks.
//!
//! Deviation: with an app secret configured, a webhook without an
//! `X-Hub-Signature-256` header is refused (403); Node processes it.
//!
//! Media in: an image, document, audio or video message carries its media
//! id, resolved through the Graph API to a download URL (fetched with the
//! access token, see [`super::media`]). Media out: bytes are uploaded
//! (`POST /{phone-number-id}/media`) and sent by id, a URL by link.
//!
//! Deviation: a spoken reply is uploaded as it is (no `toVoiceNote` OGG
//! conversion).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::inbound::{self, Inbound};
use super::media::{self, Attachment};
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

    /// `getMediaUrl`: a media id's download URL (`GET /{media-id}`).
    async fn media_url(&self, id: &str) -> Option<String> {
        let got = async {
            let res = self
                .http
                .get(format!("{}/{id}", self.base))
                .bearer_auth(&self.token)
                .send()
                .await
                .map_err(|e| e.without_url().to_string())?;
            if !res.status().is_success() {
                return Err(format!("Graph API error {}", res.status().as_u16()));
            }
            let v: Value = res.json().await.map_err(|e| e.without_url().to_string())?;
            Ok::<_, String>(v.get("url").and_then(Value::as_str).map(str::to_owned))
        };
        match got.await {
            Ok(url) => url,
            Err(error) => {
                tracing::error!(error, media_id = id, "Failed to get WhatsApp media URL");
                None
            }
        }
    }

    /// `uploadMedia`: bytes into `WhatsApp`'s media store, the id to send by.
    async fn upload(&self, a: &Attachment) -> Result<String, String> {
        let named = Attachment {
            filename: Some(a.filename.clone().unwrap_or_else(|| "file".into())),
            ..a.clone()
        };
        let (content_type, body) = media::multipart(
            &[("messaging_product", "whatsapp"), ("type", &a.mime_type)],
            ("file", &named),
        );
        let res = self
            .http
            .post(format!("{}/{}/media", self.base, self.phone_number_id))
            .bearer_auth(&self.token)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text().await.unwrap_or_default();
            return Err(format!(
                "WhatsApp media upload failed: {} {text}",
                status.as_u16()
            ));
        }
        let v: Value = res.json().await.unwrap_or(Value::Null);
        v.get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "WhatsApp media upload returned no id".into())
    }

    /// `sendMedia`.
    async fn send_media(&self, to: &str, a: &Attachment) -> Result<(), String> {
        let uploaded = match (&a.url, &a.data) {
            (Some(_), _) => None,
            (None, Some(_)) => Some(self.upload(a).await?),
            (None, None) => return Ok(()),
        };
        let mut object = match (&uploaded, &a.url) {
            (Some(id), _) => json!({ "id": id }),
            (None, url) => json!({ "link": url }),
        };
        let kind = match a.kind {
            "image" | "video" | "audio" => a.kind,
            _ => "document",
        };
        match kind {
            "image" if uploaded.is_none() => {
                if let Some(name) = &a.filename {
                    object["caption"] = json!(name);
                }
            }
            "document" => {
                if let Some(name) = &a.filename {
                    object["filename"] = json!(name);
                }
            }
            _ => {}
        }
        let payload = json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": to,
            "type": kind,
            kind: object,
        });
        let res = self
            .http
            .post(format!("{}/{}/messages", self.base, self.phone_number_id))
            .bearer_auth(&self.token)
            .json(&payload)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if res.status().is_success() {
            Ok(())
        } else {
            Err(format!("WhatsApp API error: {}", res.status().as_u16()))
        }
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
        let Some((content, media)) = message_parts(msg) else {
            return;
        };
        if content.is_empty() && media.is_none() {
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
        let mut attachments = Vec::new();
        if let Some(m) = media {
            attachments.push(Attachment {
                kind: m.kind,
                url: self.media_url(&m.id).await,
                data: None,
                mime_type: m.mime_type,
                filename: m.filename,
                voice: false,
            });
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
                attachments,
            },
        )
        .await;
    }
}

/// The media of an incoming message, before its URL is looked up.
#[derive(Debug, PartialEq, Eq)]
struct Media {
    kind: &'static str,
    id: String,
    mime_type: String,
    filename: Option<String>,
}

/// The text and media of an incoming message (`handleIncomingMessage`);
/// `None` for a reaction, which is dropped.
fn message_parts(msg: &Value) -> Option<(String, Option<Media>)> {
    let s = |p: &str| msg.pointer(p).and_then(Value::as_str).map(str::to_owned);
    let media = |kind: &'static str, key: &str, mime: &str| {
        s(&format!("/{key}/id")).map(|id| Media {
            kind,
            id,
            mime_type: s(&format!("/{key}/mime_type")).unwrap_or_else(|| mime.into()),
            filename: s(&format!("/{key}/filename")),
        })
    };
    Some(match s("/type").as_deref() {
        Some("text") => (s("/text/body").unwrap_or_default(), None),
        Some("image") => (
            s("/image/caption").unwrap_or_default(),
            media("image", "image", "image/jpeg"),
        ),
        Some("document") => (
            s("/document/caption").unwrap_or_default(),
            media("file", "document", "application/octet-stream"),
        ),
        Some("audio") => (String::new(), media("audio", "audio", "audio/ogg")),
        Some("video") => (String::new(), media("video", "video", "video/mp4")),
        Some("reaction") => return None,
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
            (c, None)
        }
        other => (
            format!(
                "[Unsupported message type: {}]",
                other.unwrap_or("undefined")
            ),
            None,
        ),
    })
}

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

    fn webhook<'a>(&'a self, headers: &'a HeaderMap, body: Bytes) -> BoxFuture<'a, Response> {
        Box::pin(async move {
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
        })
    }

    fn fetch_media<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async move { media::download(url, Some(&self.token)).await })
    }

    fn send<'a>(
        &'a self,
        channel_id: &'a str,
        msg: &'a Outbound,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            // Files first. One that cannot be sent (a format WhatsApp refuses, a
            // failed upload) never loses the reply: logged, the text goes out.
            for a in &msg.attachments {
                if let Err(err) = self.send_media(channel_id, a).await {
                    tracing::warn!(%err, kind = a.kind, filename = ?a.filename, "WhatsApp attachment could not be sent");
                }
            }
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
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KI #68: an image, document, audio or video message carries its media
    /// id (and the image's or document's caption); only a reaction is dropped.
    #[test]
    fn media_messages_carry_their_media_and_caption() {
        let msg = |v: Value| message_parts(&v);
        let (text, media) =
            msg(json!({"type": "image", "image": {"id": "m1", "caption": "receipt"}})).unwrap();
        assert_eq!(text, "receipt");
        assert_eq!(
            media,
            Some(Media {
                kind: "image",
                id: "m1".into(),
                mime_type: "image/jpeg".into(),
                filename: None
            })
        );
        let (text, media) = msg(json!({"type": "document", "document": {"id": "m2", "caption": "contract", "mime_type": "application/pdf", "filename": "c.pdf"}})).unwrap();
        assert_eq!(text, "contract");
        let media = media.unwrap();
        assert_eq!(
            (media.kind, media.filename.as_deref()),
            ("file", Some("c.pdf"))
        );
        let (text, media) = msg(json!({"type": "audio", "audio": {"id": "m4"}})).unwrap();
        assert_eq!(
            (text.as_str(), media.unwrap().mime_type.as_str()),
            ("", "audio/ogg")
        );
        assert_eq!(
            msg(json!({"type": "video", "video": {"id": "m5"}}))
                .unwrap()
                .1
                .unwrap()
                .kind,
            "video"
        );
        assert_eq!(msg(json!({"type": "reaction"})), None);
    }

    /// KI #68 media in and out against a fake Graph API: the media id
    /// resolves to a URL fetched with the access token; a reply's bytes are
    /// uploaded and sent by id before the text.
    #[tokio::test]
    async fn graph_media_is_downloaded_with_the_token_and_replies_upload_their_files() {
        use axum::extract::{Path, State};
        use axum::http::HeaderMap;
        use axum::routing::{get, post};
        use std::sync::Mutex;

        type Seen = Arc<Mutex<Vec<(String, String)>>>;
        let seen: Seen = Arc::default();
        let authed = |h: &HeaderMap| {
            h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer t")
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let me = base.clone();
        let app = axum::Router::new()
            .route(
                "/dl/{id}",
                get(move |h: HeaderMap, Path(id): Path<String>| async move {
                    if authed(&h) {
                        (StatusCode::OK, format!("bytes-of-{id}")).into_response()
                    } else {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                }),
            )
            .route(
                "/{id}",
                get(move |h: HeaderMap, Path(id): Path<String>| async move {
                    assert!(authed(&h));
                    axum::Json(json!({ "url": format!("{me}/dl/{id}") }))
                }),
            )
            .route(
                "/p/{what}",
                post(
                    |State(seen): State<Seen>, Path(what): Path<String>, body: Bytes| async move {
                        seen.lock()
                            .unwrap()
                            .push((what.clone(), String::from_utf8_lossy(&body).into_owned()));
                        if what == "media" {
                            axum::Json(json!({ "id": "up1" }))
                        } else {
                            axum::Json(json!({ "messages": [{ "id": "wamid.1" }] }))
                        }
                    },
                ),
            )
            .with_state(Arc::clone(&seen));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut w = wa(None);
        w.base = base.clone();

        let url = w.media_url("m9").await.unwrap();
        assert_eq!(url, format!("{base}/dl/m9"));
        assert_eq!(w.fetch_media(&url).await.unwrap(), b"bytes-of-m9");
        assert!(super::media::download(&url, None).await.is_err());

        let out = Outbound {
            content: "Here it is".into(),
            attachments: vec![Attachment {
                kind: "image",
                data: Some(b"PNGDATA".to_vec()),
                mime_type: "image/png".into(),
                filename: Some("chart.png".into()),
                ..Attachment::default()
            }],
            ..Outbound::default()
        };
        assert_eq!(w.send("4915", &out).await.unwrap(), "wamid.1");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert_eq!(seen[0].0, "media");
        assert!(
            seen[0].1.contains("filename=\"chart.png\"") && seen[0].1.contains("PNGDATA"),
            "{}",
            seen[0].1
        );
        let image: Value = serde_json::from_str(&seen[1].1).unwrap();
        assert_eq!(image["type"], "image");
        assert_eq!(image["image"], json!({ "id": "up1" }));
        let text: Value = serde_json::from_str(&seen[2].1).unwrap();
        assert_eq!(text["text"]["body"], "Here it is");
        server.abort();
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
