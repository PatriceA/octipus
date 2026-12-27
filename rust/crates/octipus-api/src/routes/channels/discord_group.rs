//! Discord server channels on the group-channel rules.
//!
//! Addressing: a mention of the bot, or a reply to one of its messages. A
//! top-level mention starts a thread on the message, which has the message's
//! id; the channel is what is enrolled, its threads belong to it. Hints go by
//! direct message. 🐙 takes a message on as a task, ✅ / ❌ on a bot reply is
//! feedback.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde_json::Value;
use sqlx::PgPool;

use super::super::group::{
    self, Buffered, ContextQuery, Dispatch, GroupDeps, GroupInbound, HintTarget, Hints,
    PlatformText, Post,
};
use super::super::group_store::GroupChannel;
use super::super::registry::{Channel, Outbound};
use super::{Discord, body, files_of, is_app, is_id, lock, name_of, str_of};
use crate::AppState;

static HINTS: LazyLock<Hints> = LazyLock::new(|| {
    Hints::new(PlatformText {
        platform: "Discord",
        link_how: "send me `link` in a direct message",
        take_also: "or add 🐙 to a message",
        follow_how: "I reply in a thread and keep following it",
    })
});

const NO_DIRECT: &str = "I couldn't send you a direct message. Allow direct messages from this server and message me there.";
/// `TAKE_REACTION`.
const TAKE_REACTION: &str = "🐙";
/// Public, announcement and private threads.
const THREAD_TYPES: [u64; 3] = [10, 11, 12];

/// The feedback a reaction gives, skin tone and variation selector stripped.
fn feedback_value(emoji: &str) -> Option<i16> {
    let base: String = emoji
        .chars()
        .filter(|c| !matches!(c, '\u{1F3FB}'..='\u{1F3FF}' | '\u{FE0F}'))
        .collect();
    match base.as_str() {
        "✅" | "✔" | "👍" => Some(1),
        "❌" | "✖" | "👎" => Some(-1),
        _ => None,
    }
}

/// `text` without the bot's mentions, and whether it had one.
fn strip_mention(text: &str, bot: &str) -> (String, bool) {
    let forms = [format!("<@{bot}>"), format!("<@!{bot}>")];
    let mentioned = !bot.is_empty() && forms.iter().any(|f| text.contains(f));
    let text = if mentioned {
        forms.iter().fold(text.to_owned(), |t, f| t.replace(f, ""))
    } else {
        text.to_owned()
    };
    (text.trim().to_owned(), mentioned)
}

/// A message as the group rules take it: `chat` is the channel, `thread` the
/// thread it was written in.
fn to_inbound(msg: &Value, bot: &str, chat: &str, thread: Option<&str>) -> Option<GroupInbound> {
    let id = Some(str_of(msg, "id")).filter(|v| !v.is_empty())?;
    let user = Some(str_of(&msg["author"], "id")).filter(|v| !v.is_empty())?;
    let (text, mentioned) = strip_mention(str_of(msg, "content"), bot);
    let attachments = files_of(msg);
    // In a followed thread every message counts as addressed: one with nothing
    // to read (a sticker, or any message without the content intent) must not
    // draw a hint.
    if !mentioned && text.is_empty() && attachments.is_empty() {
        return None;
    }
    let referenced = &msg["referenced_message"];
    let replied_to_bot = !bot.is_empty() && referenced["author"]["id"] == bot;
    // Where no thread could be opened the bot answers as a reply to the
    // question: a reply to that answer carries the same conversation on.
    let carried = (thread.is_none() && replied_to_bot)
        .then(|| referenced["message_reference"]["message_id"].as_str())
        .flatten();
    Some(GroupInbound {
        user: user.to_owned(),
        channel: chat.to_owned(),
        message: id.to_owned(),
        reply_thread: thread.or(carried).unwrap_or(id).to_owned(),
        thread: thread.map(str::to_owned),
        text,
        mentioned,
        replied_to_bot,
        reply_to: referenced.is_object().then(|| Post {
            id: str_of(referenced, "id").to_owned(),
            text: str_of(referenced, "content").to_owned(),
            user: author(referenced, Some(bot)).map(str::to_owned),
            thread: None,
        }),
        has_files: !attachments.is_empty(),
        attachments,
    })
}

/// A message's time as the transcript sorts it.
fn iso(msg: &Value) -> String {
    chrono::DateTime::parse_from_rfc3339(str_of(msg, "timestamp"))
        .map(|t| {
            t.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .unwrap_or_default()
}

/// The member who wrote a message; `None` for another app's. The bot's own
/// messages are its own.
fn author<'a>(msg: &'a Value, bot: Option<&str>) -> Option<&'a str> {
    let user = str_of(&msg["author"], "id");
    (!user.is_empty() && (Some(user) == bot || !is_app(msg))).then_some(user)
}

