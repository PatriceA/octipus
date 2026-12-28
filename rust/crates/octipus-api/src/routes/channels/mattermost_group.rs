//! Mattermost channels and group messages on the group-channel rules.
//!
//! Addressing: `@botname`. A top-level mention starts a thread on its own
//! post; a reply in a thread stays there. Hints go by direct message (a bot
//! may not post ephemeral messages). 🐙 takes a message on as a task, ✅ / ❌
//! on a bot reply is feedback.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde_json::Value;
use sqlx::PgPool;

use super::super::group::{
    self, Buffered, ContextQuery, Dispatch, GroupDeps, GroupInbound, HintTarget, Hints,
    PlatformText, Post,
};
use super::super::group_store::GroupChannel;
use super::super::registry::Channel;
use super::{Mattermost, files_of, is_id, not_a_person, str_of};
use crate::AppState;

static HINTS: LazyLock<Hints> = LazyLock::new(|| {
    Hints::new(PlatformText {
        platform: "Mattermost",
        link_how: "send me `link` in a direct message",
        take_also: "or add :octopus: to a message",
        follow_how: "I reply in a thread and keep following it",
    })
});

/// `TAKE_REACTION`: 🐙.
const TAKE_REACTION: &str = "octopus";

/// The feedback a reaction gives, the skin tone stripped first.
fn feedback_value(emoji: &str) -> Option<i16> {
    let base = emoji
        .strip_suffix("_skin_tone")
        .and_then(|e| {
            [
                "_medium_light",
                "_medium_dark",
                "_light",
                "_medium",
                "_dark",
            ]
            .iter()
            .find_map(|tone| e.strip_suffix(tone))
        })
        .unwrap_or(emoji);
    match base {
        "white_check_mark" | "heavy_check_mark" | "+1" | "thumbsup" => Some(1),
        "x" | "-1" | "thumbsdown" => Some(-1),
        _ => None,
    }
}

/// `text` without the `@bot` mentions, and whether it had one. A longer name
/// that starts the same (`@botany`) is not one.
fn strip_mention(text: &str, bot: &str) -> (String, bool) {
    if bot.is_empty() {
        return (text.trim().to_owned(), false);
    }
    // A `.` ends a sentence, but `@octipus.bot` is someone else.
    let pattern = format!(
        r"(?i)(^|[^\w.@-])@{}($|\.$|\.\W|[^\w.-])",
        regex::escape(bot)
    );
    let Ok(re) = regex::Regex::new(&pattern) else {
        return (text.trim().to_owned(), false);
    };
    if !re.is_match(text) {
        return (text.trim().to_owned(), false);
    }
    (re.replace_all(text, "$1$2").trim().to_owned(), true)
}

/// A post as the group rules take it.
pub(super) fn to_inbound(post: &Value, bot: &str, base: &str) -> Option<GroupInbound> {
    let s = |k: &str| Some(str_of(post, k)).filter(|v| !v.is_empty());
    let id = s("id")?;
    let thread = s("root_id").map(str::to_owned);
    let (text, mentioned) = strip_mention(str_of(post, "message"), bot);
    let attachments = files_of(post, base);
    Some(GroupInbound {
        user: s("user_id")?.to_owned(),
        channel: s("channel_id")?.to_owned(),
        message: id.to_owned(),
        reply_thread: thread.clone().unwrap_or_else(|| id.to_owned()),
        thread,
        text,
        mentioned,
        replied_to_bot: false,
        reply_to: None,
        has_files: !attachments.is_empty(),
        attachments,
    })
}

/// The member who wrote a post. A webhook's post carries the id of whoever
/// made the hook, and is not their words; the bot's own posts are its own.
fn author<'a>(post: &'a Value, bot: Option<&str>) -> Option<&'a str> {
    let user = str_of(post, "user_id");
    (!user.is_empty() && (Some(user) == bot || !not_a_person(post))).then_some(user)
}

