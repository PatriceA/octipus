//! The shared Telegram bot (docs/RELAY.md, "Telegram"): one `getUpdates` loop
//! with the official token routes each chat's updates to the instance it is
//! linked to, and `/tg/bot<instance token>/<method>` emulates the few Bot API
//! methods the instance's own Telegram adapter calls, so that adapter runs
//! unchanged against the relay.
//!
//! Linking: an instance mints a one-use `t.me` link; `/start <token>` in the
//! chat names the install and the account and asks for YES, and only YES
//! spends the token and routes the chat (a link sent to someone else cannot
//! bind their chat silently).
//!
//! An instance may only write to chats routed to it: every call naming a
//! `chat_id` is checked, only the parameters the adapter sends are passed on
//! (rebuilt, never forwarded as received), and a file is downloadable only by
//! the instance whose `getFile` returned its path. Message text is never logged.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router, middleware};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{Error, Instance, Relay, hash, instance_for_token, random_code};

/// How long a link from `POST /v1/telegram/link-token` works.
pub const LINK_TTL_MINS: i32 = 15;
/// Live link tokens an instance may hold.
pub const MAX_PENDING_LINKS: i64 = 20;
/// Outbound messages per instance and minute; `limits.telegram_per_min` overrides it.
pub const DEFAULT_PER_MIN: i64 = 20;
/// Uploads; Telegram allows 50 MB, the adapter sends far less.
const MAX_UPLOAD: usize = 20 * 1024 * 1024;
/// A chat hears the same notice at most this often.
const TELL_EVERY: Duration = Duration::from_hours(1);
/// How long `/start <token>` waits for YES.
const CONFIRM_TTL: Duration = Duration::from_mins(10);
/// Telegram keeps a `getFile` download link valid for at least an hour.
const FILE_TTL: Duration = Duration::from_hours(1);
/// The relay's own replies waiting to go out; more are dropped.
const REPLY_QUEUE: usize = 64;
/// Gap between the relay's own replies (≤ 20 a second).
const REPLY_GAP: Duration = Duration::from_millis(50);
const OFFSET_KEY: &str = "telegram_offset";
pub const NOT_LINKED: &str =
    "This bot only talks to linked Octipus installs. Open the link from your Octipus settings.";
pub const EXPIRED: &str = "This link expired. Create a new one in Octipus.";
pub const NOT_PICKING_UP: &str = "Your Octipus install isn't picking up messages right now.";