/// The enrolled channel and thread a server channel id stands for; `None`
/// when it cannot be read, so a thread is never taken for a channel.
async fn place(discord: &Discord, id: &str) -> Option<(String, Option<String>)> {
    if !is_id(id) {
        return None;
    }
    let known = lock(&discord.parents).get(id).cloned();
    let parent = if let Some(parent) = known {
        parent
    } else {
        match discord.get(&format!("channels/{id}")).await {
            Ok(v) => {
                let thread = v["type"]
                    .as_u64()
                    .is_some_and(|t| THREAD_TYPES.contains(&t));
                let parent = thread.then(|| str_of(&v, "parent_id").to_owned());
                lock(&discord.parents).insert(id.to_owned(), parent.clone());
                parent
            }
            Err(err) => {
                tracing::warn!(err = %String::from(err), channel = id, "Discord: cannot read the channel; message dropped");
                return None;
            }
        }
    };
    Some(match parent {
        Some(parent) => (parent, Some(id.to_owned())),
        None => (id.to_owned(), None),
    })
}

struct Deps {
    discord: Arc<Discord>,
    state: Arc<AppState>,
    bot: String,
    /// The channel or thread the event happened in: where messages are read.
    at: String,
    guild: String,
    /// The message, for the listen-mode transcript.
    msg: Value,
}

impl Deps {
    fn new(discord: Arc<Discord>, state: Arc<AppState>, event: &Value, msg: Value) -> Self {
        let bot = discord
            .me
            .get()
            .map_or_else(|| "@Octipus".to_owned(), |id| format!("<@{id}>"));
        Self {
            discord,
            state,
            bot,
            at: str_of(event, "channel_id").to_owned(),
            guild: str_of(event, "guild_id").to_owned(),
            msg,
        }
    }
}

