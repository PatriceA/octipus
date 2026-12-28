//! The Discord adapter: the bot's gateway connection for direct messages,
//! server (group) messages and reactions ([`group`]), REST for sends, files
//! and reading back.
//!
//! A direct chat is named by the person's user id, which is what the linked
//! identity holds, so approvals and notifications see it as their own; a send
//! to a user id opens the direct channel.
//!
//! Reading what members write in a server needs Discord's privileged Message
//! Content intent. Without it the adapter still connects and reads direct
//! messages and messages that mention the bot, and says so in the log.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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

#[path = "discord_group.rs"]
mod group;

const API: &str = "https://discord.com/api/v10";
const AGENT: &str = concat!("DiscordBot (octipus, ", env!("CARGO_PKG_VERSION"), ")");
const WELCOME: &str =
    "Welcome! Type `link` to get a link code, then enter it in the web UI to connect your account.";
const MAX_MESSAGE: usize = 2_000;
const RETRY_AT_MOST: Duration = Duration::from_mins(2);
/// A resume address that fails this many times running is given up: a short
/// outage keeps the session, and with it the messages sent meanwhile.
const RESUME_TRIES: u32 = 3;
/// `GUILD_MESSAGES`, `GUILD_MESSAGE_REACTIONS`, `DIRECT_MESSAGES`.
const INTENTS: u64 = (1 << 9) | (1 << 10) | (1 << 12);
const MESSAGE_CONTENT: u64 = 1 << 15;
/// How long the upgrade and the `Hello` may take.
const HELLO: Duration = Duration::from_secs(20);
/// The longest rate-limit wait slept through; a longer one is a failed send
/// that the delivery queue retries.
const MAX_WAIT: f64 = 10.0;

/// A failed REST call: the status, when Discord answered, and its words.
struct Failed {
    status: Option<u16>,
    message: String,
}

impl From<Failed> for String {
    fn from(f: Failed) -> Self {
        match f.status {
            Some(s) => format!("Discord refused ({s}): {}", f.message),
            None => format!("Discord is unreachable: {}", f.message),
        }
    }
}

/// How a gateway connection ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Stopped,
    Retry(String),
    /// Trying again cannot help.
    Fatal(String),
    /// The Message Content intent is not enabled for this bot.
    NoContent,
}

/// What `Resume` needs.
#[derive(Debug, Clone)]
struct Resume {
    session: String,
    url: String,
}

