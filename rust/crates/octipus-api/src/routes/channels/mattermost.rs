//! The Mattermost adapter: the bot's websocket for direct messages, channel
//! (group) messages and reactions ([`group`]), REST for sends, files and
//! reading back.
//!
//! A direct chat is named by the person's user id, which is what the linked
//! identity holds, so approvals and notifications see it as their own; a send
//! to a user id opens the direct channel. What the websocket misses while it
//! is down is not replayed.

use std::collections::{HashMap, HashSet};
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
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::group as rules;
use super::inbound::{self, Inbound};
use super::media::{self, Attachment};
use super::registry::{Channel, Outbound};
use crate::AppState;

#[path = "mattermost_group.rs"]
mod group;

const WELCOME: &str =
    "Welcome! Type `link` to get a link code, then enter it in the web UI to connect your account.";
/// The server's default post limit, in characters.
const MAX_POST: usize = 16_383;
/// Files one post may carry on every server version.
const MAX_FILES: usize = 5;
/// The server pings every minute; a connection silent for longer is dead.
const IDLE: Duration = Duration::from_secs(100);
const PING: Duration = Duration::from_secs(30);
/// How long the upgrade and the `hello` event may take.
const HELLO: Duration = Duration::from_secs(20);

/// A failed REST call: the status, when the server answered, and its words.
struct Failed {
    status: Option<u16>,
    message: String,
}

impl From<Failed> for String {
    fn from(f: Failed) -> Self {
        match f.status {
            Some(s) => format!("Mattermost refused ({s}): {}", f.message),
            None => format!("Mattermost is unreachable: {}", f.message),
        }
    }
}

pub(crate) struct Mattermost {
    token: String,
    /// The server's address, without a trailing slash.
    base: String,
    connected: AtomicBool,
    stopped: AtomicBool,
    stopping: tokio::sync::Notify,
    http: reqwest::Client,
    state: Weak<AppState>,
    /// `users/me`: the bot's id and username, learned once connected.
    me: OnceLock<(String, String)>,
    names: Mutex<HashMap<String, String>>,
    /// Channels in listen or proactive mode (their transcript is kept).
    listening: Mutex<HashSet<String>>,
    /// Send targets looked up so far: a user id's direct channel.
    chats: Mutex<HashMap<String, String>>,
}

/// A Mattermost id: 26 lower-case letters and digits. Anything else must not
/// reach a request path.
fn is_id(s: &str) -> bool {
    s.len() == 26
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A post another bot or an integration wrote, or the server's own notice.
fn not_a_person(post: &Value) -> bool {
    !str_of(post, "type").is_empty()
        || ["from_bot", "from_webhook"]
            .iter()
            .any(|k| post["props"][*k] == "true")
}

/// `line` under `text`, as its own paragraph.
fn append(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(line);
}

/// `@all`, `@channel` and `@here` notify a whole channel; text that came from
/// outside (a hook's event, a tool's output) must not.
fn without_mass_mentions(text: &str) -> std::borrow::Cow<'_, str> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)@(all|channel|here)")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    // Mattermost ignores underscores around a mention: `_@all_` notifies too.
    RE.replace_all(text, |c: &regex::Captures<'_>| {
        let (start, end) = c.get(0).map_or((0, 0), |m| (m.start(), m.end()));
        let before = text[..start].chars().next_back();
        let after = text[end..].trim_start_matches('_').chars().next();
        if [before, after]
            .iter()
            .any(|c| c.is_some_and(char::is_alphanumeric))
        {
            c[0].to_owned()
        } else {
            format!("@\u{2060}{}", &c[1])
        }
    })
}

