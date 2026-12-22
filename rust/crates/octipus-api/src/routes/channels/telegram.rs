//! The Telegram adapter (src/channels/telegram/index.ts) over the Bot API:
//! long-polling `getUpdates` for direct messages, `sendMessage` in 4096-unit
//! chunks with Node's Markdown / reply fallback on a 400.
//!
//! Groups follow the group-channel rules ([`group`], `telegram_group.rs`).
//! A photo, document or voice note is resolved with `getFile` and handed to
//! [`super::media`]; a reply's files go out first (`sendPhoto`,
//! `sendDocument`, `sendAudio` / `sendVoice`, `sendVideo`).
//!
//! Deviation: a spoken reply goes out as a voice note only when it already
//! is OGG (no `toVoiceNote` conversion), otherwise as an audio file.
//!
//! Not ported: listen/proactive posts and reactions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

#[path = "telegram_group.rs"]
mod group;

use super::MAIN_THREAD;
use super::group as rules;
use super::inbound::{self, Inbound};
use super::media::{self, Attachment};
use super::registry::{Channel, Outbound};
use crate::AppState;

const MAX_LEN: usize = 4096;
const POLL_TIMEOUT_S: u64 = 25;

pub(crate) struct Telegram {
    token: String,
    base: String,
    allowed: HashSet<String>,
    connected: AtomicBool,
    stopped: AtomicBool,
    http: reqwest::Client,
    state: Weak<AppState>,
    /// `getMe`: the bot's id and username.
    me: Mutex<Option<(i64, Option<String>)>>,
    /// Members' names as last seen in groups.
    names: Mutex<HashMap<String, String>>,
    /// Enrolled groups seen since start: the bot's replies join their transcript.
    group_chats: Mutex<HashSet<String>>,
}