/// The official bot and the relay's in-memory bookkeeping.
// ponytail: limits, notices and confirmations live in memory and reset on a
// relay restart; move them to Postgres when the relay runs more than one process.
pub struct Bot {
    token: String,
    base: String,
    http: reqwest::Client,
    me: Mutex<Option<Value>>,
    /// Per chat and notice: when the chat last heard it.
    told: Mutex<HashMap<(i64, &'static str), Instant>>,
    /// Chats asked to confirm a link: the token and when.
    confirm: Mutex<HashMap<i64, (String, Instant)>>,
    /// Per instance: start of the current minute and messages sent in it.
    sent: Mutex<HashMap<String, (Instant, i64)>>,
    /// `(file_path, instance)` from `getFile`, and when.
    files: Mutex<HashMap<(String, String), Instant>>,
    replies: mpsc::Sender<(i64, String)>,
    replies_rx: Mutex<Option<mpsc::Receiver<(i64, String)>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Bot {
    #[must_use]
    pub fn new(token: String, base: &str) -> Self {
        let (replies, rx) = mpsc::channel(REPLY_QUEUE);
        Self {
            token,
            base: base.trim_end_matches('/').to_owned(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
            me: Mutex::default(),
            told: Mutex::default(),
            confirm: Mutex::default(),
            sent: Mutex::default(),
            files: Mutex::default(),
            replies,
            replies_rx: Mutex::new(Some(rx)),
        }
    }

    fn url(&self, method: &str) -> String {
        format!("{}/bot{}/{method}", self.base, self.token)
    }

    /// One Bot API call with the official token: its `result`.
    async fn call(&self, method: &str, body: &Value) -> Result<Value, String> {
        let res = self
            .http
            .post(self.url(method))
            .json(body)
            .send()
            .await
            .map_err(|e| format!("Telegram {method}: {}", e.without_url()))?;
        let v: Value = res
            .json()
            .await
            .map_err(|e| format!("Telegram {method}: {}", e.without_url()))?;
        if v["ok"] == true {
            return Ok(v["result"].clone());
        }
        Err(format!(
            "Telegram {method}: {} {}",
            v["error_code"],
            v["description"].as_str().unwrap_or_default()
        ))
    }

    /// `getMe` of the official bot, asked once.
    async fn me(&self) -> Result<Value, Error> {
        if let Some(me) = lock(&self.me).clone() {
            return Ok(me);
        }
        let me = self
            .call("getMe", &json!({}))
            .await
            .map_err(Error::Internal)?;
        *lock(&self.me) = Some(me.clone());
        Ok(me)
    }

    /// Queues one of the relay's own replies; never blocks the poll loop.
    fn say(&self, chat: i64, text: impl Into<String>) {
        if self.replies.try_send((chat, text.into())).is_err() {
            tracing::warn!("telegram reply dropped: reply queue full");
        }
    }

    /// [`Self::say`], at most once per [`TELL_EVERY`] per chat and notice.
    fn tell(&self, chat: i64, text: &'static str) {
        let due = {
            let mut told = lock(&self.told);
            // ponytail: cleared at the cap, a chat may hear a notice twice.
            if told.len() >= 10_000 {
                told.clear();
            }
            let now = Instant::now();
            let due = told
                .get(&(chat, text))
                .is_none_or(|t| now.duration_since(*t) >= TELL_EVERY);
            if due {
                told.insert((chat, text), now);
            }
            due
        };
        if due {
            self.say(chat, text);
        }
    }

    /// Whether `instance` may send another message now; `Err(retry_after)` if not.
    fn spend(&self, instance: &str, per_min: i64) -> Result<(), u64> {
        let mut sent = lock(&self.sent);
        let now = Instant::now();
        let (start, n) = sent.entry(instance.to_owned()).or_insert((now, 0));
        if now.duration_since(*start) >= Duration::from_mins(1) {
            (*start, *n) = (now, 0);
        }
        if *n >= per_min {
            let left = Duration::from_mins(1).saturating_sub(now.duration_since(*start));
            return Err(left.as_secs().max(1));
        }
        *n += 1;
        Ok(())
    }
}

/// The routes, when the bot is configured; without it they answer 404.
pub(crate) fn router(relay: &Relay) -> Option<Router> {
    relay.telegram.as_ref()?;
    let authed = Router::new()
        .route("/v1/telegram/link-token", post(link_token))
        .route("/v1/telegram/chats/{chat}", delete(revoke))
        .route_layer(middleware::from_fn_with_state(relay.clone(), crate::auth));
    Some(
        Router::new()
            .route("/tg/{bot}/{method}", post(api))
            .route("/tg/file/{bot}/{*path}", get(file))
            .merge(authed)
            .with_state(relay.clone()),
    )
}

// ── inbound: the official bot's getUpdates loop ─────────────────────────

/// Sends the relay's own replies, paced, off the poll loop.
async fn reply_worker(bot: Arc<Bot>, mut rx: mpsc::Receiver<(i64, String)>) {
    while let Some((chat, text)) = rx.recv().await {
        if let Err(e) = bot
            .call("sendMessage", &json!({"chat_id": chat, "text": text}))
            .await
        {
            tracing::warn!(error = %e, "telegram reply failed");
        }
        tokio::time::sleep(REPLY_GAP).await;
    }
}

/// Polls Telegram forever. The offset is saved after each update and never
/// moves past one that failed for a passing reason (the database): that
/// update is fetched again after a backoff.
pub(crate) async fn run(relay: Relay, bot: Arc<Bot>) {
    if let Some(rx) = lock(&bot.replies_rx).take() {
        tokio::spawn(reply_worker(Arc::clone(&bot), rx));
    }
    let mut backoff = Duration::from_secs(1);
    let wait = |backoff: &mut Duration| {
        let d = *backoff;
        *backoff = (*backoff * 2).min(Duration::from_mins(1));
        tokio::time::sleep(d)
    };
    let mut offset: i64 = loop {
        match sqlx::query_scalar::<_, String>("SELECT value FROM kv WHERE key = $1")
            .bind(OFFSET_KEY)
            .fetch_optional(&relay.db)
            .await
        {
            Ok(v) => break v.and_then(|v| v.parse().ok()).unwrap_or(0),
            Err(e) => {
                tracing::warn!(error = %e, "telegram offset not readable; retrying");
                wait(&mut backoff).await;
            }
        }
    };
    loop {
        let started = tokio::time::Instant::now();
        let updates = bot
            .call(
                "getUpdates",
                &json!({"offset": offset, "timeout": 25, "allowed_updates": ["message"]}),
            )
            .await;
        let list = match updates {
            Ok(Value::Array(list)) => list,
            Ok(_) => Vec::new(),
            Err(e) if e.contains("409") => {
                tracing::error!(error = %e, "telegram getUpdates conflict: another process polls this bot or a webhook is set (deleteWebhook); only one relay may poll a bot");
                wait(&mut backoff).await;
                continue;
            }
            Err(e) => {
                tracing::warn!(error = %e, "telegram getUpdates failed");
                wait(&mut backoff).await;
                continue;
            }
        };
        if list.is_empty() {
            // An empty answer that came at once must not spin.
            tokio::time::sleep_until(started + Duration::from_millis(250)).await;
            continue;
        }
        let mut failed = false;
        for u in &list {
            let id = u["update_id"].as_i64().unwrap_or(0);
            if id < offset {
                continue;
            }
            let step = async {
                inbound(&relay, &bot, u).await?;
                sqlx::query(
                    "INSERT INTO kv (key, value) VALUES ($1, $2)
                     ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
                )
                .bind(OFFSET_KEY)
                .bind((id + 1).to_string())
                .execute(&relay.db)
                .await
                .map_err(Error::from)
            };
            if let Err(e) = step.await {
                tracing::warn!(error = %e, "telegram update not handled; retrying");
                failed = true;
                break;
            }
            offset = id + 1;
        }
        if failed {
            wait(&mut backoff).await;
        } else {
            backoff = Duration::from_secs(1);
        }
    }
}

/// One update from Telegram: link, confirm, unlink, forward or a notice.
/// `Err` only for passing failures (the database); the update is retried.
async fn inbound(relay: &Relay, bot: &Bot, u: &Value) -> Result<(), Error> {
    let Some(m) = u.get("message") else {
        return Ok(());
    };
    let Some(chat) = m.pointer("/chat/id").and_then(Value::as_i64) else {
        return Ok(());
    };
    let private = m.pointer("/chat/type").and_then(Value::as_str) == Some("private");
    let text = m["text"].as_str().unwrap_or_default().trim();
    let routed: Option<String> = sqlx::query_scalar(
        "SELECT instance_id::text FROM routes WHERE kind = 'telegram_chat' AND key = $1",
    )
    .bind(chat.to_string())
    .fetch_optional(&relay.db)
    .await?;
    if private {
        if let Some(token) = text
            .strip_prefix("/start ")
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            return start(relay, bot, chat, token, routed.as_deref()).await;
        }
        let pending = lock(&bot.confirm)
            .remove(&chat)
            .filter(|(_, at)| at.elapsed() < CONFIRM_TTL);
        if let Some((token, _)) = pending {
            if text.eq_ignore_ascii_case("yes") {
                return confirm(relay, bot, m, chat, &token).await;
            }
            bot.say(
                chat,
                "Not linked. Open the link from your Octipus settings again to retry.",
            );
            return Ok(());
        }
    }
    match routed {
        Some(instance) if private && text == "/unlink" => {
            // Queued first: the install must hear of it even if this fails later.
            let body = json!({"chat_id": chat, "user_id": m.pointer("/from/id")});
            match crate::enqueue_json(&relay.db, &instance, "unlink", &body).await {
                Err(Error::Internal(e)) => return Err(Error::Internal(e)),
                Err(e) => tracing::warn!(instance_id = %instance, error = %e, "unlink not queued"),
                Ok(_) => {}
            }
            sqlx::query("DELETE FROM routes WHERE kind = 'telegram_chat' AND key = $1")
                .bind(chat.to_string())
                .execute(&relay.db)
                .await?;
            tracing::info!(instance_id = %instance, "telegram chat unlinked");
            bot.say(chat, "Unlinked from your Octipus. Open a new link from your Octipus settings to link again.");
            Ok(())
        }
        Some(instance) => match crate::enqueue_json(&relay.db, &instance, "telegram", u).await {
            Ok(_) => Ok(()),
            Err(Error::Internal(e)) => Err(Error::Internal(e)),
            // Queue full or install disabled: dropped, and the chat is told.
            Err(_) => {
                bot.tell(chat, NOT_PICKING_UP);
                Ok(())
            }
        },
        None if private => {
            bot.tell(chat, NOT_LINKED);
            Ok(())
        }
        None => Ok(()),
    }
}

/// `/start <token>`: names the install and account and asks for YES.
async fn start(
    relay: &Relay,
    bot: &Bot,
    chat: i64,
    token: &str,
    routed: Option<&str>,
) -> Result<(), Error> {
    let link: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT l.instance_id::text, i.name, l.account FROM pending_links l
         JOIN instances i ON i.id = l.instance_id
         WHERE l.token_hash = $1 AND l.kind = 'telegram' AND l.expires_at > now()
           AND i.disabled_at IS NULL",
    )
    .bind(hash(token))
    .fetch_optional(&relay.db)
    .await?;
    let Some((instance, name, account)) = link else {
        bot.say(chat, EXPIRED);
        return Ok(());
    };
    if routed.is_some_and(|r| r != instance) {
        bot.say(chat, "This chat is linked to another Octipus install. Send /unlink here first, then open the link again.");
        return Ok(());
    }
    {
        let mut confirm = lock(&bot.confirm);
        // ponytail: cleared at the cap; a chat then opens its link again.
        if confirm.len() >= 10_000 {
            confirm.clear();
        }
        confirm.insert(chat, (token.to_owned(), Instant::now()));
    }
    let account = account.as_deref().unwrap_or("unknown");
    bot.say(
        chat,
        format!("Link this chat to the Octipus install \"{name}\" (account {account})? Reply YES within 10 minutes."),
    );
    Ok(())
}

/// YES after `/start <token>`: spends the token, queues the `link` row for
/// the instance, routes the chat.
async fn confirm(relay: &Relay, bot: &Bot, m: &Value, chat: i64, token: &str) -> Result<(), Error> {
    let routed: Option<String> = sqlx::query_scalar(
        "SELECT instance_id::text FROM routes WHERE kind = 'telegram_chat' AND key = $1",
    )
    .bind(chat.to_string())
    .fetch_optional(&relay.db)
    .await?;
    let link: Option<String> = sqlx::query_scalar(
        "SELECT instance_id::text FROM pending_links
         WHERE token_hash = $1 AND kind = 'telegram' AND expires_at > now()",
    )
    .bind(hash(token))
    .fetch_optional(&relay.db)
    .await?;
    let Some(instance) = link else {
        bot.say(chat, EXPIRED);
        return Ok(());
    };
    if routed.as_deref().is_some_and(|r| r != instance) {
        bot.say(chat, "This chat is linked to another Octipus install. Send /unlink here first, then open the link again.");
        return Ok(());
    }
    // One transaction: the token is spent exactly when the link row and the
    // route exist (a route without its link row would forward to an install
    // that does not know the user).
    let mut tx = relay.db.begin().await?;
    let spent = sqlx::query("DELETE FROM pending_links WHERE token_hash = $1")
        .bind(hash(token))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if spent == 0 {
        bot.say(chat, EXPIRED);
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO routes (kind, key, instance_id) VALUES ('telegram_chat', $1, $2::uuid)
         ON CONFLICT DO NOTHING",
    )
    .bind(chat.to_string())
    .bind(&instance)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let body = json!({
        "token": token,
        "chat_id": chat,
        "user_id": m.pointer("/from/id"),
        "username": m.pointer("/from/username"),
        "first_name": m.pointer("/from/first_name"),
    });
    if let Err(e) = crate::enqueue_json(&relay.db, &instance, "link", &body).await {
        // Undo the route so the chat is not forwarded to an install that
        // never heard of it.
        sqlx::query("DELETE FROM routes WHERE kind = 'telegram_chat' AND key = $1")
            .bind(chat.to_string())
            .execute(&relay.db)
            .await?;
        tracing::warn!(instance_id = %instance, error = %e, "telegram link not queued");
        bot.say(chat, NOT_PICKING_UP);
        return Ok(());
    }
    tracing::info!(instance_id = %instance, "telegram chat linked");
    bot.say(
        chat,
        "Linked to your Octipus. Write here to talk to it; send /unlink to disconnect.",
    );
    Ok(())
}

/// `POST /v1/telegram/link-token` `{account?}`: a one-use `t.me` link that
/// routes the chat confirming it to the calling instance.
async fn link_token(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    body: Bytes,
) -> Result<Json<Value>, Error> {
    let bot = relay
        .telegram
        .as_ref()
        .ok_or(Error::NotFound("telegram is off"))?;
    let account = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|b| b["account"].as_str().map(|a| a.trim().to_owned()))
        .filter(|a| !a.is_empty());
    if account.as_ref().is_some_and(|a| a.chars().count() > 100) {
        return Err(Error::BadRequest("account: at most 100 characters"));
    }
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pending_links WHERE instance_id = $1::uuid AND expires_at > now()",
    )
    .bind(&i.id)
    .fetch_one(&relay.db)
    .await?;
    if live >= MAX_PENDING_LINKS {
        return Err(Error::TooMany(
            "too many open Telegram links; try again later",
        ));
    }
    let me = bot.me().await?;
    let username = me["username"]
        .as_str()
        .ok_or_else(|| Error::Internal("getMe without username".into()))?;
    let token = random_code(16)?;
    let expires: String = sqlx::query_scalar(
        "INSERT INTO pending_links (token_hash, instance_id, kind, expires_at, account)
         VALUES ($1, $2::uuid, 'telegram', now() + make_interval(mins => $3), $4)
         RETURNING to_json(expires_at)#>>'{}'",
    )
    .bind(hash(&token))
    .bind(&i.id)
    .bind(LINK_TTL_MINS)
    .bind(account)
    .fetch_one(&relay.db)
    .await?;
    Ok(Json(json!({
        "token": token,
        "url": format!("https://t.me/{username}?start={token}"),
        "expires_at": expires,
    })))
}