/// The files of a post, by the file API of `base`.
fn files_of(post: &Value, base: &str) -> Vec<Attachment> {
    post.pointer("/metadata/files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|f| is_id(str_of(f, "id")))
        .map(|f| {
            let mime = str_of(f, "mime_type");
            let mime = mime.split(';').next().unwrap_or_default().trim();
            Attachment {
                kind: media::kind_of(mime),
                url: Some(format!("{base}/api/v4/files/{}", str_of(f, "id"))),
                data: None,
                mime_type: mime.to_owned(),
                filename: f.get("name").and_then(Value::as_str).map(str::to_owned),
                voice: false,
            }
        })
        .collect()
}

impl Mattermost {
    pub(crate) fn new(base: &str, token: String, state: Weak<AppState>) -> Arc<Self> {
        Arc::new(Self {
            token,
            base: base.trim().trim_end_matches('/').to_owned(),
            connected: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            stopping: tokio::sync::Notify::new(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            state,
            me: OnceLock::new(),
            names: Mutex::default(),
            listening: Mutex::default(),
            chats: Mutex::default(),
        })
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

    async fn request(&self, req: reqwest::RequestBuilder) -> Result<Value, Failed> {
        let res = req
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| Failed {
                status: None,
                message: e.without_url().to_string(),
            })?;
        let status = res.status();
        let body: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            Ok(body)
        } else {
            Err(Failed {
                status: Some(status.as_u16()),
                message: str_of(&body, "message").to_owned(),
            })
        }
    }

    async fn get(&self, path: &str) -> Result<Value, Failed> {
        self.request(self.http.get(format!("{}/api/v4/{path}", self.base)))
            .await
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, Failed> {
        self.request(
            self.http
                .post(format!("{}/api/v4/{path}", self.base))
                .json(body),
        )
        .await
    }

    /// Asks the server who the token is: refused once the token is revoked.
    async fn whoami(&self) -> Result<(String, String), Failed> {
        let v = self.get("users/me").await?;
        let me = (
            str_of(&v, "id").to_owned(),
            str_of(&v, "username").to_owned(),
        );
        if !is_id(&me.0) || me.1.is_empty() {
            return Err(Failed {
                status: None,
                message: "users/me answered without an id and username".into(),
            });
        }
        Ok(me)
    }

    /// The bot's id and username; without them no post counts as a mention.
    async fn identity(&self) -> Result<(String, String), String> {
        if let Some(me) = self.me.get() {
            return Ok(me.clone());
        }
        let me = self.whoami().await?;
        Ok(self.me.get_or_init(|| me).clone())
    }

    fn cached_name(&self, user: &str) -> Option<String> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(user)
            .cloned()
    }

    async fn user_name(&self, user: &str) -> String {
        if let Some(name) = self.cached_name(user) {
            return name;
        }
        if !is_id(user) {
            return user.to_owned();
        }
        let Ok(v) = self.get(&format!("users/{user}")).await else {
            return user.to_owned();
        };
        let full = format!("{} {}", str_of(&v, "first_name"), str_of(&v, "last_name"));
        let name = [full.trim(), str_of(&v, "username")]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or(user)
            .to_owned();
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(user.to_owned(), name.clone());
        name
    }

    /// The channel a send to `target` posts in: a channel id is itself, a
    /// user id is the bot's direct channel with them.
    async fn channel_of(&self, target: &str) -> Result<String, String> {
        if !is_id(target) {
            return Err(format!("'{target}' is not a Mattermost channel or user id"));
        }
        let known = self
            .chats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(target)
            .cloned();
        if let Some(channel) = known {
            return Ok(channel);
        }
        let channel = match self.get(&format!("channels/{target}")).await {
            Ok(_) => target.to_owned(),
            Err(f) if f.status == Some(404) => {
                let (bot, _) = self.identity().await?;
                let v = self.post("channels/direct", &json!([bot, target])).await?;
                str_of(&v, "id").to_owned()
            }
            Err(f) => return Err(f.into()),
        };
        self.chats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(target.to_owned(), channel.clone());
        Ok(channel)
    }

    /// One post in a channel: its id.
    async fn create_post(
        &self,
        channel: &str,
        root: Option<&str>,
        text: &str,
        files: &[String],
    ) -> Result<String, String> {
        let mut body = json!({ "channel_id": channel, "message": without_mass_mentions(text) });
        if let Some(root) = root {
            body["root_id"] = json!(root);
        }
        if !files.is_empty() {
            body["file_ids"] = json!(files);
        }
        let v = self.post("posts", &body).await?;
        Ok(str_of(&v, "id").to_owned())
    }

    /// The bytes as a file of `channel`, to be named by a post: its id.
    async fn upload(&self, channel: &str, a: &Attachment) -> Result<String, String> {
        let (content_type, body) = media::multipart(&[("channel_id", channel)], ("files", a));
        let v = self
            .request(
                self.http
                    .post(format!("{}/api/v4/files", self.base))
                    .header("content-type", content_type)
                    .timeout(Duration::from_mins(2))
                    .body(body),
            )
            .await?;
        v.pointer("/file_infos/0/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "Mattermost took the upload without a file id".into())
    }

    /// The answer to `link` from `user`.
    async fn link_text(&self, user: &str) -> Result<String, String> {
        let state = self.state.upgrade().ok_or("shutting down")?;
        let db = state.db().map_err(|e| e.to_string())?;
        if inbound::find_user(db, "mattermost", user)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Ok(inbound::ALREADY_LINKED.into());
        }
        let name = self.user_name(user).await;
        let code = inbound::link_code(db, "mattermost", user, Some(&name)).await?;
        Ok(format!(
            "Your link code: **{code}**\nEnter it at Settings → Channels within 5 minutes."
        ))
    }

    async fn say(&self, target: &str, text: &str) {
        if let Err(err) = self.send(target, &Outbound::text(text)).await {
            tracing::warn!(%err, "Mattermost reply failed");
        }
    }

    /// A message in a direct chat with the bot.
    async fn direct(self: Arc<Self>, post: Value) {
        let user = str_of(&post, "user_id").to_owned();
        let text = str_of(&post, "message").trim().to_owned();
        if text.eq_ignore_ascii_case("link") {
            match self.link_text(&user).await {
                Ok(t) => self.say(&user, &t).await,
                Err(err) => tracing::error!(%err, "Mattermost link code failed"),
            }
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(db) = state.db() else {
            return;
        };
        let linked = match inbound::find_user(db, "mattermost", &user).await {
            Ok(u) => u,
            Err(err) => {
                tracing::error!(%err, "Mattermost user lookup failed");
                return;
            }
        };
        let Some(linked) = linked else {
            tracing::info!(user, "New Mattermost user - needs linking");
            self.say(&user, WELCOME).await;
            return;
        };
        let attachments = files_of(&post, &self.base);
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
                message_id: Some(str_of(&post, "id").to_owned()),
                in_reply_to: Some(str_of(&post, "root_id").to_owned()).filter(|r| !r.is_empty()),
                attachments,
            },
        )
        .await;
    }

    /// One websocket event; the work runs on its own task.
    fn event(self: &Arc<Self>, frame: &Value) {
        let data = &frame["data"];
        let nested = |key: &str| {
            data.get(key)
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
        };
        let bot = self.me.get().map(|(id, _)| id.as_str()).unwrap_or_default();
        match str_of(frame, "event") {
            "posted" => {
                let Some(post) = nested("post") else {
                    return;
                };
                if str_of(&post, "user_id") == bot || not_a_person(&post) {
                    return;
                }
                if str_of(data, "channel_type") == "D" {
                    tokio::spawn(Arc::clone(self).direct(post));
                } else if let Some(state) = self.state.upgrade() {
                    tokio::spawn(group::handle(Arc::clone(self), state, post));
                }
            }
            kind @ ("reaction_added" | "reaction_removed") => {
                let removed = kind == "reaction_removed";
                let Some(reaction) = nested("reaction") else {
                    return;
                };
                if str_of(&reaction, "user_id") == bot {
                    return;
                }
                if let Some(state) = self.state.upgrade() {
                    tokio::spawn(group::reaction(Arc::clone(self), state, reaction, removed));
                }
            }
            _ => {}
        }
    }

    /// One websocket connection, until it breaks or the adapter stops.
    async fn session(self: &Arc<Self>) -> Result<(), String> {
        // The server accepts the upgrade for any token and then stays silent,
        // so the token is checked here and `hello` is what counts as connected.
        let me = self.whoami().await?;
        self.me.get_or_init(|| me);
        // `http` → `ws`, `https` → `wss`.
        let url = self.base.replacen("http", "ws", 1) + "/api/v4/websocket";
        let mut request = url.into_client_request().map_err(|e| e.to_string())?;
        request.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.token)
                .parse()
                .map_err(|_| "the Mattermost token has characters a header cannot carry")?,
        );
        let (mut ws, _) = tokio::time::timeout(HELLO, tokio_tungstenite::connect_async(request))
            .await
            .map_err(|_| "the websocket upgrade timed out")?
            .map_err(|e| e.to_string())?;
        let started = tokio::time::Instant::now();
        let mut heard = started;
        let mut ping = tokio::time::interval(PING);
        let mut pings = 0_u32;
        while !self.stopped.load(Ordering::Acquire) {
            let hello_due = !self.connected.load(Ordering::Acquire);
            tokio::select! {
                () = self.stopping.notified() => break,
                () = tokio::time::sleep_until(started + HELLO), if hello_due => {
                    return Err("no hello from the server: is the bot token still valid?".into());
                }
                frame = ws.next() => {
                    let Some(frame) = frame else { break };
                    let frame = frame.map_err(|e| e.to_string())?;
                    heard = tokio::time::Instant::now();
                    if let Ws::Text(t) = frame
                        && let Ok(v) = serde_json::from_str::<Value>(t.as_str())
                    {
                        if str_of(&v, "event") == "hello" {
                            self.connected.store(true, Ordering::Release);
                            tracing::info!("Mattermost bot connected");
                        }
                        self.event(&v);
                    }
                }
                _ = ping.tick() => {
                    if heard.elapsed() > IDLE {
                        return Err("the websocket went silent".into());
                    }
                    ws.send(Ws::Ping(Vec::new().into())).await.map_err(|e| e.to_string())?;
                    // A revoked token leaves the socket open and answering,
                    // with no more events: ask once a minute.
                    pings = pings.wrapping_add(1);
                    if pings.is_multiple_of(2)
                        && let Err(f) = self.whoami().await
                        && f.status == Some(401)
                    {
                        return Err("the Mattermost bot token is no longer accepted".into());
                    }
                }
            }
        }
        Ok(())
    }

    /// The connection loop, reconnecting until [`Channel::stop`].
    pub(crate) async fn run(self: Arc<Self>) {
        let mut backoff = Duration::from_secs(1);
        while !self.stopped.load(Ordering::Acquire) {
            let ended = self.session().await;
            // A connection that was up starts the wait over.
            if self.connected.swap(false, Ordering::AcqRel) {
                backoff = Duration::from_secs(1);
            }
            if self.stopped.load(Ordering::Acquire) {
                break;
            }
            match ended {
                Ok(()) => tracing::warn!("Mattermost closed the websocket; reconnecting"),
                Err(err) => tracing::error!(%err, "Mattermost connection failed"),
            }
            tokio::select! {
                () = self.stopping.notified() => break,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(Duration::from_mins(1));
        }
    }
}