pub(crate) struct Discord {
    token: String,
    api: String,
    connected: AtomicBool,
    stopped: AtomicBool,
    stopping: tokio::sync::Notify,
    http: reqwest::Client,
    state: Weak<AppState>,
    /// The bot's user id, from `READY`.
    me: OnceLock<String>,
    resume: Mutex<Option<Resume>>,
    /// Connects to the resume address that failed in a row.
    misses: AtomicU32,
    /// The last dispatch sequence number of the session.
    seq: Mutex<Option<u64>>,
    /// The Message Content intent was refused; connect without it.
    no_content: AtomicBool,
    names: Mutex<HashMap<String, String>>,
    /// Channels in listen or proactive mode (their transcript is kept).
    listening: Mutex<HashSet<String>>,
    /// Send targets looked up so far: a user id's direct channel.
    chats: Mutex<HashMap<String, String>>,
    /// Server channels seen: a thread's parent, or `None` for a channel.
    parents: Mutex<HashMap<String, Option<String>>>,
    /// Messages that could not take a thread: replies to them are replies.
    flat: Mutex<HashSet<String>>,
    /// Per server, the role Discord made for the bot.
    roles: Mutex<HashMap<String, String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A snowflake: digits only. Anything else must not reach a request path.
fn is_id(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A bot's or a webhook's message.
fn is_app(msg: &Value) -> bool {
    msg["author"]["bot"] == true || msg.get("webhook_id").is_some_and(|w| !w.is_null())
}

/// An author's name as members see it.
fn name_of(user: &Value) -> Option<&str> {
    ["global_name", "username"]
        .iter()
        .map(|k| str_of(user, k))
        .find(|s| !s.is_empty())
}

fn files_of(msg: &Value) -> Vec<Attachment> {
    msg["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            let url = f.get("url").and_then(Value::as_str)?;
            let mime = str_of(f, "content_type");
            let mime = mime.split(';').next().unwrap_or_default().trim();
            Some(Attachment {
                kind: media::kind_of(mime),
                url: Some(url.to_owned()),
                data: None,
                mime_type: mime.to_owned(),
                filename: f.get("filename").and_then(Value::as_str).map(str::to_owned),
                voice: false,
            })
        })
        .collect()
}

/// A message body that pings nobody: `@everyone`, roles and users in the text
/// render without notifying.
fn body(content: &str, reference: Option<&str>) -> Value {
    let mut body = json!({ "content": content, "allowed_mentions": { "parse": [] } });
    if let Some(id) = reference {
        body["message_reference"] = json!({ "message_id": id, "fail_if_not_exists": false });
    }
    body
}

/// A number in `0.0..1.0`, for the first heartbeat.
fn jitter() -> f64 {
    let b = uuid::Uuid::new_v4().into_bytes();
    f64::from(u16::from_be_bytes([b[0], b[1]])) / 65_536.0
}

impl Discord {
    pub(crate) fn new(token: String, api: Option<String>, state: Weak<AppState>) -> Arc<Self> {
        Arc::new(Self {
            token,
            api: api.unwrap_or_else(|| API.into()),
            connected: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            stopping: tokio::sync::Notify::new(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .user_agent(AGENT)
                .build()
                .unwrap_or_default(),
            state,
            me: OnceLock::new(),
            resume: Mutex::default(),
            misses: AtomicU32::new(0),
            seq: Mutex::default(),
            no_content: AtomicBool::new(false),
            names: Mutex::default(),
            listening: Mutex::default(),
            chats: Mutex::default(),
            parents: Mutex::default(),
            flat: Mutex::default(),
            roles: Mutex::default(),
        })
    }

    fn listen(&self, chat: &str) {
        lock(&self.listening).insert(chat.to_owned());
    }

    /// Stops keeping `chat`'s transcript; `true` when it was kept.
    fn unlisten(&self, chat: &str) -> bool {
        lock(&self.listening).remove(chat)
    }

    /// One REST call, waiting out a short rate limit once.
    async fn request(
        &self,
        make: impl Fn() -> reqwest::RequestBuilder + Send,
    ) -> Result<Value, Failed> {
        let mut waited = false;
        loop {
            let res = make()
                .header("authorization", format!("Bot {}", self.token))
                .send()
                .await
                .map_err(|e| Failed {
                    status: None,
                    message: e.without_url().to_string(),
                })?;
            let status = res.status();
            let body: Value = res.json().await.unwrap_or(Value::Null);
            if status.is_success() {
                return Ok(body);
            }
            if status.as_u16() == 429
                && !waited
                && let Some(after) = body["retry_after"].as_f64()
                && (0.0..=MAX_WAIT).contains(&after)
            {
                waited = true;
                tokio::time::sleep(Duration::from_secs_f64(after)).await;
                continue;
            }
            return Err(Failed {
                status: Some(status.as_u16()),
                message: str_of(&body, "message").to_owned(),
            });
        }
    }

    async fn get(&self, path: &str) -> Result<Value, Failed> {
        let url = format!("{}/{path}", self.api);
        self.request(|| self.http.get(&url)).await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, Failed> {
        let url = format!("{}/{path}", self.api);
        self.request(|| self.http.post(&url).json(body)).await
    }

    async fn user_name(&self, user: &str) -> String {
        if let Some(name) = lock(&self.names).get(user).cloned() {
            return name;
        }
        if !is_id(user) {
            return user.to_owned();
        }
        let Ok(v) = self.get(&format!("users/{user}")).await else {
            return user.to_owned();
        };
        let name = name_of(&v).unwrap_or(user).to_owned();
        lock(&self.names).insert(user.to_owned(), name.clone());
        name
    }

    /// The channel a send to `target` posts in: a channel id is itself, a
    /// user id is the bot's direct channel with them.
    async fn channel_of(&self, target: &str) -> Result<String, String> {
        if !is_id(target) {
            return Err(format!("'{target}' is not a Discord channel or user id"));
        }
        if let Some(channel) = lock(&self.chats).get(target).cloned() {
            return Ok(channel);
        }
        let channel = match self.get(&format!("channels/{target}")).await {
            Ok(_) => target.to_owned(),
            Err(f) if f.status == Some(404) => {
                let v = self
                    .post("users/@me/channels", &json!({ "recipient_id": target }))
                    .await?;
                str_of(&v, "id").to_owned()
            }
            Err(f) => return Err(f.into()),
        };
        lock(&self.chats).insert(target.to_owned(), channel.clone());
        Ok(channel)
    }

    /// Where a reply in the thread of `message` goes: the thread, started on
    /// the message if it has none yet. Where Discord allows no thread (no
    /// permission, a voice or direct chat) it is a reply in the channel. Any
    /// other failure fails the send: what was asked in a private thread must
    /// not be answered in the channel.
    async fn thread_of<'a>(
        &self,
        channel: &str,
        message: &'a str,
    ) -> Result<(String, Option<&'a str>), String> {
        let thread = || Ok((message.to_owned(), None));
        if lock(&self.parents)
            .get(message)
            .is_some_and(Option::is_some)
        {
            return thread();
        }
        // Without asking again: the question may be gone by now.
        if lock(&self.flat).contains(message) {
            return Ok((channel.to_owned(), Some(message)));
        }
        match self.get(&format!("channels/{message}")).await {
            Ok(_) => return thread(),
            Err(f) if f.status == Some(404) => {}
            Err(f) => return Err(f.into()),
        }
        let path = format!("channels/{channel}/messages/{message}/threads");
        match self.post(&path, &json!({ "name": "Octipus" })).await {
            Ok(_) => thread(),
            Err(f) if matches!(f.status, Some(400 | 403)) => {
                tracing::debug!(err = %String::from(f), "Discord: no thread, replying in the channel");
                lock(&self.flat).insert(message.to_owned());
                Ok((channel.to_owned(), Some(message)))
            }
            Err(f) => Err(f.into()),
        }
    }

    async fn upload(
        &self,
        channel: &str,
        reference: Option<&str>,
        a: &Attachment,
    ) -> Result<String, String> {
        let payload = body("", reference).to_string();
        let (content_type, bytes) =
            media::multipart(&[("payload_json", &payload)], ("files[0]", a));
        let url = format!("{}/channels/{channel}/messages", self.api);
        let v = self
            .request(|| {
                self.http
                    .post(&url)
                    .header("content-type", &content_type)
                    .timeout(Duration::from_mins(2))
                    .body(bytes.clone())
            })
            .await?;
        Ok(str_of(&v, "id").to_owned())
    }

    /// The answer to `link` from `user`.
    async fn link_text(&self, user: &str) -> Result<String, String> {
        let state = self.state.upgrade().ok_or("shutting down")?;
        let db = state.db().map_err(|e| e.to_string())?;
        if inbound::find_user(db, "discord", user)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Ok(inbound::ALREADY_LINKED.into());
        }
        let name = self.user_name(user).await;
        let code = inbound::link_code(db, "discord", user, Some(&name)).await?;
        Ok(format!(
            "Your link code: **{code}**\nEnter it at Settings → Channels within 5 minutes."
        ))
    }