/// `DELETE /v1/telegram/chats/{chat}`: the instance drops one of its own
/// chats (its user unbound it).
async fn revoke(
    State(relay): State<Relay>,
    Extension(i): Extension<Instance>,
    Path(chat): Path<String>,
) -> Result<StatusCode, Error> {
    let chat: i64 = chat
        .parse()
        .map_err(|_| Error::BadRequest("chat must be a number"))?;
    let n = sqlx::query(
        "DELETE FROM routes WHERE kind = 'telegram_chat' AND key = $1 AND instance_id = $2::uuid",
    )
    .bind(chat.to_string())
    .bind(&i.id)
    .execute(&relay.db)
    .await?
    .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("no such chat for this install"));
    }
    tracing::info!(instance_id = %i.id, "telegram chat revoked by its install");
    if let Some(bot) = &relay.telegram {
        bot.say(chat, "This chat was unlinked in Octipus.");
    }
    Ok(StatusCode::NO_CONTENT)
}

// ── outbound: the Bot API emulation ─────────────────────────────────────

/// Telegram's own error shape.
fn tg_err(code: u16, description: &str) -> Response {
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST);
    (
        status,
        Json(json!({"ok": false, "error_code": code, "description": description})),
    )
        .into_response()
}

fn tg_ok(result: &Value) -> Response {
    Json(json!({"ok": true, "result": result})).into_response()
}

