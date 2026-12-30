//! The Slack adapter (src/channels/slack/index.ts): Socket Mode for direct
//! messages, channel (group) messages and reactions ([`group`]) and the
//! `/link` command, `chat.postMessage` (one `mrkdwn` section) for sends.
//! Shared files arrive by `url_private` (fetched with the bot token, see
//! [`super::media`]); a reply's bytes are uploaded into the same thread
//! (`files.getUploadURLExternal` + `files.completeUploadExternal`).
//!
//! Through the hosted relay's shared Slack app (`relay.slack`) the same
//! adapter runs without Socket Mode: the relay token stands in for the bot
//! token, Web API calls go to the relay, which adds the workspace's bot
//! token, and events come as `slack` rows of the relay poll
//! ([`relayed_frame`]).
//!
//! Not ported: `sendPrivate`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as Ws;

use super::group as rules;
use super::inbound::{self, Inbound};
use super::media::{self, Attachment};
use super::registry::{Channel, Outbound};
use crate::AppState;

#[path = "slack_group.rs"]
mod group;

const WELCOME: &str =
    "Welcome! Type `link` to get a link code, then enter it in the web UI to connect your account.";

pub(crate) struct Slack {
    bot_token: String,
    app_token: String,
    base: String,
    connected: AtomicBool,
    stopped: AtomicBool,
    http: reqwest::Client,
    state: Weak<AppState>,
    /// `auth.test`: the bot's user id and bot id, learned once connected.
    me: OnceLock<(String, Option<String>)>,
    /// Display names looked up so far (`users.info` is rate limited).
    names: Mutex<HashMap<String, String>>,
    /// Channels in listen or proactive mode (their transcript is kept).
    listening: Mutex<HashSet<String>>,
    /// The relay's file endpoint (`<relay>/slack/file`) when running through
    /// the hosted relay: shared files are fetched there, not from Slack.
    relay_files: Option<String>,
}

/// The adapter on the relay's shared app, which [`relayed_frame`] feeds.
static RELAYED: Mutex<Option<Weak<Slack>>> = Mutex::new(None);

/// Envelope ids handled lately: a row the relay hands out again (after a
/// crash before its acknowledgement) is not handled twice.
// ponytail: the last 1000 ids, in memory; a restart forgets them (the relay
// still drops Slack's own retries).
static SEEN: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const SEEN_MAX: usize = 1000;

fn relayed() -> Option<Arc<Slack>> {
    RELAYED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade)
}

/// One `slack` row of the hosted relay poll: a Socket Mode style envelope,
/// handled as one from the socket. `false` when the adapter is not running
/// on the relay, so the caller decides whether the row waits.
pub(crate) fn relayed_frame(frame: &Value) -> bool {
    let Some(me) = relayed() else {
        return false;
    };
    let Some(id) = frame.get("envelope_id").and_then(Value::as_str) else {
        tracing::warn!("hosted relay: Slack message without envelope id ignored");
        return true;
    };
    {
        let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.iter().any(|s| s == id) {
            tracing::info!("hosted relay: Slack message handled already; skipped");
            return true;
        }
        if seen.len() >= SEEN_MAX {
            seen.pop_front();
        }
        seen.push_back(id.to_owned());
    }
    let frame = frame.clone();
    tokio::spawn(async move {
        // Group channels need the bot's id before the first event.
        me.load_identity().await;
        me.envelope(&frame);
    });
    true
}

/// Whether a workspace is linked to this install at the relay (`auth.test`
/// answers); `None` when the adapter does not run on the relay.
pub(crate) async fn relayed_linked() -> Option<bool> {
    let me = relayed()?;
    let linked = me.api(&me.bot_token, "auth.test", &json!({})).await.is_ok();
    if linked {
        me.load_identity().await;
    }
    Some(linked)
}

/// A 1:1 direct message (no `channel_type`, or `im`); everything else is a
/// group conversation.
fn is_direct(ev: &Value) -> bool {
    ev.get("channel_type")
        .and_then(Value::as_str)
        .is_none_or(|t| t == "im")
}