#[async_trait]
impl GroupDeps for Deps {
    fn kind(&self) -> &'static str {
        "discord"
    }
    fn db(&self) -> Option<&PgPool> {
        self.state.db().ok()
    }
    fn agents(&self) -> Option<&crate::agent_host::AgentHost> {
        self.state.agents.get().map(AsRef::as_ref)
    }
    fn bot_user_id(&self) -> Option<&str> {
        self.discord.me.get().map(String::as_str)
    }
    fn bot(&self) -> &str {
        &self.bot
    }
    fn hints(&self) -> &Hints {
        &HINTS
    }
    async fn channel_label(&self, chat: &str) -> Option<String> {
        if !is_id(chat) {
            return None;
        }
        let v = self.discord.get(&format!("channels/{chat}")).await.ok()?;
        Some(str_of(&v, "name"))
            .filter(|n| !n.is_empty())
            .map(|n| format!("#{n}"))
    }
    async fn display_name(&self, user: &str) -> String {
        self.discord.user_name(user).await
    }
    async fn post_private(&self, user: &str, text: &str, at: &HintTarget) {
        let Err(err) = self.discord.send(user, &Outbound::text(text)).await else {
            return;
        };
        // A member can switch direct messages from a server off. The hint
        // was for them alone, so the channel only hears how to get it.
        tracing::debug!(%err, "Discord: no direct message, saying so in the channel");
        let path = format!("channels/{}/messages", self.at);
        if let Err(f) = self
            .discord
            .post(&path, &body(NO_DIRECT, Some(&at.message)))
            .await
        {
            tracing::warn!(err = %String::from(f), "Discord: hint not delivered");
        }
    }
    async fn post_in_thread(&self, chat: &str, thread: &str, text: &str) {
        let mut msg = Outbound::text(text);
        msg.thread_id = Some(thread.to_owned());
        if let Err(err) = self.discord.send(chat, &msg).await {
            tracing::error!(%err, "Discord group: posting failed");
        }
    }
    async fn read_context(&self, q: &ContextQuery) -> String {
        let from = q.thread.as_deref().unwrap_or(&q.channel);
        let limit = if q.thread.is_some() { 40 } else { 15 };
        if !is_id(from) {
            return String::new();
        }
        let list = match self
            .discord
            .get(&format!("channels/{from}/messages?limit={limit}"))
            .await
        {
            Ok(v) => v,
            Err(err) => {
                // Answering without the transcript beats not answering.
                tracing::warn!(err = %String::from(err), channel = %q.channel, "Discord group: reading channel context failed — answering without it");
                return String::new();
            }
        };
        let messages: Vec<Buffered> = list
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| {
                // A thread's first entry only points at the message it was
                // started on.
                let m = if m["type"] == 21 {
                    &m["referenced_message"]
                } else {
                    m
                };
                let user = author(m, self.bot_user_id());
                Buffered {
                    id: str_of(m, "id").to_owned(),
                    author: user
                        .and_then(|_| name_of(&m["author"]))
                        .unwrap_or("an app")
                        .to_owned(),
                    author_id: user.map(str::to_owned),
                    text: str_of(m, "content").to_owned(),
                    at: iso(m),
                    addressed: false,
                }
            })
            .collect();
        let bots: Vec<&str> = self.bot_user_id().into_iter().collect();
        group::render_context(
            &messages,
            &q.message,
            &bots,
            q.label.as_deref(),
            q.thread.is_some(),
            &group::fence_tag(),
        )
    }
    async fn read_message(&self, chat: &str, id: &str) -> Option<Post> {
        if !is_id(id) || !is_id(&self.at) || !is_id(chat) {
            return None;
        }
        let mut found = self
            .discord
            .get(&format!("channels/{}/messages/{id}", self.at))
            .await;
        // A thread's first message: a forum post keeps it in the thread, a
        // thread on a message leaves it in the parent channel.
        if id == self.at && found.as_ref().is_err_and(|f| f.status == Some(404)) {
            found = self
                .discord
                .get(&format!("channels/{chat}/messages/{id}"))
                .await;
        }
        let m = match found {
            Ok(m) => m,
            Err(err) => {
                tracing::warn!(err = %String::from(err), chat, id, "Discord: cannot read the message");
                return None;
            }
        };
        Some(Post {
            id: id.to_owned(),
            text: str_of(&m, "content").to_owned(),
            user: author(&m, self.bot_user_id()).map(str::to_owned),
            thread: (self.at != chat).then(|| self.at.clone()),
        })
    }
    async fn permalink(&self, _chat: &str, id: &str) -> Option<String> {
        (is_id(&self.guild) && is_id(&self.at) && is_id(id)).then(|| {
            format!(
                "https://discord.com/channels/{}/{}/{id}",
                self.guild, self.at
            )
        })
    }
    /// Listen and proactive channels keep what members say for the
    /// unprompted-post probe; mention channels keep nothing.
    fn seen(&self, msg: &GroupInbound, g: &GroupChannel) {
        if g.mode == "mention" {
            if self.discord.unlisten(&msg.channel) {
                group::forget_chat("discord", &msg.channel);
            }
            return;
        }
        self.discord.listen(&msg.channel);
        let text = str_of(&self.msg, "content");
        if text.trim().is_empty() {
            return;
        }
        group::record(
            "discord",
            &msg.channel,
            &msg.reply_thread,
            Buffered {
                id: msg.message.clone(),
                author: name_of(&self.msg["author"]).unwrap_or(&msg.user).to_owned(),
                author_id: Some(msg.user.clone()),
                text: text.to_owned(),
                at: iso(&self.msg),
                addressed: msg.mentioned,
            },
        );
    }
    async fn dispatch(&self, d: Dispatch) {
        let ch: Arc<dyn Channel> = self.discord.clone();
        group::run_turn(&self.state, &ch, d).await;
    }
}

/// The role Discord made for the bot in `guild`. Typing the bot's name often
/// picks the role instead of the user.
async fn own_role(discord: &Discord, guild: &str, bot: &str) -> Option<String> {
    if let Some(role) = lock(&discord.roles).get(guild).cloned() {
        return Some(role);
    }
    if !is_id(guild) {
        return None;
    }
    let roles = discord.get(&format!("guilds/{guild}/roles")).await.ok()?;
    let role = roles
        .as_array()?
        .iter()
        .find(|r| r["tags"]["bot_id"] == bot)
        .map(|r| str_of(r, "id").to_owned())?;
    lock(&discord.roles).insert(guild.to_owned(), role.clone());
    Some(role)
}

/// `msg` with a mention of the bot's role written as a mention of the bot.
async fn role_as_mention(discord: &Discord, mut msg: Value, bot: &str) -> Value {
    if msg["mention_roles"].as_array().is_none_or(Vec::is_empty) || bot.is_empty() {
        return msg;
    }
    let Some(role) = own_role(discord, str_of(&msg, "guild_id"), bot).await else {
        return msg;
    };
    let text = str_of(&msg, "content").replace(&format!("<@&{role}>"), &format!("<@{bot}>"));
    msg["content"] = Value::String(text);
    msg
}