/// The instance behind `bot<token>`, or the Telegram-shaped refusal.
async fn caller(relay: &Relay, bot: &str) -> Result<Instance, Response> {
    let token = bot
        .strip_prefix("bot")
        .ok_or_else(|| tg_err(404, "Not Found"))?;
    instance_for_token(&relay.db, token)
        .await
        .map_err(|e| match e {
            Error::Unauthorized => tg_err(401, "Unauthorized"),
            Error::Forbidden(m) => tg_err(403, &format!("Forbidden: {m}")),
            e => e.into_response(),
        })
}

/// The file field of each upload method.
fn media_field(method: &str) -> Option<&'static str> {
    Some(match method {
        "sendPhoto" => "photo",
        "sendDocument" => "document",
        "sendAudio" => "audio",
        "sendVideo" => "video",
        "sendVoice" => "voice",
        _ => return None,
    })
}

/// The parameters passed on for a send method; everything else is dropped
/// (e.g. `reply_parameters`, which could quote another install's chat).
fn allowed(method: &str, name: &str) -> bool {
    match method {
        "sendMessage" => matches!(
            name,
            "chat_id" | "text" | "parse_mode" | "reply_to_message_id" | "message_thread_id"
        ),
        "sendChatAction" => matches!(name, "chat_id" | "action" | "message_thread_id"),
        m => {
            media_field(m) == Some(name)
                || matches!(
                    name,
                    "chat_id"
                        | "caption"
                        | "parse_mode"
                        | "reply_to_message_id"
                        | "message_thread_id"
                )
        }
    }
}