impl Telegram {
    pub(crate) fn new(
        token: String,
        allowed: HashSet<String>,
        base: Option<String>,
        state: Weak<AppState>,
    ) -> Arc<Self> {
        Arc::new(Self {
            token,
            base: base.unwrap_or_else(|| "https://api.telegram.org".into()),
            allowed,
            connected: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(POLL_TIMEOUT_S + 15))
                .build()
                .unwrap_or_default(),
            state,
            me: Mutex::default(),
            names: Mutex::default(),
            group_chats: Mutex::default(),
        })
    }

    /// Test seam: the `getMe` answer without polling.
    #[cfg(test)]
    pub(super) fn set_me(&self, id: i64, username: &str) {
        *self.me.lock().unwrap_or_else(PoisonError::into_inner) = Some((id, Some(username.into())));
    }

    fn me(&self) -> Option<(i64, Option<String>)> {
        self.me
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    fn name(&self, user: &str) -> Option<String> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(user)
            .cloned()
    }
    fn remember_name(&self, user: &str, name: String) {
        let mut n = self.names.lock().unwrap_or_else(PoisonError::into_inner);
        // ponytail: cleared at the cap instead of Node's LRU; names refill on the next message.
        if n.len() >= 5_000 {
            n.clear();
        }
        n.insert(user.to_owned(), name);
    }
    fn mark_group(&self, chat: &str) {
        self.group_chats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(chat.to_owned());
    }
    fn forget_group(&self, chat: &str) {
        self.group_chats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(chat);
    }

    /// One Bot API call: the `result`, or Telegram's error code and description.
    async fn call(&self, method: &str, body: &Value) -> Result<Value, (Option<i64>, String)> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let res = self.http.post(&url).json(body).send().await.map_err(|e| {
            (
                None,
                format!("Telegram {method} failed: {}", e.without_url()),
            )
        })?;
        Self::result(method, res).await
    }

    /// A Bot API upload (`InputFile`): `fields`, then the file as `field`.
    async fn upload(
        &self,
        method: &str,
        fields: &[(&str, &str)],
        field: &str,
        a: &Attachment,
    ) -> Result<Value, (Option<i64>, String)> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let (content_type, body) = media::multipart(fields, (field, a));
        let res = self
            .http
            .post(&url)
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                (
                    None,
                    format!("Telegram {method} failed: {}", e.without_url()),
                )
            })?;
        Self::result(method, res).await
    }

    async fn result(method: &str, res: reqwest::Response) -> Result<Value, (Option<i64>, String)> {
        let v: Value = res.json().await.map_err(|e| {
            (
                None,
                format!("Telegram {method} failed: {}", e.without_url()),
            )
        })?;
        if v.get("ok") == Some(&Value::Bool(true)) {
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
        let description = v
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        Err((
            v.get("error_code").and_then(Value::as_i64),
            format!(
                "Call to '{method}' failed! ({}: {description})",
                v.get("error_code")
                    .map_or_else(|| "?".into(), Value::to_string)
            ),
        ))
    }

    /// `extractAttachments`: the message's photo (largest size), document or
    /// voice note, by its `getFile` download URL.
    pub(super) async fn attachments(&self, m: &Value) -> Vec<Attachment> {
        let photo = m
            .get("photo")
            .and_then(Value::as_array)
            .and_then(|sizes| sizes.last());
        let document = m.get("document").filter(|d| d.is_object());
        let voice = m.get("voice").filter(|v| v.is_object());
        let mut out = Vec::new();
        for (kind, item, mime) in [
            ("image", photo, Some("image/jpeg")),
            ("file", document, None),
            ("audio", voice, None),
        ] {
            let Some(item) = item else {
                continue;
            };
            let Some(id) = item.get("file_id").and_then(Value::as_str) else {
                continue;
            };
            let path = match self.call("getFile", &json!({ "file_id": id })).await {
                Ok(file) => file
                    .get("file_path")
                    .and_then(Value::as_str)
                    .filter(|p| safe_file_path(p))
                    .map(str::to_owned),
                Err((_, err)) => {
                    tracing::warn!(%err, "Telegram getFile failed");
                    None
                }
            };
            let Some(path) = path else {
                continue;
            };
            let declared = item.get("mime_type").and_then(Value::as_str);
            out.push(Attachment {
                kind,
                url: Some(format!("{}/file/bot{}/{path}", self.base, self.token)),
                data: None,
                mime_type: mime
                    .or(declared)
                    .unwrap_or(if kind == "audio" {
                        "audio/ogg"
                    } else {
                        "application/octet-stream"
                    })
                    .to_owned(),
                filename: item
                    .get("file_name")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                voice: false,
            });
        }
        out
    }

    /// `sendAttachment`: bytes are uploaded, a URL is sent by reference.
    async fn send_attachment(
        &self,
        chat: i64,
        a: &Attachment,
        reply_to: Option<&str>,
        thread: Option<&str>,
    ) -> Result<(), String> {
        let ogg = a.mime_type.starts_with("audio/ogg") || a.mime_type.starts_with("audio/opus");
        let (method, field) = match a.kind {
            "image" => ("sendPhoto", "photo"),
            "audio" if a.voice && ogg && a.data.is_some() => ("sendVoice", "voice"),
            "audio" => ("sendAudio", "audio"),
            "video" => ("sendVideo", "video"),
            _ => ("sendDocument", "document"),
        };
        let chat_id = chat.to_string();
        let reply = reply_to.filter(|r| r.parse::<i64>().is_ok());
        let thread = thread.filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()));
        if let Some(url) = a.url.as_deref() {
            let mut body = json!({ "chat_id": chat, field: url });
            if let Some(r) = reply.and_then(|r| r.parse::<i64>().ok()) {
                body["reply_to_message_id"] = json!(r);
            }
            if let Some(t) = thread.and_then(|t| t.parse::<i64>().ok()) {
                body["message_thread_id"] = json!(t);
            }
            if field == "document"
                && let Some(name) = &a.filename
            {
                body["caption"] = json!(name);
            }
            return self.call(method, &body).await.map(drop).map_err(|(_, e)| e);
        }
        // A video goes only by URL, as in Node.
        if a.data.is_none() || field == "video" {
            return Ok(());
        }
        let mut fields = vec![("chat_id", chat_id.as_str())];
        if let Some(r) = reply {
            fields.push(("reply_to_message_id", r));
        }
        if let Some(t) = thread {
            fields.push(("message_thread_id", t));
        }
        let named;
        let file = if a.filename.is_none() {
            named = Attachment {
                filename: Some(
                    match field {
                        "photo" => "image.png",
                        "voice" => "reply.ogg",
                        _ => "file",
                    }
                    .into(),
                ),
                ..a.clone()
            };
            &named
        } else {
            a
        };
        self.upload(method, &fields, field, file)
            .await
            .map(drop)
            .map_err(|(_, e)| e)
    }

    async fn reply(&self, chat: &str, text: &str) {
        if let Err(err) = self.send(chat, &Outbound::text(text)).await {
            tracing::warn!(%err, "Telegram reply failed");
        }
    }

    /// The polling loop (`bot.start()`), until [`Channel::stop`].
    pub(crate) async fn poll(self: Arc<Self>) {
        let mut offset: i64 = 0;
        let mut backoff = Duration::from_secs(1);
        while !self.stopped.load(Ordering::Acquire) {
            if !self.connected.load(Ordering::Acquire) {
                match self.call("getMe", &json!({})).await {
                    Ok(me) => {
                        tracing::info!(username = ?me.get("username"), "Telegram bot started");
                        if let Some(id) = me.get("id").and_then(Value::as_i64) {
                            let name = me
                                .get("username")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            *self.me.lock().unwrap_or_else(PoisonError::into_inner) =
                                Some((id, name));
                        }
                        self.connected.store(true, Ordering::Release);
                    }
                    Err((_, err)) => {
                        tracing::error!(%err, "Telegram polling failed — check that the bot token is valid");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(Duration::from_mins(1));
                        continue;
                    }
                }
            }
            let updates = self
                .call(
                    "getUpdates",
                    &json!({ "offset": offset, "timeout": POLL_TIMEOUT_S, "allowed_updates": ["message"] }),
                )
                .await;
            match updates {
                Ok(Value::Array(list)) => {
                    backoff = Duration::from_secs(1);
                    for u in list {
                        if let Some(id) = u.get("update_id").and_then(Value::as_i64) {
                            offset = offset.max(id + 1);
                        }
                        if let Some(m) = u.get("message").cloned() {
                            let me = Arc::clone(&self);
                            tokio::spawn(async move { me.handle(m).await });
                        }
                    }
                }
                Ok(_) => {}
                Err((_, err)) => {
                    tracing::warn!(%err, "Telegram getUpdates failed");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_mins(1));
                }
            }
        }
        self.connected.store(false, Ordering::Release);
    }

    /// `handleMessage` for a direct chat.
    pub(super) async fn handle(self: Arc<Self>, m: Value) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let chat_type = m
            .pointer("/chat/type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if m.get("migrate_to_chat_id").is_some() {
            group::migrate(&self, &state, &m).await;
            return;
        }
        if group::is_group_chat(&m) {
            group::handle(self, state, m).await;
            return;
        }
        if chat_type != "private" {
            return;
        }
        let num = |p: &str| m.pointer(p).and_then(Value::as_i64).map(|n| n.to_string());
        let (Some(user), Some(chat)) = (num("/from/id"), num("/chat/id")) else {
            return;
        };
        let name = m
            .pointer("/from/username")
            .or_else(|| m.pointer("/from/first_name"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if !self.allowed.is_empty() && !self.allowed.contains(&user) {
            tracing::warn!(user, "Unauthorized Telegram user");
            self.reply(&chat, "You are not authorized to use this bot.")
                .await;
            return;
        }
        let content = message_text(&m);
        let Ok(db) = state.db() else {
            return;
        };
        if content.starts_with("/link") {
            match inbound::link_code(db, "telegram", &user, name.as_deref()).await {
                Ok(code) => self.reply(&chat, &inbound::link_reply(&code)).await,
                Err(err) => tracing::error!(%err, "Telegram link code failed"),
            }
            return;
        }
        let linked = match inbound::find_user(db, "telegram", &user).await {
            Ok(u) => u,
            Err(err) => {
                tracing::error!(%err, "Telegram user lookup failed");
                return;
            }
        };
        let Some(linked) = linked else {
            tracing::info!(user, "New Telegram user - needs linking");
            self.reply(&chat, inbound::WELCOME).await;
            return;
        };
        if content.starts_with('/') {
            let cmd = content
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_lowercase();
            if cmd == "/start" {
                self.reply(&chat, inbound::HELLO).await;
                return;
            }
        }
        let attachments = self.attachments(&m).await;
        if content.is_empty() && attachments.is_empty() {
            return;
        }
        let me: Arc<dyn Channel> = self.clone();
        inbound::route(
            state,
            me,
            Inbound {
                chat,
                user: linked,
                text: content,
                message_id: num("/message_id"),
                attachments,
            },
        )
        .await;
    }
}

