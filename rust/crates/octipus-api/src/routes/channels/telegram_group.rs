//! Telegram groups on the group-channel rules (src/channels/telegram/group.ts
//! and the `groupDeps` of telegram/index.ts).
//!
//! Addressing: `@botname`, a text mention of the bot, `/cmd@botname`, or a
//! reply to the bot. A group is one thread (`main`); a forum topic is a
//! thread. The Bot API cannot read history, so the transcript is what the
//! bot saw ([`group::record`]).

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;
use sqlx::PgPool;

use super::super::group::{
    self, BUFFER_BOT_ID, Buffered, ContextQuery, Dispatch, GroupDeps, GroupInbound, HintTarget,
    Hints, PlatformText, Post,
};
use super::super::registry::{Channel, Outbound};
use super::super::{MAIN_THREAD, group_store};
use super::Telegram;
use crate::AppState;

static HINTS: std::sync::LazyLock<Hints> = std::sync::LazyLock::new(|| {
    Hints::new(PlatformText {
        platform: "Telegram",
        link_how: "send me /link in a private chat",
        take_also: "or reply to a message with `@Octipus take this`",
        follow_how: "reply to my messages to continue",
    })
});

/// The commands the group rules handle themselves (`/join` reads as `join`).
const GROUP_COMMANDS: [&str; 3] = ["join", "leave", "link"];

/// `isGroupChat`.
pub(super) fn is_group_chat(m: &Value) -> bool {
    matches!(
        m.pointer("/chat/type").and_then(Value::as_str),
        Some("group" | "supergroup")
    )
}

/// `telegramName`: first and last name, else the username, else the id.
pub(super) fn name_of(from: Option<&Value>) -> String {
    let Some(f) = from else {
        return "a member".into();
    };
    let s = |k: &str| f.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let full: Vec<&str> = [s("first_name"), s("last_name")]
        .into_iter()
        .flatten()
        .collect();
    if !full.is_empty() {
        return full.join(" ");
    }
    s("username").map_or_else(
        || f.get("id").map(Value::to_string).unwrap_or_default(),
        str::to_owned,
    )
}

/// `telegramThread`: the forum topic, or the group's single thread.
fn thread_of(m: &Value) -> String {
    match (
        m.get("is_topic_message").and_then(Value::as_bool),
        m.get("message_thread_id").and_then(Value::as_i64),
    ) {
        (Some(true), Some(t)) if t != 0 => t.to_string(),
        _ => MAIN_THREAD.into(),
    }
}

/// `telegramPermalink`: supergroups only.
fn permalink(chat: &str, id: &str) -> Option<String> {
    chat.strip_prefix("-100")
        .map(|c| format!("https://t.me/c/{c}/{id}"))
}

fn utf16_slice(s: &str, from: usize, to: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    String::from_utf16_lossy(
        u.get(from.min(u.len())..to.min(u.len()))
            .unwrap_or_default(),
    )
}

/// The text without the bot's mentions (`@bot`, a text mention, `/cmd@bot`
/// as `cmd` for the group commands), and whether there was one.
fn strip_mentions(
    source: &str,
    entities: Option<&Value>,
    me_id: i64,
    me_name: Option<&str>,
) -> (String, bool) {
    let bot_name = me_name.map(|u| format!("@{u}").to_lowercase());
    let mut entities: Vec<&Value> = entities
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let off = |e: &Value| {
        e.get("offset")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    };
    entities.sort_by_key(|e| std::cmp::Reverse(off(e)));
    // Entity offsets are UTF-16 units; cut from the end so earlier ones stay valid.
    let mut text = source.to_owned();
    let mut mentioned = false;
    for e in entities {
        let (o, len) = (
            off(e),
            e.get("length")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
        );
        let part = utf16_slice(source, o, o + len);
        let kind = e.get("type").and_then(Value::as_str).unwrap_or_default();
        let total = text.encode_utf16().count();
        if (kind == "mention" && Some(part.to_lowercase()) == bot_name)
            || (kind == "text_mention"
                && e.pointer("/user/id").and_then(Value::as_i64) == Some(me_id))
        {
            mentioned = true;
            text = utf16_slice(&text, 0, o) + &utf16_slice(&text, o + len, total);
        } else if kind == "bot_command" && o == 0 {
            // A bare `/help` goes to every bot in the group: only `/cmd@thisbot` is ours.
            let body = part.get(1..).unwrap_or_default();
            let (name, target) = body
                .split_once('@')
                .map_or((body, None), |(n, t)| (n, Some(t)));
            let Some(target) = target else { continue };
            if Some(format!("@{target}").to_lowercase()) != bot_name {
                continue;
            }
            mentioned = true;
            let lower = name.to_lowercase();
            let replacement = if GROUP_COMMANDS.contains(&lower.as_str()) {
                lower
            } else {
                format!("/{name}")
            };
            text = replacement + &utf16_slice(&text, o + len, total);
        }
    }
    (text, mentioned)
}

