//! Slack channels on the group-channel rules (src/channels/slack/group.ts and
//! the `groupDeps` of slack/index.ts).
//!
//! Addressing: a `<@BOT>` mention. A top-level mention starts a thread on its
//! own `ts`; a reply in a thread stays there. Hints are ephemeral. 🐙 takes a
//! message on as a task, ✅ / ❌ on a bot reply is feedback.

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::super::group::{
    self, Buffered, ContextQuery, Dispatch, GroupDeps, GroupInbound, HintTarget, Hints,
    PlatformText, Post,
};
use super::super::group_store::GroupChannel;
use super::super::registry::Channel;
use super::Slack;
use crate::AppState;

static HINTS: LazyLock<Hints> = LazyLock::new(|| {
    Hints::new(PlatformText {
        platform: "Slack",
        link_how: "send me `link` in a direct message",
        take_also: "or add :octopus: to a message",
        follow_how: "I reply in a thread and keep following it",
    })
});

/// `TAKE_REACTION`: 🐙.
const TAKE_REACTION: &str = "octopus";
/// `SPOKEN_SUBTYPES`: subtypes that carry something a member said.
const SPOKEN_SUBTYPES: [&str; 2] = ["file_share", "thread_broadcast"];

/// `FEEDBACK_REACTIONS`, the skin tone stripped first.
fn feedback_value(reaction: &str) -> Option<i16> {
    let base = match reaction.rfind("::skin-tone-") {
        Some(i)
            if reaction.len() == i + "::skin-tone-".len() + 1
                && reaction.as_bytes()[reaction.len() - 1].is_ascii_digit() =>
        {
            &reaction[..i]
        }
        _ => reaction,
    };
    match base {
        "white_check_mark" | "heavy_check_mark" | "+1" | "thumbsup" => Some(1),
        "x" | "-1" | "thumbsdown" => Some(-1),
        _ => None,
    }
}

/// `handleSlackGroupMessage`'s mapping: `None` for posts the rules ignore.
pub(super) fn to_inbound(ev: &Value, bot: Option<&str>) -> Option<GroupInbound> {
    let s = |k: &str| ev.get(k).and_then(Value::as_str);
    if ev.get("bot_id").is_some_and(|b| !b.is_null()) || s("subtype") == Some("bot_message") {
        return None;
    }
    if s("subtype").is_some_and(|t| !SPOKEN_SUBTYPES.contains(&t)) {
        return None;
    }
    let user = s("user").filter(|u| !u.is_empty())?;
    let ts = s("ts")?;
    let raw = s("text").unwrap_or_default();
    let mention = bot.map(|b| format!("<@{b}>"));
    let thread = s("thread_ts").map(str::to_owned);
    Some(GroupInbound {
        user: user.to_owned(),
        channel: s("channel")?.to_owned(),
        message: ts.to_owned(),
        reply_thread: thread.clone().unwrap_or_else(|| ts.to_owned()),
        thread,
        text: mention
            .as_deref()
            .map_or_else(|| raw.to_owned(), |m| raw.replace(m, ""))
            .trim()
            .to_owned(),
        mentioned: mention.as_deref().is_some_and(|m| raw.contains(m)),
        replied_to_bot: false,
        reply_to: None,
        has_files: ev
            .get("files")
            .and_then(Value::as_array)
            .is_some_and(|f| !f.is_empty()),
        attachments: super::files_of(ev),
    })
}