/// A post's creation time (milliseconds) as an ISO time.
fn ms_iso(post: &Value) -> String {
    chrono::DateTime::from_timestamp_millis(post["create_at"].as_i64().unwrap_or_default())
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The posts of a `PostList`, newest `limit` of them.
fn posts_of(list: &Value, limit: usize) -> Vec<&Value> {
    let mut posts: Vec<&Value> = list["posts"]
        .as_object()
        .into_iter()
        .flat_map(serde_json::Map::values)
        .filter(|p| str_of(p, "type").is_empty())
        .collect();
    posts.sort_by_key(|p| p["create_at"].as_i64());
    posts.split_off(posts.len().saturating_sub(limit))
}

struct Deps {
    mm: Arc<Mattermost>,
    state: Arc<AppState>,
    /// The bot's user id and username; unknown → nothing is a mention.
    me: Option<(String, String)>,
    bot: String,
    /// The post, for the listen-mode transcript.
    post: Value,
}

impl Deps {
    fn new(mm: Arc<Mattermost>, state: Arc<AppState>, post: Value) -> Self {
        let me = mm.me.get().cloned();
        let bot = me
            .as_ref()
            .map_or_else(|| "@octipus".to_owned(), |(_, name)| format!("@{name}"));
        Self {
            mm,
            state,
            me,
            bot,
            post,
        }
    }
}

#[async_trait]
impl GroupDeps for Deps {
    fn kind(&self) -> &'static str {
        "mattermost"
    }
    fn db(&self) -> Option<&PgPool> {
        self.state.db().ok()
    }
    fn agents(&self) -> Option<&crate::agent_host::AgentHost> {
        self.state.agents.get().map(AsRef::as_ref)
    }
    fn bot_user_id(&self) -> Option<&str> {
        self.me.as_ref().map(|(id, _)| id.as_str())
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
        let v = self.mm.get(&format!("channels/{chat}")).await.ok()?;
        // A group message's `name` is a hash; its `display_name` the members.
        let group = str_of(&v, "type") == "G";
        let name = str_of(&v, if group { "display_name" } else { "name" });
        Some(name)
            .filter(|n| !n.is_empty())
            .map(|n| if group { n.to_owned() } else { format!("~{n}") })
    }
    async fn display_name(&self, user: &str) -> String {
        self.mm.user_name(user).await
    }
    async fn post_private(&self, user: &str, text: &str, _at: &HintTarget) {
        self.mm.say(user, text).await;
    }
    async fn post_in_thread(&self, chat: &str, thread: &str, text: &str) {
        let root = Some(thread).filter(|t| is_id(t));
        if let Err(err) = self.mm.create_post(chat, root, text, &[]).await {
            tracing::error!(%err, "Mattermost group: posting failed");
        }
    }
    async fn read_context(&self, q: &ContextQuery) -> String {
        let (path, limit) = match &q.thread {
            Some(t) if is_id(t) => (format!("posts/{t}/thread"), 40),
            None if is_id(&q.channel) => (format!("channels/{}/posts?per_page=15", q.channel), 15),
            _ => return String::new(),
        };
        let list = match self.mm.get(&path).await {
            Ok(v) => v,
            Err(err) => {
                // Answering without the transcript beats not answering.
                tracing::warn!(err = %String::from(err), channel = %q.channel, "Mattermost group: reading channel context failed — answering without it");
                return String::new();
            }
        };
        let mut messages = Vec::new();
        for p in posts_of(&list, limit) {
            let user = author(p, self.bot_user_id());
            messages.push(Buffered {
                id: str_of(p, "id").to_owned(),
                author: match user {
                    Some(u) => self.mm.user_name(u).await,
                    None => "an app".into(),
                },
                author_id: user.map(str::to_owned),
                text: str_of(p, "message").to_owned(),
                at: ms_iso(p),
                addressed: false,
            });
        }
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
        if !is_id(id) {
            return None;
        }
        let p = match self.mm.get(&format!("posts/{id}")).await {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(err = %String::from(err), chat, id, "Mattermost: cannot read the message");
                return None;
            }
        };
        let s = |k: &str| Some(str_of(&p, k).to_owned()).filter(|v| !v.is_empty());
        if s("channel_id").as_deref() != Some(chat) {
            return None;
        }
        Some(Post {
            id: id.to_owned(),
            text: str_of(&p, "message").to_owned(),
            user: author(&p, self.bot_user_id()).map(str::to_owned),
            thread: s("root_id"),
        })
    }
    async fn permalink(&self, _chat: &str, id: &str) -> Option<String> {
        is_id(id).then(|| format!("{}/_redirect/pl/{id}", self.mm.base))
    }
    /// Listen and proactive channels keep what members say for the
    /// unprompted-post probe; mention channels keep nothing.
    fn seen(&self, msg: &GroupInbound, g: &GroupChannel) {
        if g.mode == "mention" {
            if self.mm.unlisten(&msg.channel) {
                group::forget_chat("mattermost", &msg.channel);
            }
            return;
        }
        self.mm.listen(&msg.channel);
        let text = str_of(&self.post, "message");
        if text.trim().is_empty() {
            return;
        }
        group::record(
            "mattermost",
            &msg.channel,
            &msg.reply_thread,
            Buffered {
                id: msg.message.clone(),
                author: self
                    .mm
                    .cached_name(&msg.user)
                    .unwrap_or_else(|| msg.user.clone()),
                author_id: Some(msg.user.clone()),
                text: text.to_owned(),
                at: ms_iso(&self.post),
                addressed: msg.mentioned,
            },
        );
    }
    async fn dispatch(&self, d: Dispatch) {
        let ch: Arc<dyn Channel> = self.mm.clone();
        group::run_turn(&self.state, &ch, d).await;
    }
}