/// `toTelegramGroupInbound`: `None` outside a group or from a bot.
pub(super) fn to_inbound(m: &Value, me_id: i64, me_name: Option<&str>) -> Option<GroupInbound> {
    static WS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new("[ \t]+").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    if !is_group_chat(m) {
        return None;
    }
    let from = m.get("from")?;
    if from.get("is_bot").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let (source, entities) = match m.get("text").and_then(Value::as_str) {
        Some(t) => (t, m.get("entities")),
        None => (
            m.get("caption").and_then(Value::as_str).unwrap_or_default(),
            m.get("caption_entities"),
        ),
    };
    let (text, mentioned) = strip_mentions(source, entities, me_id, me_name);
    let id = |v: &Value| v.get("message_id").and_then(Value::as_i64);
    let reply = m.get("reply_to_message").filter(|r| {
        // In a forum every message "replies" to the topic's first message.
        !(m.get("is_topic_message").and_then(Value::as_bool) == Some(true)
            && id(r) == m.get("message_thread_id").and_then(Value::as_i64))
    });
    let num = |p: &str| m.pointer(p).map(Value::to_string);
    let has = |k: &str| {
        m.get(k)
            .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
    };
    Some(GroupInbound {
        user: num("/from/id")?,
        channel: num("/chat/id")?,
        message: num("/message_id")?,
        thread: None,
        reply_thread: thread_of(m),
        text: WS.replace_all(&text, " ").trim().to_owned(),
        mentioned,
        replied_to_bot: reply
            .and_then(|r| r.pointer("/from/id"))
            .and_then(Value::as_i64)
            == Some(me_id),
        reply_to: reply.map(|r| Post {
            id: id(r).map(|i| i.to_string()).unwrap_or_default(),
            text: r
                .get("text")
                .or_else(|| r.get("caption"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            user: r.pointer("/from/id").map(Value::to_string),
            thread: None,
        }),
        has_files: has("photo") || has("document") || has("voice"),
        attachments: Vec::new(),
    })
}

fn iso(secs: Option<i64>) -> String {
    let ms = secs.map_or_else(|| chrono::Utc::now().timestamp_millis(), |s| s * 1000);
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// The platform calls for one group message.
struct Deps {
    tg: Arc<Telegram>,
    state: Arc<AppState>,
    msg: Value,
    bot_id: String,
    bot: String,
}

impl Deps {
    async fn send_direct(&self, user: &str, text: &str) -> bool {
        match self.tg.send(user, &Outbound::text(text)).await {
            Ok(_) => true,
            Err(err) => {
                tracing::debug!(%err, "Telegram direct message failed (the user may not have started a chat with the bot)");
                false
            }
        }
    }
}

impl GroupDeps for Deps {
    fn kind(&self) -> &'static str {
        "telegram"
    }
    fn db(&self) -> Option<&PgPool> {
        self.state.db().ok()
    }
    fn bot_user_id(&self) -> Option<&str> {
        Some(&self.bot_id)
    }
    fn bot(&self) -> &str {
        &self.bot
    }
    fn hints(&self) -> &Hints {
        &HINTS
    }
    fn should_send_hint(&self, key: &str) -> bool {
        group_store::should_send_hint(&format!("telegram:{key}"))
    }
    fn channel_label<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            self.msg
                .pointer("/chat/title")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    }
    fn display_name<'a>(&'a self, user: &'a str) -> BoxFuture<'a, String> {
        Box::pin(async move { self.tg.name(user).unwrap_or_else(|| "a member".into()) })
    }
    fn post_private<'a>(
        &'a self,
        user: &'a str,
        text: &'a str,
        at: &'a HintTarget,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.send_direct(user, text).await {
                return;
            }
            // No private chat with the bot yet: answer in place. Hints carry no secrets.
            let out = Outbound {
                content: text.into(),
                thread_id: Some(thread_of(&self.msg)),
                reply_to: Some(at.message.clone()),
                attachments: Vec::new(),
            };
            if let Err(err) = self.tg.send(&at.channel, &out).await {
                tracing::error!(%err, "Telegram group: hint failed");
            }
        })
    }
    fn post_in_thread<'a>(
        &'a self,
        chat: &'a str,
        thread: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let out = Outbound {
                content: text.into(),
                thread_id: Some(thread.into()),
                reply_to: None,
                attachments: Vec::new(),
            };
            if let Err(err) = self.tg.send(chat, &out).await {
                tracing::error!(%err, "Telegram group: posting failed");
            }
        })
    }
    fn read_context<'a>(&'a self, q: &'a ContextQuery) -> BoxFuture<'a, String> {
        Box::pin(async move {
            group::render_context(
                &group::messages("telegram", &q.channel, &q.reply_thread),
                &q.message,
                &[BUFFER_BOT_ID],
                q.label.as_deref(),
                q.reply_thread != MAIN_THREAD,
                &group::fence_tag(),
            )
        })
    }
    fn read_message<'a>(&'a self, chat: &'a str, id: &'a str) -> BoxFuture<'a, Option<Post>> {
        Box::pin(async move {
            let m = group::find_message("telegram", chat, &thread_of(&self.msg), id)?;
            Some(Post {
                id: m.id,
                text: m.text,
                user: if m.author_id.as_deref() == Some(BUFFER_BOT_ID) {
                    Some(self.bot_id.clone())
                } else {
                    m.author_id
                },
                thread: None,
            })
        })
    }
    fn permalink<'a>(&'a self, chat: &'a str, id: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { permalink(chat, id) })
    }
    fn forget(&self, chat: &str) {
        self.tg.forget_group(chat);
        group::forget_chat("telegram", chat);
    }
    fn seen(&self, msg: &GroupInbound, _: &group_store::GroupChannel) {
        self.tg.mark_group(&msg.channel);
        // The message replied to is often the only way the bot sees it (privacy mode).
        if let Some(reply) = msg.reply_to.as_ref().filter(|r| !r.text.is_empty())
            && group::find_message("telegram", &msg.channel, &msg.reply_thread, &reply.id).is_none()
        {
            let bot = reply.user.as_deref() == Some(self.bot_id.as_str());
            group::record(
                "telegram",
                &msg.channel,
                &msg.reply_thread,
                Buffered {
                    id: reply.id.clone(),
                    author: if bot {
                        "Octipus".into()
                    } else {
                        name_of(self.msg.pointer("/reply_to_message/from"))
                    },
                    author_id: if bot {
                        Some(BUFFER_BOT_ID.into())
                    } else {
                        reply.user.clone()
                    },
                    text: reply.text.clone(),
                    at: iso(self
                        .msg
                        .pointer("/reply_to_message/date")
                        .and_then(Value::as_i64)),
                    addressed: false,
                },
            );
        }
        if !msg.text.is_empty() {
            group::record(
                "telegram",
                &msg.channel,
                &msg.reply_thread,
                Buffered {
                    id: msg.message.clone(),
                    author: self.tg.name(&msg.user).unwrap_or_else(|| "a member".into()),
                    author_id: Some(msg.user.clone()),
                    text: msg.text.clone(),
                    at: iso(self.msg.get("date").and_then(Value::as_i64)),
                    addressed: msg.mentioned || msg.replied_to_bot,
                },
            );
        }
    }
    fn dispatch<'a>(&'a self, mut d: Dispatch) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            // The files are resolved only for a message that becomes a turn.
            if d.message.has_files {
                d.message.attachments = self.tg.attachments(&self.msg).await;
            }
            let ch: Arc<dyn Channel> = self.tg.clone();
            group::run_turn(&self.state, &ch, d).await;
        })
    }
}