/// Telegram's `file_path` is server-controlled and goes into the download
/// URL: only the shape Telegram serves, never a `..` segment.
fn safe_file_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains("..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_.-".contains(&b))
}

/// A message's text, or a photo's or document's caption (the media itself
/// comes from [`Telegram::attachments`]).
fn message_text(m: &Value) -> String {
    m.get("text")
        .or_else(|| m.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

impl Channel for Telegram {
    fn kind(&self) -> &'static str {
        "telegram"
    }
    fn name(&self) -> &'static str {
        "Telegram"
    }
    fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }
    fn webhook<'a>(&'a self, _: &'a HeaderMap, _: Bytes) -> BoxFuture<'a, Response> {
        Box::pin(async move { StatusCode::NOT_FOUND.into_response() })
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    fn send<'a>(
        &'a self,
        channel_id: &'a str,
        msg: &'a Outbound,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let chat: i64 = channel_id
                .parse()
                .map_err(|_| format!("Bad Telegram chat id {channel_id}"))?;
            let mut last = String::new();
            let group = self
                .group_chats
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(channel_id);
            // Files first. One that cannot be sent (too large, a format Telegram
            // refuses) never loses the reply: logged, and the text goes out.
            for a in &msg.attachments {
                if let Err(err) = self
                    .send_attachment(chat, a, msg.reply_to.as_deref(), msg.thread_id.as_deref())
                    .await
                {
                    tracing::warn!(%err, kind = a.kind, filename = ?a.filename, "Telegram attachment could not be sent");
                }
            }
            if msg.content.is_empty() && !msg.attachments.is_empty() {
                return Ok(last);
            }
            for (i, chunk) in inbound::split_message(&msg.content, MAX_LEN)
                .into_iter()
                .enumerate()
            {
                let mut body = json!({ "chat_id": chat, "text": &chunk, "parse_mode": "Markdown" });
                if let Some(t) = msg
                    .thread_id
                    .as_deref()
                    .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                {
                    body["message_thread_id"] = json!(t.parse::<i64>().unwrap_or_default());
                }
                if i == 0
                    && let Some(r) = msg.reply_to.as_deref().and_then(|r| r.parse::<i64>().ok())
                {
                    body["reply_to_message_id"] = json!(r);
                }
                let sent = match self.call("sendMessage", &body).await {
                    Ok(v) => v,
                    Err((Some(400), err)) => {
                        if let Some(o) = body.as_object_mut() {
                            o.remove("reply_to_message_id");
                            if err.contains("can't parse entities") {
                                o.remove("parse_mode");
                            }
                        }
                        self.call("sendMessage", &body).await.map_err(|(_, e)| e)?
                    }
                    Err((_, err)) => return Err(err),
                };
                last = sent
                    .get("message_id")
                    .map(Value::to_string)
                    .unwrap_or_default();
                if group {
                    // One entry per message, so a reply to any part is found as the bot's.
                    rules::record(
                        "telegram",
                        channel_id,
                        msg.thread_id.as_deref().unwrap_or(MAIN_THREAD),
                        rules::Buffered {
                            id: last.clone(),
                            author: "Octipus".into(),
                            author_id: Some(rules::BUFFER_BOT_ID.into()),
                            text: chunk.clone(),
                            at: chrono::Utc::now()
                                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                                .to_string(),
                            addressed: false,
                        },
                    );
                }
            }
            Ok(last)
        })
    }

    fn typing<'a>(&'a self, channel_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(chat) = channel_id.parse::<i64>() {
                let _ = self
                    .call(
                        "sendChatAction",
                        &json!({ "chat_id": chat, "action": "typing" }),
                    )
                    .await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, Weak};

    use axum::body::Bytes;
    use axum::extract::{Path, State};
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    use super::{Attachment, Channel, Outbound, Telegram, message_text, safe_file_path};

    #[test]
    fn captions_are_the_text_and_file_paths_are_checked() {
        assert_eq!(message_text(&json!({"text": "hi"})), "hi");
        assert_eq!(
            message_text(&json!({"photo": [{"file_id": "p1"}], "caption": "receipt"})),
            "receipt"
        );
        assert_eq!(message_text(&json!({"voice": {"file_id": "v1"}})), "");
        assert!(safe_file_path("photos/file_1.jpg"));
        assert!(!safe_file_path("../etc/passwd"));
        assert!(!safe_file_path("a b"));
        assert!(!safe_file_path(""));
    }

    type Calls = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// KI #68 media in and out against a fake Bot API: a photo (largest
    /// size), document and voice note resolve through `getFile` to
    /// downloadable URLs (a traversal path is refused); a reply's bytes go
    /// out with `sendPhoto` before the text.
    #[tokio::test]
    async fn media_messages_resolve_their_files_and_replies_send_theirs() {
        let calls: Calls = Arc::default();
        let app = axum::Router::new()
            .route(
                "/file/{bot}/{*path}",
                get(|Path((bot, path)): Path<(String, String)>| async move {
                    assert_eq!(bot, "botTOKEN");
                    format!("content of {path}")
                }),
            )
            .route(
                "/{bot}/{method}",
                post(
                    |State(calls): State<Calls>,
                     Path((_bot, method)): Path<(String, String)>,
                     body: Bytes| async move {
                        calls.lock().unwrap().push((method.clone(), body.to_vec()));
                        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let result = match (method.as_str(), parsed["file_id"].as_str()) {
                            ("getFile", Some("bad")) => json!({ "file_path": "../../secret" }),
                            ("getFile", Some(id)) => {
                                json!({ "file_path": format!("files/{id}.bin") })
                            }
                            _ => json!({ "message_id": 9 }),
                        };
                        axum::Json(json!({ "ok": true, "result": result }))
                    },
                ),
            )
            .with_state(Arc::clone(&calls));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tg = Telegram::new(
            "TOKEN".into(),
            std::collections::HashSet::default(),
            Some(base),
            Weak::new(),
        );

        let m = json!({
            "photo": [{ "file_id": "small" }, { "file_id": "large" }],
            "document": { "file_id": "doc", "mime_type": "application/pdf", "file_name": "a.pdf" },
            "voice": { "file_id": "bad" },
        });
        let found = tg.attachments(&m).await;
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            (found[0].kind, found[0].mime_type.as_str()),
            ("image", "image/jpeg")
        );
        assert_eq!(
            (found[1].kind, found[1].filename.as_deref()),
            ("file", Some("a.pdf"))
        );
        let photo = tg
            .fetch_media(found[0].url.as_deref().unwrap())
            .await
            .unwrap();
        assert_eq!(photo, b"content of files/large.bin");
        let voice = tg
            .attachments(&json!({ "voice": { "file_id": "v1", "mime_type": "audio/ogg" } }))
            .await;
        assert_eq!(
            (voice[0].kind, voice[0].mime_type.as_str()),
            ("audio", "audio/ogg")
        );

        calls.lock().unwrap().clear();
        let out = Outbound {
            content: "Your chart".into(),
            reply_to: Some("5".into()),
            attachments: vec![Attachment {
                kind: "image",
                data: Some(b"PNGDATA".to_vec()),
                mime_type: "image/png".into(),
                ..Attachment::default()
            }],
            ..Outbound::default()
        };
        tg.send("42", &out).await.unwrap();
        let calls = calls.lock().unwrap();
        let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(methods, ["sendPhoto", "sendMessage"]);
        let upload = String::from_utf8_lossy(&calls[0].1);
        assert!(upload.contains("name=\"chat_id\"\r\n\r\n42"), "{upload}");
        assert!(
            upload.contains("name=\"reply_to_message_id\"\r\n\r\n5"),
            "{upload}"
        );
        assert!(
            upload.contains("name=\"photo\"; filename=\"image.png\"") && upload.contains("PNGDATA"),
            "{upload}"
        );
        server.abort();
    }
}