/// The files of a message event (`message.files`), by `url_private`.
fn files_of(ev: &Value) -> Vec<Attachment> {
    ev.get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let url = f.get("url_private").and_then(Value::as_str)?;
            let mime = f
                .get("mimetype")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(Attachment {
                kind: media::kind_of(mime),
                url: Some(url.to_owned()),
                data: None,
                mime_type: mime.to_owned(),
                filename: f.get("name").and_then(Value::as_str).map(str::to_owned),
                voice: false,
            })
        })
        .collect()
}

/// `<@U123>` mentions removed, then trimmed.
#[expect(clippy::expect_used, reason = "static pattern")]
fn strip_mentions(text: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)<@[A-Z0-9]+>").expect("static regex"));
    RE.replace_all(text, "").trim().to_owned()
}

impl Slack {
    pub(crate) fn new(
        bot_token: String,
        app_token: String,
        base: Option<String>,
        state: Weak<AppState>,
    ) -> Arc<Self> {
        Arc::new(Self::build(bot_token, app_token, base, None, state))
    }

    /// The adapter on the hosted relay's shared app: `base` is `<relay>/slack`.
    pub(crate) fn relayed(relay_token: String, base: &str, state: Weak<AppState>) -> Arc<Self> {
        let me = Arc::new(Self::build(
            relay_token,
            String::new(),
            Some(format!("{base}/api")),
            Some(format!("{base}/file")),
            state,
        ));
        *RELAYED.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(&me));
        me
    }

    fn build(
        bot_token: String,
        app_token: String,
        base: Option<String>,
        relay_files: Option<String>,
        state: Weak<AppState>,
    ) -> Self {
        Self {
            bot_token,
            app_token,
            base: base.unwrap_or_else(|| "https://slack.com/api".into()),
            connected: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            state,
            me: OnceLock::new(),
            names: Mutex::default(),
            listening: Mutex::default(),
            relay_files,
        }
    }

    fn me(&self) -> Option<(String, Option<String>)> {
        self.me.get().cloned()
    }

    fn cached_name(&self, user: &str) -> Option<String> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(user)
            .cloned()
    }

    fn listen(&self, chat: &str) {
        self.listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(chat.to_owned());
    }

    /// Stops keeping `chat`'s transcript; `true` when it was kept.
    fn unlisten(&self, chat: &str) -> bool {
        self.listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(chat)
    }

    /// `loadBotIdentity`: without the bot's id no channel message counts as a
    /// mention, so group channels stay silent — said loudly.
    async fn load_identity(&self) {
        if self.me.get().is_some() {
            return;
        }
        match self.api(&self.bot_token, "auth.test", &json!({})).await {
            Ok(v) => {
                if let Some(u) = v.get("user_id").and_then(Value::as_str) {
                    let bot = v.get("bot_id").and_then(Value::as_str).map(str::to_owned);
                    let _ = self.me.set((u.to_owned(), bot));
                } else {
                    tracing::error!(
                        "Slack auth.test returned no user_id — group channels will not respond to mentions"
                    );
                }
            }
            Err(err) => tracing::error!(
                %err,
                "Slack auth.test failed — group channels will not respond to mentions"
            ),
        }
    }

    async fn api(&self, token: &str, method: &str, body: &Value) -> Result<Value, String> {
        let v: Value = self
            .http
            .post(format!("{}/{method}", self.base))
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        if self.relay_files.is_some() {
            // Through the relay, "connected" means a workspace is linked.
            let unlinked = v.get("error").and_then(Value::as_str) == Some("not_authed");
            self.connected.store(!unlinked, Ordering::Release);
        }
        if v.get("ok") == Some(&Value::Bool(true)) {
            Ok(v)
        } else {
            Err(format!(
                "An API error occurred: {}",
                v.get("error").and_then(Value::as_str).unwrap_or("unknown")
            ))
        }
    }

    /// A Web API call with a form body (the upload methods take no JSON).
    async fn form_api(&self, method: &str, form: &[(&str, &str)]) -> Result<Value, String> {
        let v: Value = self
            .http
            .post(format!("{}/{method}", self.base))
            .bearer_auth(&self.bot_token)
            .form(form)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?
            .json()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if v.get("ok") == Some(&Value::Bool(true)) {
            Ok(v)
        } else {
            Err(format!(
                "An API error occurred: {}",
                v.get("error").and_then(Value::as_str).unwrap_or("unknown")
            ))
        }
    }

    /// `files.uploadV2`: the bytes into `channel` (and `thread`).
    async fn upload(
        &self,
        channel: &str,
        thread: Option<&str>,
        a: &Attachment,
    ) -> Result<(), String> {
        let data = a.data.as_deref().unwrap_or_default();
        let name = a.filename.clone().unwrap_or_else(|| {
            match a.kind {
                "image" => "image.png",
                "audio" => "audio.mp3",
                _ => "file",
            }
            .into()
        });
        let length = data.len().to_string();
        let slot = self
            .form_api(
                "files.getUploadURLExternal",
                &[("filename", &name), ("length", &length)],
            )
            .await?;
        let (Some(url), Some(id)) = (
            slot.get("upload_url").and_then(Value::as_str),
            slot.get("file_id").and_then(Value::as_str),
        ) else {
            return Err("Slack gave no upload URL".into());
        };
        let put = self
            .http
            .post(url)
            .body(data.to_vec())
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !put.status().is_success() {
            return Err(format!("Slack upload failed ({})", put.status().as_u16()));
        }
        let files = json!([{ "id": id, "title": name }]).to_string();
        let mut form = vec![("files", files.as_str()), ("channel_id", channel)];
        if let Some(t) = thread {
            form.push(("thread_ts", t));
        }
        self.form_api("files.completeUploadExternal", &form)
            .await
            .map(drop)
    }

    async fn user_name(&self, user: &str) -> String {
        if let Some(name) = self.cached_name(user) {
            return name;
        }
        let found = match self
            .api(&self.bot_token, "users.info", &json!({ "user": user }))
            .await
        {
            Ok(v) => ["/user/real_name", "/user/name"].iter().find_map(|p| {
                v.pointer(p)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            }),
            Err(_) => None,
        };
        match found {
            Some(name) => {
                self.names
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(user.to_owned(), name.clone());
                name
            }
            None => user.to_owned(),
        }
    }

    /// `linkReplyText`.
    async fn link_text(&self, user: &str) -> Result<String, String> {
        let state = self.state.upgrade().ok_or("shutting down")?;
        let db = state.db().map_err(|e| e.to_string())?;
        if inbound::find_user(db, "slack", user)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Ok(inbound::ALREADY_LINKED.into());
        }
        let name = self.user_name(user).await;
        let code = inbound::link_code(db, "slack", user, Some(&name)).await?;
        Ok(format!(
            "Your link code: *{code}*\nEnter it at Settings → Channels within 5 minutes."
        ))
    }

    async fn say(&self, channel: &str, text: &str, thread: Option<&str>) {
        let msg = Outbound {
            content: text.into(),
            thread_id: thread.map(str::to_owned),
            reply_to: None,
            attachments: Vec::new(),
        };
        if let Err(err) = self.send(channel, &msg).await {
            tracing::warn!(%err, "Slack reply failed");
        }
    }

    /// Notes whose direct message `channel` is, from a message Slack sent:
    /// only `im` events with a `ts`, so not the ones `/steer` makes up, which
    /// can come from a chat between two people.
    async fn note_dm(&self, ev: &Value, user: &str, channel: &str) {
        let real = ev.get("ts").is_some()
            && ev.get("channel_type").and_then(Value::as_str) == Some("im")
            && channel.starts_with('D');
        if let Some(state) = self.state.upgrade()
            && let Ok(db) = state.db()
            && real
            && let Err(err) = super::delivery::remember_slack_dm(db, channel, user).await
        {
            tracing::warn!(%err, "Slack: the direct message was not noted");
        }
    }

    /// One `message` event (`app.message` + `handleMessage`): channels,
    /// private channels and group DMs follow the group-channel rules; only
    /// 1:1 DMs take the direct path.
    async fn message(self: Arc<Self>, ev: Value) {
        let s = |k: &str| ev.get(k).and_then(Value::as_str).map(str::to_owned);
        if ev.get("bot_id").is_some() || s("subtype").as_deref() == Some("bot_message") {
            return;
        }
        if !is_direct(&ev) {
            if let Some(state) = self.state.upgrade() {
                group::handle(self, state, ev).await;
            }
            return;
        }
        let (Some(user), Some(channel)) = (s("user"), s("channel")) else {
            return;
        };
        self.note_dm(&ev, &user, &channel).await;
        let thread = s("thread_ts");
        let text = strip_mentions(&s("text").unwrap_or_default());
        if text.eq_ignore_ascii_case("link") {
            match self.link_text(&user).await {
                Ok(t) => self.say(&channel, &t, thread.as_deref()).await,
                Err(err) => tracing::error!(%err, "Slack link code failed"),
            }
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(db) = state.db() else {
            return;
        };
        let linked = match inbound::find_user(db, "slack", &user).await {
            Ok(u) => u,
            Err(err) => {
                tracing::error!(%err, "Slack user lookup failed");
                return;
            }
        };
        let Some(linked) = linked else {
            tracing::info!(user, "New Slack user - needs linking");
            self.say(&channel, WELCOME, thread.as_deref()).await;
            return;
        };
        let attachments = files_of(&ev);
        if text.is_empty() && attachments.is_empty() {
            return;
        }
        let me: Arc<dyn Channel> = self.clone();
        inbound::route(
            Arc::clone(&state),
            me,
            Inbound {
                chat: channel,
                user: linked,
                text,
                message_id: s("ts"),
                // The parent of the thread this is written in.
                in_reply_to: s("thread_ts").filter(|t| Some(t) != s("ts").as_ref()),
                attachments,
            },
        )
        .await;
    }

    /// One Socket Mode envelope: the ack to send, then the work.
    fn envelope(self: &Arc<Self>, frame: &Value) -> Option<Value> {
        let id = frame.get("envelope_id").and_then(Value::as_str)?.to_owned();
        let payload = frame.get("payload").cloned().unwrap_or(Value::Null);
        match frame.get("type").and_then(Value::as_str) {
            Some("events_api") => {
                let me = Arc::clone(self);
                let ev = payload.get("event").cloned().unwrap_or(Value::Null);
                match ev.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        tokio::spawn(async move { me.message(ev).await });
                    }
                    Some(kind @ ("reaction_added" | "reaction_removed")) => {
                        let removed = kind == "reaction_removed";
                        if let Some(state) = me.state.upgrade() {
                            tokio::spawn(group::reaction(me, state, ev, removed));
                        }
                    }
                    _ => {}
                }
                Some(json!({ "envelope_id": id }))
            }
            Some("slash_commands")
                if payload.get("command").and_then(Value::as_str) == Some("/link") =>
            {
                let me = Arc::clone(self);
                let user = payload
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let url = payload
                    .get("response_url")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                tokio::spawn(async move {
                    let text = me.link_text(&user).await.unwrap_or_else(|e| e);
                    if let Some(url) = url {
                        let _ = me
                            .http
                            .post(url)
                            .json(&json!({ "text": text, "response_type": "ephemeral" }))
                            .send()
                            .await;
                    }
                });
                Some(json!({ "envelope_id": id }))
            }
            // Slack takes a message starting with `/` as a slash command, so
            // `/steer` arrives here: in a DM it goes on as the message would.
            Some("slash_commands")
                if payload.get("command").and_then(Value::as_str) == Some("/steer") =>
            {
                let me = Arc::clone(self);
                tokio::spawn(async move { me.steer_command(&payload).await });
                Some(json!({ "envelope_id": id }))
            }
            _ => Some(json!({ "envelope_id": id })),
        }
    }

    /// The `/steer` slash command (S9): in a DM with the bot, the message
    /// event `/steer <text>` would have been; elsewhere a hint for its sender.
    async fn steer_command(self: Arc<Self>, payload: &Value) {
        let s = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or_default();
        if s("channel_name") == "directmessage" || s("channel_id").starts_with('D') {
            let ev = json!({
                "type": "message",
                "user": s("user_id"),
                "channel": s("channel_id"),
                "channel_type": "im",
                "text": format!("/steer {}", s("text")),
            });
            self.message(ev).await;
            return;
        }
        if let Some(url) = payload.get("response_url").and_then(Value::as_str) {
            let text = "/steer works in a direct message with the bot. In a channel, mention the bot in the thread of your running turn to steer it.";
            let _ = self
                .http
                .post(url)
                .json(&json!({ "text": text, "response_type": "ephemeral" }))
                .send()
                .await;
        }
    }

    /// The Socket Mode loop (`app.start()`), reconnecting until [`Channel::stop`].
    pub(crate) async fn run(self: Arc<Self>) {
        if self.relay_files.is_some() {
            // Events come through the relay poll; nothing to connect.
            // `auth.test` tells whether a workspace is linked (`connected`).
            self.load_identity().await;
            return;
        }
        let mut backoff = Duration::from_secs(1);
        while !self.stopped.load(Ordering::Acquire) {
            let url = match self
                .api(&self.app_token, "apps.connections.open", &json!({}))
                .await
            {
                Ok(v) => v
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                Err(err) => {
                    tracing::error!(%err, "Slack socket mode connection failed");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_mins(1));
                    continue;
                }
            };
            let Ok((mut ws, _)) = tokio_tungstenite::connect_async(url.as_str()).await else {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_mins(1));
                continue;
            };
            self.connected.store(true, Ordering::Release);
            tracing::info!("Slack app started in socket mode");
            self.load_identity().await;
            backoff = Duration::from_secs(1);
            while let Some(Ok(frame)) = ws.next().await {
                if self.stopped.load(Ordering::Acquire) {
                    break;
                }
                let Ws::Text(t) = frame else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<Value>(t.as_str()) else {
                    continue;
                };
                if v.get("type").and_then(Value::as_str) == Some("disconnect") {
                    break;
                }
                if let Some(ack) = self.envelope(&v)
                    && ws.send(Ws::text(ack.to_string())).await.is_err()
                {
                    break;
                }
            }
            self.connected.store(false, Ordering::Release);
        }
    }
}