async fn api(
    State(relay): State<Relay>,
    Path((bot_token, method)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(bot) = relay.telegram.clone() else {
        return tg_err(404, "Not Found");
    };
    let i = match caller(&relay, &bot_token).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    // Read only now: an unknown token must not make the relay buffer an upload.
    let Ok(body) = axum::body::to_bytes(body, MAX_UPLOAD).await else {
        return tg_err(413, "Request Entity Too Large");
    };
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let result = match method.as_str() {
        "getMe" => bot
            .me()
            .await
            .map(|me| tg_ok(&me))
            .map_err(IntoResponse::into_response),
        "getUpdates" => updates(&relay, &i, &body).await,
        "getFile" => get_file(&bot, &i, &body).await,
        m if m == "sendMessage" || m == "sendChatAction" || media_field(m).is_some() => {
            send(&relay, &bot, &i, m, ct, &body).await
        }
        _ => Err(tg_err(404, "Not Found: method not found")),
    };
    result.unwrap_or_else(|r| r)
}

/// A JSON body as an object (an empty body is `{}`).
fn object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(tg_err(400, "Bad Request: JSON object expected")),
    }
}

/// `getUpdates`: this instance's queued `telegram` rows; `update_id` is the
/// row's seq, so `offset` acknowledges by seq (see [`crate::rows_after`]).
async fn updates(relay: &Relay, i: &Instance, body: &[u8]) -> Result<Response, Response> {
    let p = object(body)?;
    let offset = p.get("offset").and_then(Value::as_i64).unwrap_or(0);
    let wait = Duration::from_secs(
        p.get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(crate::MAX_WAIT_SECS),
    );
    let after = offset.saturating_sub(1).max(0);
    let rows = match crate::rows_after(relay, &i.id, after, true, wait).await {
        Err(Error::Conflict(_)) => {
            // The adapter's offset outlived a restore of the relay's database:
            // continue numbering past it instead of refusing forever, but
            // never by more than a million (a bogus offset stays refused).
            sqlx::query(
                "UPDATE instances SET next_seq = GREATEST(next_seq, LEAST($2, next_seq + 1000000))
                 WHERE id = $1::uuid",
            )
            .bind(&i.id)
            .bind(after)
            .execute(&relay.db)
            .await
            .map_err(|e| Error::from(e).into_response())?;
            crate::rows_after(relay, &i.id, after, true, wait).await
        }
        r => r,
    }
    .map_err(|e| match e {
        Error::Conflict(_) => tg_err(400, "Bad Request: offset is too far ahead"),
        e => e.into_response(),
    })?;
    let list: Vec<Value> = rows
        .into_iter()
        .filter_map(|(seq, _, body, _)| {
            let mut u: Value = serde_json::from_slice(&body).ok()?;
            u["update_id"] = json!(seq);
            Some(u)
        })
        .collect();
    Ok(tg_ok(&Value::Array(list)))
}