/// A Slack `ts` (`"1712345678.000100"`) as an ISO time.
fn ts_iso(ts: &str) -> String {
    let ms = ts
        .split_once('.')
        .map_or(ts, |(s, _)| s)
        .parse::<i64>()
        .unwrap_or(0)
        * 1000
        + ts.split_once('.')
            .and_then(|(_, f)| f.get(..3))
            .and_then(|f| f.parse::<i64>().ok())
            .unwrap_or(0);
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(super) struct Deps {
    pub(super) slack: Arc<Slack>,
    pub(super) state: Arc<AppState>,
    /// The bot's user id and bot id (`auth.test`); unknown → nothing is a mention.
    pub(super) me: Option<(String, Option<String>)>,
    pub(super) bot: String,
    /// The event, for the listen-mode transcript.
    pub(super) ev: Value,
}

impl Deps {
    pub(super) fn new(slack: Arc<Slack>, state: Arc<AppState>, ev: Value) -> Self {
        let me = slack.me();
        let bot = me
            .as_ref()
            .map_or_else(|| "@Octipus".to_owned(), |(u, _)| format!("<@{u}>"));
        Self {
            slack,
            state,
            me,
            bot,
            ev,
        }
    }

    async fn call(&self, method: &str, body: &Value) -> Result<Value, String> {
        self.slack.api(&self.slack.bot_token, method, body).await
    }
}

impl GroupDeps for Deps {
    fn kind(&self) -> &'static str {
        "slack"
    }
    fn db(&self) -> Option<&PgPool> {
        self.state.db().ok()
    }
    fn bot_user_id(&self) -> Option<&str> {
        self.me.as_ref().map(|(u, _)| u.as_str())
    }
    fn bot(&self) -> &str {
        &self.bot
    }
    fn hints(&self) -> &Hints {
        &HINTS
    }
    fn channel_label<'a>(&'a self, chat: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            // Needs channels:read / groups:read; the label is cosmetic.
            let v = self
                .call("conversations.info", &json!({ "channel": chat }))
                .await
                .ok()?;
            v.pointer("/channel/name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .map(|n| format!("#{n}"))
        })
    }
    fn display_name<'a>(&'a self, user: &'a str) -> BoxFuture<'a, String> {
        Box::pin(async move { self.slack.user_name(user).await })
    }
    fn post_private<'a>(
        &'a self,
        user: &'a str,
        text: &'a str,
        at: &'a HintTarget,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut body = json!({ "channel": at.channel, "user": user, "text": text });
            if let Some(t) = &at.thread {
                body["thread_ts"] = json!(t);
            }
            if let Err(err) = self.call("chat.postEphemeral", &body).await {
                tracing::error!(%err, "Slack group: chat.postEphemeral failed");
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
            let body = json!({ "channel": chat, "thread_ts": thread, "text": text });
            if let Err(err) = self.call("chat.postMessage", &body).await {
                tracing::error!(%err, "Slack group: chat.postMessage failed");
            }
        })
    }
    fn read_context<'a>(&'a self, q: &'a ContextQuery) -> BoxFuture<'a, String> {
        Box::pin(async move {
            let (method, body) = match &q.thread {
                Some(t) => (
                    "conversations.replies",
                    json!({ "channel": q.channel, "ts": t, "limit": 40 }),
                ),
                None => (
                    "conversations.history",
                    json!({ "channel": q.channel, "limit": 15 }),
                ),
            };
            let raw = match self.call(method, &body).await {
                Ok(v) => v.get("messages").cloned().unwrap_or(Value::Null),
                Err(err) => {
                    // Answering without the transcript beats not answering.
                    tracing::warn!(%err, channel = %q.channel, "Slack group: reading channel context failed — answering without it");
                    return String::new();
                }
            };
            let mut messages = Vec::new();
            for m in raw.as_array().map(Vec::as_slice).unwrap_or_default() {
                let s = |k: &str| m.get(k).and_then(Value::as_str);
                let author_id = s("user").or_else(|| s("bot_id")).map(str::to_owned);
                let author = match s("user") {
                    Some(u) => self.slack.user_name(u).await,
                    None => s("username").unwrap_or("an app").to_owned(),
                };
                messages.push(Buffered {
                    id: s("ts").unwrap_or_default().to_owned(),
                    author,
                    author_id,
                    text: s("text").unwrap_or_default().to_owned(),
                    at: ts_iso(s("ts").unwrap_or_default()),
                    addressed: false,
                });
            }
            let bots: Vec<&str> = self
                .me
                .iter()
                .flat_map(|(u, b)| std::iter::once(u.as_str()).chain(b.as_deref()))
                .collect();
            group::render_context(
                &messages,
                &q.message,
                &bots,
                q.label.as_deref(),
                q.thread.is_some(),
                &group::fence_tag(),
            )
        })
    }
    fn read_message<'a>(&'a self, chat: &'a str, id: &'a str) -> BoxFuture<'a, Option<Post>> {
        Box::pin(async move {
            // A top-level message or a reply: Slack returns the thread from its parent.
            let body =
                json!({ "channel": chat, "ts": id, "oldest": id, "inclusive": true, "limit": 2 });
            let v = match self.call("conversations.replies", &body).await {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!(%err, chat, id, "Slack conversations.replies failed — cannot read the message");
                    return None;
                }
            };
            let m = v
                .get("messages")?
                .as_array()?
                .iter()
                .find(|m| m.get("ts").and_then(Value::as_str) == Some(id))?;
            let s = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_owned);
            Some(Post {
                id: id.to_owned(),
                text: s("text").unwrap_or_default(),
                user: s("user"),
                thread: s("thread_ts").filter(|t| t != id),
            })
        })
    }
    fn permalink<'a>(&'a self, chat: &'a str, id: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let body = json!({ "channel": chat, "message_ts": id });
            self.call("chat.getPermalink", &body)
                .await
                .ok()?
                .get("permalink")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    }
    /// `recordForListen`: listen and proactive channels keep what members
    /// say for the unprompted-post probe; mention channels keep nothing.
    fn seen(&self, msg: &GroupInbound, g: &GroupChannel) {
        if g.mode == "mention" {
            if self.slack.unlisten(&msg.channel) {
                group::forget_chat("slack", &msg.channel);
            }
            return;
        }
        self.slack.listen(&msg.channel);
        let text = self.ev.get("text").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            return;
        }
        group::record(
            "slack",
            &msg.channel,
            &msg.reply_thread,
            Buffered {
                id: msg.message.clone(),
                author: self
                    .slack
                    .cached_name(&msg.user)
                    .unwrap_or_else(|| msg.user.clone()),
                author_id: Some(msg.user.clone()),
                text: text.to_owned(),
                at: ts_iso(&msg.message),
                addressed: msg.mentioned,
            },
        );
    }
    fn dispatch<'a>(&'a self, d: Dispatch) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let ch: Arc<dyn Channel> = self.slack.clone();
            group::run_turn(&self.state, &ch, d).await;
        })
    }
}