#[async_trait]
impl Channel for Slack {
    fn kind(&self) -> &'static str {
        "slack"
    }
    fn name(&self) -> &'static str {
        "Slack"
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

    async fn fetch_media(&self, url: &str) -> Result<Vec<u8>, String> {
        match &self.relay_files {
            // The relay token goes to the relay only, never to Slack.
            Some(files) => {
                let at = url::Url::parse_with_params(files, [("url", url)])
                    .map_err(|e| e.to_string())?;
                media::download(at.as_str(), Some(&self.bot_token)).await
            }
            None => media::download(url, Some(&self.bot_token)).await,
        }
    }

    async fn send(&self, channel_id: &str, msg: &Outbound) -> Result<String, String> {
        let mut body = json!({ "channel": channel_id, "text": msg.content });
        let mut blocks = Vec::new();
        if !msg.content.is_empty() {
            blocks.push(
                json!({ "type": "section", "text": { "type": "mrkdwn", "text": msg.content } }),
            );
        }
        for a in msg.attachments.iter().filter(|a| a.kind == "image") {
            if let Some(url) = &a.url {
                blocks.push(json!({ "type": "image", "image_url": url, "alt_text": a.filename.as_deref().unwrap_or("Image") }));
            }
        }
        if !blocks.is_empty() {
            body["blocks"] = Value::Array(blocks);
        }
        if let Some(t) = msg.thread_id.as_deref().filter(|t| !t.is_empty()) {
            body["thread_ts"] = json!(t);
        }
        let v = self.api(&self.bot_token, "chat.postMessage", &body).await?;
        let ts = v
            .get("ts")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // Bytes (a generated image, a file) go into the same thread; a failed
        // upload says so there instead of losing the file silently.
        let thread = msg
            .thread_id
            .clone()
            .or_else(|| (!ts.is_empty()).then(|| ts.clone()));
        for a in msg
            .attachments
            .iter()
            .filter(|a| a.data.is_some() && a.url.is_none())
        {
            if let Err(err) = self.upload(channel_id, thread.as_deref(), a).await {
                tracing::warn!(%err, channel_id, "Slack file upload failed");
                let mut note = json!({ "channel": channel_id, "text": format!(
                    "({} could not be uploaded here: add the files:write scope to the Slack app, or open it in the Octipus web app.)",
                    a.filename.as_deref().unwrap_or("A file")
                ) });
                if let Some(t) = &thread {
                    note["thread_ts"] = json!(t);
                }
                let _ = self.api(&self.bot_token, "chat.postMessage", &note).await;
            }
        }
        // The bot's own posts in a listening channel: a question it answered
        // is not "unanswered" (the listen probe reads the group buffer).
        let listening = self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(channel_id);
        if !ts.is_empty() && listening {
            rules::record(
                "slack",
                channel_id,
                msg.thread_id.as_deref().unwrap_or(&ts),
                rules::Buffered {
                    id: ts.clone(),
                    author: "Octipus".into(),
                    author_id: Some(rules::BUFFER_BOT_ID.into()),
                    text: msg.content.clone(),
                    at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    addressed: false,
                },
            );
        }
        Ok(ts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M6: channel, private-channel and group-DM posts reach the group rules
    /// instead of being dropped; only 1:1 DMs take the direct path.
    #[test]
    fn channel_messages_take_the_group_path() {
        for t in ["channel", "group", "mpim"] {
            let ev = json!({ "channel_type": t, "channel": "C1", "user": "U7", "ts": "1.0", "text": "<@UB> hi" });
            assert!(!is_direct(&ev), "{t}");
            assert!(group::to_inbound(&ev, Some("UB")).is_some_and(|i| i.mentioned));
        }
        assert!(is_direct(&json!({ "channel_type": "im" })));
        assert!(is_direct(&json!({})));
    }

    /// KI #68: a reply in a Slack thread reaches the provider as
    /// `chat.postMessage` with the thread's `thread_ts`; a top-level send
    /// carries none.
    #[tokio::test]
    async fn thread_replies_reach_chat_post_message_with_thread_ts() {
        let seen: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let rec = Arc::clone(&seen);
        let app = axum::Router::new().route(
            "/api/{method}",
            axum::routing::post(
                move |axum::extract::Path(method): axum::extract::Path<String>,
                      axum::Json(body): axum::Json<Value>| {
                    let rec = Arc::clone(&rec);
                    async move {
                        rec.lock().unwrap().push((method, body));
                        axum::Json(json!({ "ok": true, "ts": "200.0002" }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let slack = Slack::new("xoxb-t".into(), "xapp-t".into(), Some(base), Weak::new());
        let reply = Outbound {
            content: "done".into(),
            thread_id: Some("100.0001".into()),
            reply_to: None,
            attachments: Vec::new(),
        };
        assert_eq!(slack.send("C1", &reply).await.unwrap(), "200.0002");
        slack.send("C1", &Outbound::text("top")).await.unwrap();
        server.abort();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].0, "chat.postMessage");
        assert_eq!(seen[0].1["channel"], "C1");
        assert_eq!(seen[0].1["thread_ts"], "100.0001");
        assert_eq!(seen[0].1["text"], "done");
        assert!(seen[1].1.get("thread_ts").is_none(), "{}", seen[1].1);
    }

    /// KI #68 media in and out against a fake Slack Web API: a shared file
    /// is fetched from `url_private` with the bot token (refused without
    /// it); a reply's bytes are uploaded into the reply's thread through
    /// `files.getUploadURLExternal` + `files.completeUploadExternal`.
    #[tokio::test]
    async fn shared_files_download_with_the_bot_token_and_replies_upload_into_the_thread() {
        use axum::extract::Path;
        use axum::http::HeaderMap;
        use axum::routing::{get, post};

        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let rec = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let upload_url = format!("{root}/upload/F1");
        let app = axum::Router::new()
            .route(
                "/files/{name}",
                get(|h: HeaderMap, Path(name): Path<String>| async move {
                    if h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer xoxb-t")
                    {
                        (StatusCode::OK, format!("file {name}")).into_response()
                    } else {
                        StatusCode::FORBIDDEN.into_response()
                    }
                }),
            )
            .route(
                "/{area}/{method}",
                post(
                    move |Path((area, method)): Path<(String, String)>, body: Bytes| {
                        let rec = Arc::clone(&rec);
                        let upload_url = upload_url.clone();
                        async move {
                            rec.lock().unwrap().push((
                                format!("{area}/{method}"),
                                String::from_utf8_lossy(&body).into_owned(),
                            ));
                            axum::Json(match method.as_str() {
                                "files.getUploadURLExternal" => {
                                    json!({ "ok": true, "upload_url": upload_url, "file_id": "F1" })
                                }
                                _ => json!({ "ok": true, "ts": "500.0005" }),
                            })
                        }
                    },
                ),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let slack = Slack::new(
            "xoxb-t".into(),
            "xapp-t".into(),
            Some(format!("{root}/api")),
            Weak::new(),
        );

        let ev = json!({ "files": [
            { "url_private": format!("{root}/files/scan.pdf"), "mimetype": "application/pdf", "name": "scan.pdf" },
            { "mimetype": "image/png" },
        ] });
        let files = files_of(&ev);
        assert_eq!(files.len(), 1);
        assert_eq!(
            (files[0].kind, files[0].filename.as_deref()),
            ("file", Some("scan.pdf"))
        );
        let url = files[0].url.clone().unwrap();
        assert_eq!(slack.fetch_media(&url).await.unwrap(), b"file scan.pdf");
        assert!(media::download(&url, None).await.is_err());

        let reply = Outbound {
            content: "Here".into(),
            attachments: vec![Attachment {
                kind: "image",
                data: Some(b"PNGDATA".to_vec()),
                mime_type: "image/png".into(),
                filename: Some("chart.png".into()),
                ..Attachment::default()
            }],
            ..Outbound::default()
        };
        assert_eq!(slack.send("D1", &reply).await.unwrap(), "500.0005");
        server.abort();
        let seen = seen.lock().unwrap();
        let calls: Vec<&str> = seen.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(
            calls,
            [
                "api/chat.postMessage",
                "api/files.getUploadURLExternal",
                "upload/F1",
                "api/files.completeUploadExternal"
            ]
        );
        assert!(
            seen[1].1.contains("filename=chart.png") && seen[1].1.contains("length=7"),
            "{}",
            seen[1].1
        );
        assert_eq!(seen[2].1, "PNGDATA");
        assert!(
            seen[3].1.contains("channel_id=D1") && seen[3].1.contains("thread_ts=500.0005"),
            "{}",
            seen[3].1
        );
    }

    /// KI #68 listen delivery: in a listening channel the bot's own post is
    /// kept in the thread's group buffer as the bot's, so the listen probe
    /// sees the question answered; a mention channel keeps nothing.
    #[tokio::test]
    async fn posts_in_a_listening_channel_are_kept_as_the_bots() {
        let app = axum::Router::new().route(
            "/api/{method}",
            axum::routing::post(|| async { axum::Json(json!({ "ok": true, "ts": "300.0003" })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let slack = Slack::new("xoxb-t".into(), "xapp-t".into(), Some(base), Weak::new());
        let reply = |thread: &str| Outbound {
            content: "the answer".into(),
            thread_id: Some(thread.into()),
            reply_to: None,
            attachments: Vec::new(),
        };
        slack.send("C-MENTION-68", &reply("1.1")).await.unwrap();
        assert!(rules::messages("slack", "C-MENTION-68", "1.1").is_empty());
        slack.listen("C-LISTEN-68");
        slack.send("C-LISTEN-68", &reply("1.1")).await.unwrap();
        server.abort();
        let kept = rules::messages("slack", "C-LISTEN-68", "1.1");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(kept[0].id, "300.0003");
        assert_eq!(kept[0].author_id.as_deref(), Some(rules::BUFFER_BOT_ID));
        assert_eq!(kept[0].text, "the answer");
    }

    /// Through the relay: a `slack` row is handled as a Socket Mode envelope
    /// (here `/steer` outside a DM, which answers on `response_url`), Web API
    /// calls and file downloads go to the relay with the relay token, never
    /// to Slack.
    #[tokio::test]
    async fn relayed_rows_are_handled_and_calls_go_to_the_relay() {
        use axum::extract::{Path, RawQuery};
        use axum::routing::{get, post};

        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let (rec, rec2) = (Arc::clone(&seen), Arc::clone(&seen));
        let auth = |h: &HeaderMap| {
            h.get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        };
        let app = axum::Router::new()
            .route(
                "/slack/api/{method}",
                post(move |Path(method): Path<String>, h: HeaderMap| {
                    let rec = Arc::clone(&rec);
                    async move {
                        rec.lock().unwrap().push((method, auth(&h)));
                        axum::Json(json!({ "ok": true, "user_id": "UB", "bot_id": "BB" }))
                    }
                }),
            )
            .route(
                "/slack/file",
                get(move |h: HeaderMap, RawQuery(q): RawQuery| async move {
                    assert_eq!(auth(&h), "Bearer rtok");
                    q.unwrap_or_default()
                }),
            )
            .route(
                "/hook",
                post(move |body: String| {
                    let rec = Arc::clone(&rec2);
                    async move { rec.lock().unwrap().push(("hook".into(), body)) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let slack = Slack::relayed("rtok".into(), &format!("{root}/slack"), Weak::new());
        tokio::spawn(Arc::clone(&slack).run()).await.unwrap();
        assert!(
            slack.connected(),
            "auth.test answered: a workspace is linked"
        );

        // The same row handed out twice (a replay) is handled once.
        let frame = json!({ "type": "slash_commands", "envelope_id": "tr1", "payload": {
            "command": "/steer", "channel_id": "C1", "response_url": format!("{root}/hook"),
        } });
        assert!(relayed_frame(&frame));
        assert!(relayed_frame(&frame));
        for _ in 0..100 {
            if seen.lock().unwrap().iter().any(|(k, _)| k == "hook") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[0], ("auth.test".into(), "Bearer rtok".into()));
            assert!(
                seen[1].0 == "hook" && seen[1].1.contains("/steer works"),
                "{seen:?}"
            );
        }
        assert_eq!(slack.me(), Some(("UB".into(), Some("BB".into()))));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k == "hook")
                .count(),
            1
        );
        assert_eq!(relayed_linked().await, Some(true));

        let got = slack
            .fetch_media("https://files.slack.com/files-pri/T1-F1/a.png")
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(got).unwrap(),
            "url=https%3A%2F%2Ffiles.slack.com%2Ffiles-pri%2FT1-F1%2Fa.png"
        );
        server.abort();
    }

    #[test]
    fn mentions_are_stripped() {
        assert_eq!(strip_mentions(" <@U12AB> link "), "link");
        assert_eq!(strip_mentions("hi <@u9>there"), "hi there");
    }
}