/// A message in a server channel or thread.
pub(super) async fn handle(discord: Arc<Discord>, state: Arc<AppState>, msg: Value) {
    let Some((chat, thread)) = place(&discord, str_of(&msg, "channel_id")).await else {
        return;
    };
    let bot = discord.me.get().cloned().unwrap_or_default();
    let msg = role_as_mention(&discord, msg, &bot).await;
    let Some(inbound) = to_inbound(&msg, &bot, &chat, thread.as_deref()) else {
        return;
    };
    let deps = Deps::new(discord, state, &msg, msg.clone());
    if let Err(err) = group::handle_message(inbound, &deps).await {
        tracing::error!(%err, chat, "Discord group message handling failed");
    }
}

/// `MESSAGE_REACTION_ADD` / `MESSAGE_REACTION_REMOVE`.
pub(super) async fn reaction(
    discord: Arc<Discord>,
    state: Arc<AppState>,
    event: Value,
    removed: bool,
) {
    let user = str_of(&event, "user_id").to_owned();
    let id = str_of(&event, "message_id").to_owned();
    let emoji = str_of(&event["emoji"], "name").to_owned();
    let value = feedback_value(&emoji);
    if value.is_none() && (removed || emoji != TAKE_REACTION) {
        return;
    }
    let Some((chat, _)) = place(&discord, str_of(&event, "channel_id")).await else {
        return;
    };
    let deps = Deps::new(discord, state, &event, Value::Null);
    let outcome = match value {
        // Counts on the bot's messages in an enrolled channel only, which
        // `handle_feedback` checks before reading the message back.
        Some(value) => group::handle_feedback(&user, &chat, &id, value, removed, &deps).await,
        None => group::handle_reaction(&user, &chat, &id, &deps).await,
    };
    if let Err(err) = outcome {
        tracing::error!(%err, chat, "Discord group reaction handling failed");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_message_maps_onto_the_group_rules() {
        let msg = json!({ "id": "50", "author": { "id": "7" }, "content": "<@9> when?",
            "attachments": [{ "url": "https://cdn.test/a.png", "content_type": "image/png", "filename": "a.png" }] });
        let i = to_inbound(&msg, "9", "100", None).expect("a message");
        assert!(i.mentioned && i.has_files && !i.replied_to_bot);
        assert_eq!(
            (i.text.as_str(), i.reply_thread.as_str(), i.thread),
            ("when?", "50", None)
        );
        let reply = json!({ "id": "51", "author": { "id": "7" }, "content": "and then?",
            "referenced_message": { "author": { "id": "9" } } });
        let i = to_inbound(&reply, "9", "100", Some("50")).expect("a reply");
        assert!(i.replied_to_bot && !i.mentioned);
        assert_eq!((i.channel.as_str(), i.reply_thread.as_str()), ("100", "50"));
        // Where no thread opened, a reply to the answer stays in the
        // conversation of the question it answered.
        let carried = json!({ "id": "52", "author": { "id": "7" }, "content": "yes",
            "referenced_message": { "id": "60", "author": { "id": "9" }, "content": "ok?",
                "message_reference": { "message_id": "50" } } });
        let i = to_inbound(&carried, "9", "100", None).expect("a reply");
        assert_eq!(i.reply_thread, "50");
        assert_eq!(i.reply_to.expect("quoted").id, "60");
        // Nothing to read and no mention: not for the bot.
        let sticker = json!({ "id": "53", "author": { "id": "7" }, "content": "" });
        assert!(to_inbound(&sticker, "9", "100", Some("50")).is_none());
        // Bot identity unknown: nothing is a mention or a reply to it.
        assert!(!to_inbound(&msg, "", "100", None).expect("post").mentioned);
    }

    #[test]
    fn reactions_authors_and_times() {
        assert_eq!(feedback_value("👍🏽"), Some(1));
        assert_eq!(feedback_value("✔️"), Some(1));
        assert_eq!(feedback_value("❌"), Some(-1));
        assert_eq!(feedback_value("🐙"), None);
        let hook = json!({ "author": { "id": "3" }, "webhook_id": "3" });
        assert_eq!(author(&hook, Some("9")), None);
        let own = json!({ "author": { "id": "9", "bot": true } });
        assert_eq!(author(&own, Some("9")), Some("9"));
        assert_eq!(
            iso(&json!({ "timestamp": "2026-12-27T10:00:00.123000+01:00" })),
            "2026-12-27T09:00:00.123Z"
        );
    }
}