/// A channel, private channel or group DM message (`handleSlackGroupMessage`).
pub(super) async fn handle(slack: Arc<Slack>, state: Arc<AppState>, ev: Value) {
    let deps = Deps::new(slack, state, ev);
    let Some(inbound) = to_inbound(&deps.ev, deps.bot_user_id()) else {
        return;
    };
    let chat = inbound.channel.clone();
    if let Err(err) = group::handle_message(inbound, &deps).await {
        tracing::error!(%err, chat, "Slack group message handling failed");
    }
}

/// `reaction_added` / `reaction_removed` (`handleSlackGroupReaction[Removed]`).
pub(super) async fn reaction(slack: Arc<Slack>, state: Arc<AppState>, ev: Value, removed: bool) {
    let s = |p: &str| ev.pointer(p).and_then(Value::as_str).map(str::to_owned);
    let (Some("message"), Some(chat), Some(ts), Some(user), Some(reaction)) = (
        s("/item/type").as_deref(),
        s("/item/channel"),
        s("/item/ts"),
        s("/user"),
        s("/reaction"),
    ) else {
        return;
    };
    let deps = Deps::new(slack, state, Value::Null);
    let outcome = match feedback_value(&reaction) {
        Some(value) => {
            // Slack says whose message it is: feedback on members' posts costs nothing.
            if s("/item_user").is_some_and(|u| Some(u.as_str()) != deps.bot_user_id()) {
                return;
            }
            group::handle_feedback(&user, &chat, &ts, value, removed, &deps).await
        }
        None if !removed && reaction == TAKE_REACTION => {
            group::handle_reaction(&user, &chat, &ts, &deps).await
        }
        None => return,
    };
    if let Err(err) = outcome {
        tracing::error!(%err, chat, "Slack group reaction handling failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_posts_map_onto_the_group_rules() {
        let ev = json!({ "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U7", "ts": "100.0001", "text": "<@UBOT> when do we ship?" });
        let i = to_inbound(&ev, Some("UBOT")).expect("a member's post");
        assert!(i.mentioned);
        assert_eq!(i.text, "when do we ship?");
        assert_eq!(
            (
                i.channel.as_str(),
                i.message.as_str(),
                i.reply_thread.as_str()
            ),
            ("C1", "100.0001", "100.0001")
        );
        assert_eq!(i.thread, None);

        let reply = json!({ "channel": "C1", "user": "U7", "ts": "101.0", "thread_ts": "100.0001", "text": "ok" });
        let i = to_inbound(&reply, Some("UBOT")).expect("a reply");
        assert!(!i.mentioned);
        assert_eq!(i.reply_thread, "100.0001");
        // Bot identity unknown: nothing is a mention.
        assert!(!to_inbound(&ev, None).expect("post").mentioned);
        // Bots, edits and joins are not members speaking.
        for skip in [
            json!({ "channel": "C1", "user": "U7", "ts": "1", "bot_id": "B1" }),
            json!({ "channel": "C1", "user": "U7", "ts": "1", "subtype": "message_changed" }),
            json!({ "channel": "C1", "ts": "1", "text": "no user" }),
        ] {
            assert!(to_inbound(&skip, Some("UBOT")).is_none(), "{skip}");
        }
        let file = json!({ "channel": "C1", "user": "U7", "ts": "1", "subtype": "file_share", "files": [{}] });
        assert!(
            to_inbound(&file, Some("UBOT"))
                .expect("file share")
                .has_files
        );
    }

    #[test]
    fn feedback_reactions_and_times() {
        assert_eq!(feedback_value("+1::skin-tone-3"), Some(1));
        assert_eq!(feedback_value("x"), Some(-1));
        assert_eq!(feedback_value("octopus"), None);
        assert_eq!(ts_iso("1712345678.123456"), "2024-04-05T19:34:38.123Z");
    }
}