#[async_trait]
impl Channel for Mattermost {
    fn kind(&self) -> &'static str {
        "mattermost"
    }
    fn name(&self) -> &'static str {
        "Mattermost"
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
                .post("users/me/typing", &json!({ "channel_id": channel }))
                .await;
        }
    }

    async fn fetch_media(&self, url: &str) -> Result<Vec<u8>, String> {
        // The token goes to this server only.
        let ours = url.starts_with(&format!("{}/", self.base));
        media::download(url, ours.then_some(self.token.as_str())).await
    }

    async fn send(&self, target: &str, msg: &Outbound) -> Result<String, String> {
        let channel = self.channel_of(target).await?;
        let root = msg.thread_id.as_deref().filter(|t| is_id(t));
        let mut text = msg.content.clone();
        let (mut files, mut failed) = (Vec::new(), Vec::new());
        for a in &msg.attachments {
            let name = a.filename.as_deref().unwrap_or("A file");
            if let Some(url) = &a.url {
                append(&mut text, url);
            } else if a.data.is_some() {
                match self.upload(&channel, a).await {
                    Ok(id) => files.push(id),
                    Err(err) => {
                        tracing::warn!(%err, "Mattermost file upload failed");
                        failed.push(name.to_owned());
                    }
                }
            }
        }
        if !failed.is_empty() {
            let note = format!(
                "({} could not be uploaded here: open it in the Octipus web app.)",
                failed.join(", ")
            );
            append(&mut text, &note);
        }
        // The text in as many posts as it needs, the files on the last one
        // and on further posts after it.
        // Neutralised before splitting: it lengthens the text.
        let mut texts = inbound::split_message(&without_mass_mentions(&text), MAX_POST);
        let mut groups = files.chunks(MAX_FILES);
        let last = texts.pop().unwrap_or_default();
        for part in &texts {
            self.create_post(&channel, root, part, &[]).await?;
        }
        let first = groups.next().unwrap_or_default();
        let id = self.create_post(&channel, root, &last, first).await?;
        for more in groups {
            self.create_post(&channel, root, "", more).await?;
        }
        // The bot's own posts in a listening channel: a question it answered
        // is not "unanswered" (the listen probe reads the group buffer).
        let listening = self
            .listening
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&channel);
        if listening {
            rules::record(
                "mattermost",
                &channel,
                root.unwrap_or(&id),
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
#[path = "mattermost_tests.rs"]
mod tests;