/// A post outside the direct chats.
pub(super) async fn handle(mm: Arc<Mattermost>, state: Arc<AppState>, post: Value) {
    let deps = Deps::new(mm, state, post);
    let bot = deps.me.as_ref().map_or("", |(_, name)| name.as_str());
    let Some(inbound) = to_inbound(&deps.post, bot, &deps.mm.base) else {
        return;
    };
    let chat = inbound.channel.clone();
    if let Err(err) = group::handle_message(inbound, &deps).await {
        tracing::error!(%err, chat, "Mattermost group message handling failed");
    }
}

/// `reaction_added` / `reaction_removed`.
pub(super) async fn reaction(
    mm: Arc<Mattermost>,
    state: Arc<AppState>,
    reaction: Value,
    removed: bool,
) {
    let (user, id, chat) = (
        str_of(&reaction, "user_id").to_owned(),
        str_of(&reaction, "post_id").to_owned(),
        str_of(&reaction, "channel_id").to_owned(),
    );
    let emoji = str_of(&reaction, "emoji_name");
    let deps = Deps::new(mm, state, Value::Null);
    let outcome = match feedback_value(emoji) {
        // Counts on the bot's posts in an enrolled channel only, which
        // `handle_feedback` checks before reading the post back.
        Some(value) => group::handle_feedback(&user, &chat, &id, value, removed, &deps).await,
        None if !removed && emoji == TAKE_REACTION => {
            group::handle_reaction(&user, &chat, &id, &deps).await
        }
        None => return,
    };
    if let Err(err) = outcome {
        tracing::error!(%err, chat, "Mattermost group reaction handling failed");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_an_exact_mention_addresses_the_bot() {
        for (text, rest) in [
            ("@octipus when?", "when?"),
            ("hey @Octipus, when?", "hey , when?"),
            ("when? @octipus.", "when? ."),
        ] {
            assert_eq!(
                strip_mention(text, "octipus"),
                (rest.to_owned(), true),
                "{text}"
            );
        }
        for text in [
            "@octipuses?",
            "@octipus-dev hi",
            "@octipus.bot hi",
            "mail a@octipus.io",
            "@all hi",
        ] {
            assert!(!strip_mention(text, "octipus").1, "{text}");
        }
        assert!(!strip_mention("@octipus hi", "").1);
    }

    #[test]
    fn a_post_maps_onto_the_group_rules() {
        let id = "a".repeat(26);
        let post = json!({ "id": id, "channel_id": "c", "user_id": "u", "message": "@octipus hi",
            "metadata": { "files": [{ "id": "f".repeat(26), "mime_type": "text/plain; charset=utf-8", "name": "n.txt" }] } });
        let i = to_inbound(&post, "octipus", "https://mm.test").expect("a post");
        assert!(i.mentioned && i.has_files);
        assert_eq!(
            (i.text.as_str(), i.reply_thread.as_str(), i.thread),
            ("hi", id.as_str(), None)
        );
        assert_eq!(i.attachments[0].mime_type, "text/plain");
        let reply =
            json!({ "id": id, "channel_id": "c", "user_id": "u", "root_id": "r", "message": "ok" });
        let i = to_inbound(&reply, "octipus", "https://mm.test").expect("a reply");
        assert_eq!((i.reply_thread.as_str(), i.mentioned), ("r", false));
    }

    #[test]
    fn a_webhooks_post_is_not_its_makers_words() {
        let hook = json!({ "user_id": "u", "props": { "from_webhook": "true" } });
        assert_eq!(author(&hook, Some("bot")), None);
        let own = json!({ "user_id": "bot", "props": { "from_bot": "true" } });
        assert_eq!(author(&own, Some("bot")), Some("bot"));
        assert_eq!(author(&json!({ "user_id": "u" }), Some("bot")), Some("u"));
    }

    #[test]
    fn reactions_and_history() {
        assert_eq!(feedback_value("+1_medium_dark_skin_tone"), Some(1));
        assert_eq!(feedback_value("thumbsdown_light_skin_tone"), Some(-1));
        assert_eq!(feedback_value("x"), Some(-1));
        assert_eq!(feedback_value("octopus"), None);
        let list = json!({ "posts": {
            "b": { "id": "b", "create_at": 2, "type": "" },
            "a": { "id": "a", "create_at": 1, "type": "" },
            "j": { "id": "j", "create_at": 3, "type": "system_join_channel" },
        } });
        let ids: Vec<_> = posts_of(&list, 5).iter().map(|p| str_of(p, "id")).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(posts_of(&list, 1).len(), 1);
    }
}
