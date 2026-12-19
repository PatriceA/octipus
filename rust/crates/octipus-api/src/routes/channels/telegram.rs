//! The Telegram adapter (src/channels/telegram/index.ts) over the Bot API:
//! long-polling `getUpdates` for direct messages, `sendMessage` in 4096-unit
//! chunks with Node's Markdown / reply fallback on a 400.
//!
//! Groups follow the group-channel rules ([`group`], `telegram_group.rs`).
//!
//! Not ported (row f3d28736): listen/proactive posts, attachments (photo,
//! document, voice in and out) and reactions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

#[path = "telegram_group.rs"]
mod group;

use super::MAIN_THREAD;
use super::group as rules;
use super::inbound::{self, Inbound};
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
        if content.is_empty() {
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
            },
        )
        .await;
    }
}

/// A message's text, or a photo's or document's caption. The media itself
/// is not fetched (row f3d28736): a caption-less photo, document or voice
/// note is empty and never becomes a turn.
fn message_text(m: &Value) -> String {
    m.get("text")
        .or_else(|| m.get("caption"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[async_trait]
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
    async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
        StatusCode::NOT_FOUND.into_response()
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    async fn send(&self, channel_id: &str, msg: &Outbound) -> Result<String, String> {
        let chat: i64 = channel_id
            .parse()
            .map_err(|_| format!("Bad Telegram chat id {channel_id}"))?;
        let mut last = String::new();
        let group = self
            .group_chats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(channel_id);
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
    }

    async fn typing(&self, channel_id: &str) {
        if let Ok(chat) = channel_id.parse::<i64>() {
            let _ = self
                .call(
                    "sendChatAction",
                    &json!({ "chat_id": chat, "action": "typing" }),
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::message_text;

    /// KI #68: media is not fetched natively (row f3d28736); a photo or a
    /// document arrives as its caption only, and a caption-less photo or a
    /// voice note is empty, so it never becomes an empty turn.
    #[test]
    fn media_messages_carry_their_caption_only() {
        assert_eq!(message_text(&json!({"text": "hi"})), "hi");
        assert_eq!(
            message_text(&json!({"photo": [{"file_id": "p1"}], "caption": "receipt"})),
            "receipt"
        );
        assert_eq!(
            message_text(&json!({"document": {"file_id": "d1"}, "caption": "contract"})),
            "contract"
        );
        assert_eq!(message_text(&json!({"photo": [{"file_id": "p2"}]})), "");
        assert_eq!(message_text(&json!({"voice": {"file_id": "v1"}})), "");
    }
}