    async fn say(&self, target: &str, text: &str) {
        if let Err(err) = self.send(target, &Outbound::text(text)).await {
            tracing::warn!(%err, "Discord reply failed");
        }
    }

    /// A message in a direct chat with the bot.
    async fn direct(self: Arc<Self>, msg: Value) {
        let user = str_of(&msg["author"], "id").to_owned();
        lock(&self.chats).insert(user.clone(), str_of(&msg, "channel_id").to_owned());
        let text = str_of(&msg, "content").trim().to_owned();
        if text.eq_ignore_ascii_case("link") || text.eq_ignore_ascii_case("/link") {
            match self.link_text(&user).await {
                Ok(t) => self.say(&user, &t).await,
                Err(err) => tracing::error!(%err, "Discord link code failed"),
            }
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(db) = state.db() else {
            return;
        };
        let linked = match inbound::find_user(db, "discord", &user).await {
            Ok(u) => u,
            Err(err) => {
                tracing::error!(%err, "Discord user lookup failed");
                return;
            }
        };
        let Some(linked) = linked else {
            tracing::info!(user, "New Discord user - needs linking");
            self.say(&user, WELCOME).await;
            return;
        };
        let attachments = files_of(&msg);
        if text.is_empty() && attachments.is_empty() {
            return;
        }
        let me: Arc<dyn Channel> = self.clone();
        inbound::route(
            Arc::clone(&state),
            me,
            Inbound {
                chat: user,
                user: linked,
                text,
                message_id: Some(str_of(&msg, "id").to_owned()),
                in_reply_to: msg["message_reference"]["message_id"]
                    .as_str()
                    .map(str::to_owned),
                attachments,
            },
        )
        .await;
    }

    /// One dispatch event; the work runs on its own task.
    fn event(self: &Arc<Self>, kind: &str, d: Value) {
        let bot = self.me.get().map(String::as_str).unwrap_or_default();
        match kind {
            "MESSAGE_CREATE" => {
                // Plain messages and replies; not joins, pins or commands.
                if str_of(&d["author"], "id") == bot
                    || is_app(&d)
                    || !matches!(d["type"].as_u64(), Some(0 | 19))
                {
                    return;
                }
                if d.get("guild_id").is_none_or(Value::is_null) {
                    tokio::spawn(Arc::clone(self).direct(d));
                } else if let Some(state) = self.state.upgrade() {
                    tokio::spawn(group::handle(Arc::clone(self), state, d));
                }
            }
            // Direct chats have no channel rules to react under.
            "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" => {
                if d.get("guild_id").is_none_or(Value::is_null)
                    || str_of(&d, "user_id") == bot
                    || d["member"]["user"]["bot"] == true
                {
                    return;
                }
                if let Some(state) = self.state.upgrade() {
                    let removed = kind == "MESSAGE_REACTION_REMOVE";
                    tokio::spawn(group::reaction(Arc::clone(self), state, d, removed));
                }
            }
            _ => {}
        }
    }

    fn intents(&self) -> u64 {
        if self.no_content.load(Ordering::Acquire) {
            INTENTS
        } else {
            INTENTS | MESSAGE_CONTENT
        }
    }

    /// `Identify`, or `Resume` when a session can be taken up again.
    fn greeting(&self) -> Value {
        let resume = lock(&self.resume).clone();
        match (resume, *lock(&self.seq)) {
            (Some(r), Some(seq)) => json!({ "op": 6, "d": {
                "token": self.token, "session_id": r.session, "seq": seq } }),
            _ => json!({ "op": 2, "d": {
                "token": self.token,
                "intents": self.intents(),
                "properties": { "os": std::env::consts::OS, "browser": "octipus", "device": "octipus" },
            } }),
        }
    }

    fn forget_session(&self) {
        *lock(&self.resume) = None;
        *lock(&self.seq) = None;
    }

    /// What a close code means for the next attempt.
    fn closed(&self, code: u16) -> Ended {
        match code {
            4004 => Ended::Fatal("Discord refused the bot token".into()),
            4014 if !self.no_content.load(Ordering::Acquire) => Ended::NoContent,
            4010..=4014 => Ended::Fatal(format!("Discord refused the connection ({code})")),
            // The session is gone: identify anew.
            4007 | 4009 => {
                self.forget_session();
                Ended::Retry(format!("Discord ended the session ({code})"))
            }
            _ => Ended::Retry(format!("Discord closed the connection ({code})")),
        }
    }

    /// One frame: what to send back, or how the connection ends.
    fn frame(self: &Arc<Self>, v: &Value, acked: &mut bool) -> Result<Option<Value>, Ended> {
        match v["op"].as_u64() {
            Some(0) => {
                if let Some(s) = v["s"].as_u64() {
                    *lock(&self.seq) = Some(s);
                }
                let kind = str_of(v, "t").to_owned();
                let d = v["d"].clone();
                match kind.as_str() {
                    "READY" => {
                        let id = str_of(&d["user"], "id").to_owned();
                        self.me.get_or_init(|| id);
                        *lock(&self.resume) = Some(Resume {
                            session: str_of(&d, "session_id").to_owned(),
                            url: str_of(&d, "resume_gateway_url").to_owned(),
                        });
                        self.connected.store(true, Ordering::Release);
                        tracing::info!("Discord bot connected");
                    }
                    "RESUMED" => self.connected.store(true, Ordering::Release),
                    _ => self.event(&kind, d),
                }
                Ok(None)
            }
            Some(1) => Ok(Some(json!({ "op": 1, "d": *lock(&self.seq) }))),
            Some(7) => Err(Ended::Retry("Discord asked to reconnect".into())),
            Some(9) => {
                if v["d"] != true {
                    self.forget_session();
                }
                Err(Ended::Retry("Discord invalidated the session".into()))
            }
            Some(11) => {
                *acked = true;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// One gateway connection, until it breaks or the adapter stops.
    async fn session(self: &Arc<Self>) -> Ended {
        let resume_url = lock(&self.resume)
            .as_ref()
            .map(|r| r.url.clone())
            .filter(|u| !u.is_empty());
        let resuming = resume_url.is_some();
        // Given up, the next attempt asks for the gateway and identifies anew.
        let unreachable = |err: String| {
            if resuming && self.misses.fetch_add(1, Ordering::AcqRel) + 1 >= RESUME_TRIES {
                self.misses.store(0, Ordering::Release);
                self.forget_session();
            }
            Ended::Retry(err)
        };
        let url = match resume_url {
            Some(url) => url,
            _ => match self.get("gateway/bot").await {
                Ok(v) => str_of(&v, "url").to_owned(),
                Err(f) if f.status == Some(401) => {
                    return Ended::Fatal("Discord refused the bot token".into());
                }
                Err(f) => return Ended::Retry(f.into()),
            },
        };
        let url = format!("{}/?v=10&encoding=json", url.trim_end_matches('/'));
        let connect = tokio::time::timeout(HELLO, tokio_tungstenite::connect_async(url));
        let mut ws = match connect.await {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => return unreachable(e.to_string()),
            Err(_) => return unreachable("the gateway upgrade timed out".into()),
        };
        self.misses.store(0, Ordering::Release);
        let started = tokio::time::Instant::now();
        let mut every: Option<Duration> = None;
        let mut beat = started + HELLO;
        let mut acked = true;
        loop {
            if self.stopped.load(Ordering::Acquire) {
                let _ = ws.close(None).await;
                return Ended::Stopped;
            }
            let send = tokio::select! {
                () = self.stopping.notified() => continue,
                () = tokio::time::sleep_until(beat) => {
                    let Some(every) = every else {
                        return Ended::Retry("no Hello from the gateway".into());
                    };
                    if !acked {
                        return Ended::Retry("Discord stopped answering heartbeats".into());
                    }
                    acked = false;
                    beat += every;
                    Some(json!({ "op": 1, "d": *lock(&self.seq) }))
                }
                frame = ws.next() => match frame {
                    Some(Ok(Ws::Text(t))) => {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap_or_default();
                        if v["op"] == 10 {
                            let ms = v["d"]["heartbeat_interval"].as_u64().unwrap_or(45_000);
                            let interval = Duration::from_millis(ms.max(1_000));
                            every = Some(interval);
                            beat = tokio::time::Instant::now() + interval.mul_f64(jitter());
                            Some(self.greeting())
                        } else {
                            match self.frame(&v, &mut acked) {
                                Ok(send) => send,
                                Err(ended) => return ended,
                            }
                        }
                    }
                    Some(Ok(Ws::Close(c))) => {
                        return self.closed(c.map_or(1006, |c| u16::from(c.code)));
                    }
                    Some(Ok(_)) => None,
                    Some(Err(e)) => return Ended::Retry(e.to_string()),
                    None => return Ended::Retry("the gateway connection ended".into()),
                },
            };
            if let Some(send) = send
                && let Err(e) = ws.send(Ws::text(send.to_string())).await
            {
                return Ended::Retry(e.to_string());
            }
        }
    }

    /// The connection loop, reconnecting until [`Channel::stop`].
    pub(crate) async fn run(self: Arc<Self>) {
        let mut backoff = Duration::from_secs(1);
        while !self.stopped.load(Ordering::Acquire) {
            let started = tokio::time::Instant::now();
            let ended = self.session().await;
            // A bot may identify 1,000 times a day, and Discord resets the
            // token past that: a connection that keeps failing is tried at
            // most every two minutes, and only one that lasted starts over.
            if self.connected.swap(false, Ordering::AcqRel) && started.elapsed() > RETRY_AT_MOST {
                backoff = Duration::from_secs(1);
            }
            match ended {
                Ended::Stopped => break,
                Ended::Fatal(err) => {
                    tracing::error!(%err, "Discord stays disconnected; fix it and restart");
                    break;
                }
                Ended::NoContent => {
                    tracing::warn!(
                        "Discord refused the Message Content intent. Turn it on under Bot → Privileged Gateway Intents. Until then the bot reads only direct messages and messages that mention it: replies without a mention, and listen and proactive channels, do not work."
                    );
                    self.no_content.store(true, Ordering::Release);
                }
                Ended::Retry(err) => tracing::warn!(%err, "Discord connection lost; reconnecting"),
            }
            tokio::select! {
                () = self.stopping.notified() => break,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(RETRY_AT_MOST);
        }
    }
}

#[async_trait]
impl Channel for Discord {
    fn kind(&self) -> &'static str {
        "discord"
    }
    fn name(&self) -> &'static str {
        "Discord"
    }
    fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }
    async fn webhook(&self, _: &HeaderMap, _: Bytes) -> Response {
        StatusCode::NOT_FOUND.into_response()
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stopping.notify_one();
    }

    async fn typing(&self, target: &str) {
        if let Ok(channel) = self.channel_of(target).await {
            let _ = self
                .post(&format!("channels/{channel}/typing"), &json!({}))
                .await;
        }
    }

    async fn send(&self, target: &str, msg: &Outbound) -> Result<String, String> {
        let channel = self.channel_of(target).await?;
        let thread = msg.thread_id.as_deref().filter(|t| is_id(t));
        let (to, reference) = match thread {
            Some(t) if t != channel => self.thread_of(&channel, t).await?,
            _ => (channel.clone(), None),
        };
        let mut text = msg.content.clone();
        for url in msg.attachments.iter().filter_map(|a| a.url.as_deref()) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(url);
        }
        let mut id = String::new();
        if !text.is_empty() {
            // Each part names the question, so a reply to any of them keeps
            // the conversation.
            for part in inbound::split_message(&text, MAX_MESSAGE) {
                let v = self
                    .post(&format!("channels/{to}/messages"), &body(&part, reference))
                    .await?;
                str_of(&v, "id").clone_into(&mut id);
            }
        }
        for a in msg
            .attachments
            .iter()
            .filter(|a| a.url.is_none() && a.data.is_some())
        {
            match self.upload(&to, reference, a).await {
                // A reply is to the text, so its id is the one to return.
                Ok(sent) if text.is_empty() => id = sent,
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(%err, "Discord file upload failed");
                    let note = format!(
                        "({} could not be uploaded here: open it in the Octipus web app.)",
                        a.filename.as_deref().unwrap_or("A file")
                    );
                    let _ = self
                        .post(&format!("channels/{to}/messages"), &body(&note, None))
                        .await;
                }
            }
        }
        // The bot's own posts in a listening channel: a question it answered
        // is not "unanswered" (the listen probe reads the group buffer).
        if !id.is_empty() && lock(&self.listening).contains(&channel) {
            rules::record(
                "discord",
                &channel,
                thread.unwrap_or(&id),
                rules::Buffered {
                    id: id.clone(),
                    author: "Octipus".into(),
                    author_id: Some(rules::BUFFER_BOT_ID.into()),
                    text: msg.content.clone(),
                    at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    addressed: false,
                },
            );
        }
        Ok(id)
    }
}

#[cfg(test)]
#[path = "discord_tests.rs"]
mod tests;