/// `getFile`, remembering the returned path for this instance's download.
async fn get_file(bot: &Bot, i: &Instance, body: &[u8]) -> Result<Response, Response> {
    let p = object(body)?;
    let Some(id) = p.get("file_id").and_then(Value::as_str) else {
        return Err(tg_err(400, "Bad Request: file_id required"));
    };
    // ponytail: file_ids are unguessable and only reach an instance through
    // its own chats' updates, so getFile itself is not checked per chat.
    let (status, v) = forward(bot, "getFile", ForwardBody::Json(json!({"file_id": id}))).await?;
    if let Some(path) = v.pointer("/result/file_path").and_then(Value::as_str) {
        let mut files = lock(&bot.files);
        // ponytail: O(n) prune per getFile; a timed sweep if this map grows large.
        files.retain(|_, at| at.elapsed() < FILE_TTL);
        files.insert((path.to_owned(), i.id.clone()), Instant::now());
    }
    Ok((status, Json(v)).into_response())
}

/// `/tg/file/bot<token>/<path>`: a download `getFile` gave this instance.
async fn file(
    State(relay): State<Relay>,
    Path((bot_token, path)): Path<(String, String)>,
) -> Response {
    let Some(bot) = relay.telegram.clone() else {
        return tg_err(404, "Not Found");
    };
    let i = match caller(&relay, &bot_token).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    let mine = lock(&bot.files)
        .get(&(path.clone(), i.id))
        .is_some_and(|at| at.elapsed() < FILE_TTL);
    if !mine {
        return tg_err(404, "Not Found");
    }
    let url = format!("{}/file/bot{}/{path}", bot.base, bot.token);
    match bot.http.get(url).send().await {
        Ok(res) => {
            let status =
                StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            match res.bytes().await {
                Ok(b) => (status, b).into_response(),
                Err(_) => tg_err(502, "Bad Gateway"),
            }
        }
        Err(_) => tg_err(502, "Bad Gateway"),
    }
}