/// A group message: the group-channel rules; `allowedUsers` limits who may
/// use the bot, so other senders are ignored without a public reply.
pub(super) async fn handle(tg: Arc<Telegram>, state: Arc<AppState>, m: Value) {
    let Some((me_id, me_name)) = tg.me() else {
        return;
    };
    let Some(inbound) = to_inbound(&m, me_id, me_name.as_deref()) else {
        return;
    };
    if !tg.allowed.is_empty() && !tg.allowed.contains(&inbound.user) {
        return;
    }
    tg.remember_name(&inbound.user, name_of(m.get("from")));
    let chat = inbound.channel.clone();
    let deps = Deps {
        tg,
        state,
        msg: m,
        bot_id: me_id.to_string(),
        bot: format!("@{}", me_name.unwrap_or_default()),
    };
    if let Err(err) = group::handle_message(inbound, &deps).await {
        tracing::error!(%err, chat, "Telegram group message handling failed");
    }
}

/// `message:migrate_to_chat_id`: a group upgraded to a supergroup keeps its enrolment.
pub(super) async fn migrate(tg: &Telegram, state: &AppState, m: &Value) {
    let (Some(from), Some(to)) = (
        m.pointer("/chat/id").map(Value::to_string),
        m.get("migrate_to_chat_id").map(Value::to_string),
    ) else {
        return;
    };
    let Ok(db) = state.db() else {
        return;
    };
    match group_store::move_chat(db, "telegram", &from, &to).await {
        Ok(_) => {
            tg.forget_group(&from);
            group::forget_chat("telegram", &from);
        }
        Err(err) => {
            tracing::error!(%err, from, to, "Could not move the Telegram group enrolment to its new chat id");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn mentions_and_own_commands_address_the_bot() {
        let m = json!({
            "message_id": 50, "chat": { "id": -1001, "type": "supergroup", "title": "Crew" },
            "from": { "id": 7, "first_name": "Anna" },
            "text": "@Octi_Bot when 😀 do  we ship?",
            "entities": [{ "type": "mention", "offset": 0, "length": 9 }]
        });
        let i = to_inbound(&m, 42, Some("octi_bot")).expect("group message");
        assert!(i.mentioned);
        assert_eq!(i.text, "when 😀 do we ship?");
        assert_eq!(
            (i.user.as_str(), i.channel.as_str(), i.reply_thread.as_str()),
            ("7", "-1001", MAIN_THREAD)
        );

        let cmd = json!({
            "message_id": 51, "chat": { "id": -1001, "type": "group" }, "from": { "id": 7 },
            "text": "/JOIN@octi_bot", "entities": [{ "type": "bot_command", "offset": 0, "length": 14 }]
        });
        assert_eq!(
            to_inbound(&cmd, 42, Some("octi_bot")).map(|i| (i.text, i.mentioned)),
            Some(("join".into(), true))
        );
        let other = json!({
            "message_id": 52, "chat": { "id": -1001, "type": "group" }, "from": { "id": 7 },
            "text": "/stop", "entities": [{ "type": "bot_command", "offset": 0, "length": 5 }]
        });
        assert_eq!(
            to_inbound(&other, 42, Some("octi_bot")).map(|i| i.mentioned),
            Some(false)
        );
    }

    #[test]
    fn replies_topics_and_private_chats() {
        let m = json!({
            "message_id": 60, "chat": { "id": -1001, "type": "supergroup" }, "from": { "id": 7 },
            "is_topic_message": true, "message_thread_id": 9, "text": "ok",
            "reply_to_message": { "message_id": 59, "from": { "id": 42 }, "text": "Shall I?" }
        });
        let i = to_inbound(&m, 42, Some("octi_bot")).expect("group message");
        assert_eq!(i.reply_thread, "9");
        assert!(i.replied_to_bot);
        assert_eq!(
            i.reply_to.map(|r| (r.id, r.user)),
            Some(("59".into(), Some("42".into())))
        );
        // The topic's first message is not a reply.
        let topic = json!({
            "message_id": 61, "chat": { "id": -1001, "type": "supergroup" }, "from": { "id": 7 },
            "is_topic_message": true, "message_thread_id": 9, "text": "x",
            "reply_to_message": { "message_id": 9, "from": { "id": 42 } }
        });
        assert!(!to_inbound(&topic, 42, None).expect("group").replied_to_bot);
        let dm = json!({ "message_id": 1, "chat": { "id": 7, "type": "private" }, "from": { "id": 7 }, "text": "hi" });
        assert!(to_inbound(&dm, 42, None).is_none());
        assert_eq!(
            permalink("-100123", "5").as_deref(),
            Some("https://t.me/c/123/5")
        );
        assert_eq!(permalink("-123", "5"), None);
        assert_eq!(name_of(Some(&json!({ "id": 3, "username": "bo" }))), "bo");
    }
}