enum ForwardBody {
    Json(Value),
    Multipart(String, Vec<u8>),
}

/// Calls Telegram with the official token; its status and JSON answer.
async fn forward(
    bot: &Bot,
    method: &str,
    body: ForwardBody,
) -> Result<(StatusCode, Value), Response> {
    let req = bot.http.post(bot.url(method));
    let req = match body {
        ForwardBody::Json(v) => req.json(&v),
        ForwardBody::Multipart(ct, b) => req.header(header::CONTENT_TYPE, ct).body(b),
    };
    let res = req.send().await.map_err(|e| {
        tracing::warn!(method, error = %e.without_url(), "telegram call failed");
        tg_err(502, "Bad Gateway")
    })?;
    let status = StatusCode::from_u16(res.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let v = res
        .json::<Value>()
        .await
        .map_err(|_| tg_err(502, "Bad Gateway"))?;
    Ok((status, v))
}

/// A send method: the chat must be routed to the caller, within its rate.
async fn send(
    relay: &Relay,
    bot: &Bot,
    i: &Instance,
    method: &str,
    ct: &str,
    body: &[u8],
) -> Result<Response, Response> {
    // Only numeric ids: a `@channel` name could be any chat. The parsed
    // number replaces what was sent, so Telegram reads what was checked.
    let number = |c: Option<String>| {
        c.and_then(|c| c.parse::<i64>().ok())
            .ok_or_else(|| tg_err(400, "Bad Request: chat_id must be a number"))
    };
    let (chat, out) = if ct.starts_with("multipart/form-data") {
        let parts = boundary(ct)
            .and_then(|b| parse_multipart(body, b))
            .ok_or_else(|| tg_err(400, "Bad Request: malformed multipart body"))?;
        let mut kept: Vec<Part> = Vec::new();
        for p in parts {
            if kept.iter().any(|k| k.name == p.name) {
                return Err(tg_err(400, "Bad Request: duplicate parameter"));
            }
            if allowed(method, &p.name) {
                kept.push(p);
            }
        }
        let field = kept.iter_mut().find(|p| p.name == "chat_id");
        let chat = number(
            field
                .as_ref()
                .map(|p| String::from_utf8_lossy(&p.data).trim().to_owned()),
        )?;
        if let Some(p) = field {
            p.data = chat.to_string().into_bytes();
        }
        let (ct, b) = build_multipart(&kept).map_err(IntoResponse::into_response)?;
        (chat, ForwardBody::Multipart(ct, b))
    } else {
        let mut p = object(body)?;
        p.retain(|k, _| allowed(method, k));
        let chat = number(p.get("chat_id").map(|v| match v {
            Value::String(s) => s.trim().to_owned(),
            v => v.to_string(),
        }))?;
        p.insert("chat_id".into(), json!(chat));
        (chat, ForwardBody::Json(Value::Object(p)))
    };
    let (linked, per_min): (bool, i64) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM routes WHERE kind = 'telegram_chat' AND key = $2
                        AND instance_id = $1::uuid),
                COALESCE((SELECT (limits->>'telegram_per_min')::bigint FROM instances
                          WHERE id = $1::uuid), $3)",
    )
    .bind(&i.id)
    .bind(chat.to_string())
    .bind(DEFAULT_PER_MIN)
    .fetch_one(&relay.db)
    .await
    .map_err(|e| Error::from(e).into_response())?;
    if !linked {
        return Err(tg_err(403, "Forbidden: chat not linked to this install"));
    }
    if method != "sendChatAction"
        && let Err(retry) = bot.spend(&i.id, per_min)
    {
        tracing::warn!(instance_id = %i.id, "telegram outbound limit reached");
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "ok": false, "error_code": 429,
                "description": format!("Too Many Requests: retry after {retry}"),
                "parameters": {"retry_after": retry},
            })),
        )
            .into_response());
    }
    let (status, v) = forward(bot, method, out).await?;
    Ok((status, Json(v)).into_response())
}

// ── multipart, just enough for the adapter's uploads ────────────────────

struct Part {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    data: Vec<u8>,
}

fn boundary(ct: &str) -> Option<&str> {
    ct.split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))
        .map(|b| b.trim_matches('"'))
        .filter(|b| !b.is_empty())
}

fn find(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

/// A `Content-Disposition` parameter (`name`, `filename`), unquoted.
fn param(disposition: &str, key: &str) -> Option<String> {
    disposition.split(';').find_map(|p| {
        let (k, v) = p.trim().split_once('=')?;
        (k.eq_ignore_ascii_case(key)).then(|| v.trim().trim_matches('"').to_owned())
    })
}

/// The parts of a `multipart/form-data` body, or `None` when it is not one.
fn parse_multipart(body: &[u8], boundary: &str) -> Option<Vec<Part>> {
    let first = format!("--{boundary}").into_bytes();
    let next = format!("\r\n--{boundary}").into_bytes();
    let mut at = find(body, 0, &first)? + first.len();
    let mut parts = Vec::new();
    loop {
        let rest = body.get(at..)?;
        if rest.starts_with(b"--") {
            return Some(parts);
        }
        at += rest.starts_with(b"\r\n").then_some(2)?;
        let end = find(body, at, &next)?;
        let part = &body[at..end];
        let split = find(part, 0, b"\r\n\r\n")?;
        let head = std::str::from_utf8(&part[..split]).ok()?;
        let mut disposition = None;
        let mut content_type = None;
        for line in head.split("\r\n") {
            let (k, v) = line.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-disposition") {
                // Two dispositions could be read differently by Telegram.
                if disposition.replace(v.trim()).is_some() {
                    return None;
                }
            } else if k.trim().eq_ignore_ascii_case("content-type") {
                content_type = Some(v.trim().to_owned());
            }
        }
        let disposition = disposition?;
        parts.push(Part {
            name: param(disposition, "name")?,
            filename: param(disposition, "filename"),
            content_type,
            data: part[split + 4..].to_vec(),
        });
        at = end + next.len();
    }
}

/// The checked parts as a fresh body, so Telegram reads what was checked.
fn build_multipart(parts: &[Part]) -> Result<(String, Vec<u8>), Error> {
    let boundary = format!("relay{}", random_code(18)?.replace(['-', '_'], "x"));
    let clean = |s: &str| s.replace(['"', '\r', '\n'], "_");
    let mut body = Vec::new();
    for p in parts {
        let mut head = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"",
            clean(&p.name)
        );
        if let Some(f) = &p.filename {
            let _ = write!(head, "; filename=\"{}\"", clean(f));
        }
        if let Some(t) = &p.content_type {
            let _ = write!(head, "\r\nContent-Type: {}", clean(t));
        }
        head.push_str("\r\n\r\n");
        body.extend_from_slice(head.as_bytes());
        body.extend_from_slice(&p.data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_round_trips_and_ambiguity_is_refused() {
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n42\r\n--XX\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNG\r\n--XX\r\nDATA\r\n--XX--\r\n";
        let parts = parse_multipart(body, "XX");
        assert!(parts.is_none(), "a part without headers is malformed");
        let body = b"--XX\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n42\r\n--XX\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nP\r\nNG\r\n--XX--\r\n";
        let parts = parse_multipart(body, "XX").unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            (parts[0].name.as_str(), parts[0].data.as_slice()),
            ("chat_id", &b"42"[..])
        );
        assert_eq!(parts[1].filename.as_deref(), Some("a.png"));
        assert_eq!(parts[1].data, b"P\r\nNG");
        let (ct, rebuilt) = build_multipart(&parts).unwrap();
        let again = parse_multipart(&rebuilt, boundary(&ct).unwrap()).unwrap();
        assert_eq!(again[1].data, b"P\r\nNG");
        let twice = b"--XX\r\nContent-Disposition: form-data; name=\"a\"\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n1\r\n--XX--\r\n";
        assert!(parse_multipart(twice, "XX").is_none());
        assert!(allowed("sendPhoto", "photo") && !allowed("sendPhoto", "document"));
        assert!(!allowed("sendMessage", "reply_parameters"));
    }
}
