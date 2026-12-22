//! Teams group chats and team channels on the group-channel rules
//! (src/channels/teams/group.ts and the `groupDeps` of teams/index.ts).
//!
//! - **Addressing.** Without resource-specific consent Teams only delivers
//!   messages that @mention the bot; the mention entity for `recipient.id`
//!   is what counts.
//! - **Threads.** A team channel's conversation id carries the thread root
//!   (`19:…@thread.tacv2;messageid=<root>`); the enrolment is keyed by the id
//!   without it. A group chat is one conversation, `main`.
//! - **Context.** The bot cannot read the conversation back without Graph
//!   RSC, so the transcript is what it saw ([`group::record`]).

use std::sync::{Arc, LazyLock};

use futures_util::future::BoxFuture;
use regex::Regex;
use serde_json::Value;
use sqlx::PgPool;

use super::super::group::{
    self, BUFFER_BOT_ID, Buffered, ContextQuery, Dispatch, GroupDeps, GroupInbound, HintTarget,
    Hints, PlatformText, Post,
};
use super::super::registry::{Channel, Outbound};
use super::super::{MAIN_THREAD, group_store};
use super::{Teams, kind_of, split_conversation_id};
use crate::AppState;

static HINTS: LazyLock<Hints> = LazyLock::new(|| {
    Hints::new(PlatformText {
        platform: "Teams",
        link_how: "send me `link` in a 1:1 chat",
        take_also: "or reply in a thread with `@Octipus take this` to take its first message",
        follow_how: "I reply in the thread (in a group chat, mention me each time)",
    })
});

/// `TEAMS_FEEDBACK`.
fn feedback_value(reaction: &str) -> Option<i16> {
    match reaction {
        "like" | "heart" => Some(1),
        "sad" | "angry" => Some(-1),
        _ => None,
    }
}

/// `teamsUserKey`: the AAD object id, else the channel account id.
pub(super) fn user_key(from: Option<&Value>) -> Option<String> {
    let s = |k: &str| {
        from?
            .get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
    };
    s("aadObjectId").or_else(|| s("id")).map(str::to_owned)
}

/// `plain`: `<at>Name</at>` and some HTML as plain text.
#[expect(clippy::expect_used, reason = "static patterns")]
fn plain(text: &str) -> String {
    static AT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<at>([^<]*)</at>").expect("static regex"));
    static BR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>").expect("static regex"));
    static TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)</?[a-z][^>]*>").expect("static regex"));
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(amp|lt|gt|quot|apos|#39|nbsp);").expect("static regex"));
    static SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+").expect("static regex"));
    let t = AT.replace_all(text, "@$1");
    let t = BR.replace_all(&t, "\n");
    let t = TAG.replace_all(&t, " ");
    let t = ENTITY.replace_all(&t, |c: &regex::Captures<'_>| {
        match &c[1] {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" | "#39" => "'",
            _ => " ",
        }
        .to_owned()
    });
    SPACE.replace_all(&t, " ").trim().to_owned()
}

/// `toGroupInbound`: a group chat or channel message; `None` for a 1:1 chat.
pub(super) fn to_inbound(a: &Value) -> Option<GroupInbound> {
    let kind = kind_of(a);
    if kind == "personal" {
        return None;
    }
    let mut text = a
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let bot = a.pointer("/recipient/id");
    let mut mentioned = false;
    for e in a
        .get("entities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if e.get("type").and_then(Value::as_str) == Some("mention")
            && bot.is_some()
            && e.pointer("/mentioned/id") == bot
        {
            mentioned = true;
            if let Some(m) = e
                .get("text")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
            {
                text = text.replace(m, "");
            }
        }
    }
    let message = a.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    let (base, root) = split_conversation_id(a.pointer("/conversation/id")?.as_str()?);
    let in_thread = kind == "channel" && root.is_some_and(|r| r != message);
    Some(GroupInbound {
        user: user_key(a.get("from"))?,
        channel: base.to_owned(),
        thread: root.filter(|_| in_thread).map(str::to_owned),
        reply_thread: if kind == "channel" {
            root.map_or_else(|| message.clone(), str::to_owned)
        } else {
            MAIN_THREAD.into()
        },
        message,
        text: plain(&text),
        mentioned,
        replied_to_bot: false,
        reply_to: None,
        has_files: a
            .get("attachments")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|x| {
                x.get("contentUrl")
                    .is_some_and(|u| u.as_str().is_some_and(|u| !u.is_empty()))
                    && x.get("contentType").and_then(Value::as_str) != Some("text/html")
            }),
        // ponytail: Teams files stay out of the turn (KI #68 covers Telegram,
        // WhatsApp and Slack); add them with the Teams media download.
        attachments: Vec::new(),
    })
}

pub(super) struct Deps {
    pub(super) teams: Arc<Teams>,
    pub(super) state: Arc<AppState>,
    pub(super) activity: Value,
    bot_id: String,
    bot: String,
    in_channel: bool,
}

impl Deps {
    pub(super) fn new(teams: Arc<Teams>, state: Arc<AppState>, activity: Value) -> Self {
        let s = |p: &str| {
            activity
                .pointer(p)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        };
        let bot_id = s("/recipient/id").unwrap_or_default().to_owned();
        let bot = format!("@{}", s("/recipient/name").unwrap_or("Octipus"));
        let in_channel = kind_of(&activity) == "channel";
        Self {
            teams,
            state,
            activity,
            bot_id,
            bot,
            in_channel,
        }
    }

    async fn send(&self, chat: &str, thread: Option<&str>, text: &str) -> Result<String, String> {
        let out = Outbound {
            content: text.into(),
            thread_id: thread.filter(|_| self.in_channel).map(str::to_owned),
            reply_to: None,
            attachments: Vec::new(),
        };
        self.teams.send(chat, &out).await
    }
}

impl GroupDeps for Deps {
    fn kind(&self) -> &'static str {
        "teams"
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
        group_store::should_send_hint(&format!("teams:{key}"))
    }
    fn channel_label<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let name = self
                .activity
                .pointer("/channelData/channel/name")
                .or_else(|| self.activity.pointer("/conversation/name"))
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())?;
            Some(if self.in_channel {
                format!("#{name}")
            } else {
                name.to_owned()
            })
        })
    }
    fn display_name<'a>(&'a self, user: &'a str) -> BoxFuture<'a, String> {
        Box::pin(async move {
            self.teams
                .name_of(user)
                .unwrap_or_else(|| "a member".into())
        })
    }
    fn post_private<'a>(
        &'a self,
        user: &'a str,
        text: &'a str,
        at: &'a HintTarget,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.teams.send_direct(user, text).await {
                return;
            }
            // No way to reach them privately: answer in place. Hints carry no secrets.
            let thread = at
                .thread
                .clone()
                .or_else(|| self.in_channel.then(|| at.message.clone()));
            if let Err(err) = self.send(&at.channel, thread.as_deref(), text).await {
                tracing::error!(%err, "Teams group: hint failed");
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
            if let Err(err) = self.send(chat, Some(thread), text).await {
                tracing::error!(%err, "Teams group: posting in the thread failed");
            }
        })
    }
    fn read_context<'a>(&'a self, q: &'a ContextQuery) -> BoxFuture<'a, String> {
        Box::pin(async move {
            group::render_context(
                &group::messages("teams", &q.channel, &q.reply_thread),
                &q.message,
                &[BUFFER_BOT_ID],
                q.label.as_deref(),
                self.in_channel,
                &group::fence_tag(),
            )
        })
    }
    /// Only messages the bot saw can be read back.
    fn read_message<'a>(&'a self, chat: &'a str, id: &'a str) -> BoxFuture<'a, Option<Post>> {
        Box::pin(async move {
            // ponytail: Node searches every buffered thread of the chat
            // (`findGroupMessageAnywhere`); the root's own thread, then this
            // message's thread, then `main` cover what `take this` reads.
            let here = to_inbound(&self.activity).map(|i| i.reply_thread);
            let (thread, m) = [Some(id.to_owned()), here, Some(MAIN_THREAD.to_owned())]
                .into_iter()
                .flatten()
                .find_map(|t| group::find_message("teams", chat, &t, id).map(|m| (t, m)))?;
            Some(Post {
                id: m.id,
                text: m.text,
                user: if m.author_id.as_deref() == Some(BUFFER_BOT_ID) {
                    Some(self.bot_id.clone())
                } else {
                    m.author_id
                },
                thread: (self.in_channel && thread != id).then_some(thread),
            })
        })
    }
    fn permalink<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move { None })
    }
    fn forget(&self, chat: &str) {
        self.teams.mark_group(chat, false);
        group::forget_chat("teams", chat);
    }
    fn seen(&self, msg: &GroupInbound, _: &group_store::GroupChannel) {
        self.teams.mark_group(&msg.channel, true);
        if msg.text.is_empty() {
            return;
        }
        group::record(
            "teams",
            &msg.channel,
            &msg.reply_thread,
            Buffered {
                id: msg.message.clone(),
                author: self
                    .teams
                    .name_of(&msg.user)
                    .unwrap_or_else(|| "a member".into()),
                author_id: Some(msg.user.clone()),
                text: msg.text.clone(),
                at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                addressed: msg.mentioned || msg.replied_to_bot,
            },
        );
    }
    fn dispatch<'a>(&'a self, d: Dispatch) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let ch: Arc<dyn Channel> = self.teams.clone();
            group::run_turn(&self.state, &ch, d).await;
        })
    }
}

/// A group chat or channel message (`handleGroupMessage` via `toGroupInbound`).
pub(super) async fn handle(teams: Arc<Teams>, state: Arc<AppState>, activity: Value) {
    let Some(inbound) = to_inbound(&activity) else {
        return;
    };
    if let Some(name) = activity.pointer("/from/name").and_then(Value::as_str) {
        teams.remember_name(&inbound.user, name);
    }
    let chat = inbound.channel.clone();
    let deps = Deps::new(teams, state, activity);
    if let Err(err) = group::handle_message(inbound, &deps).await {
        tracing::error!(%err, chat, "Teams group message handling failed");
    }
}

/// `handleReaction`: 👍 / ❤️ or 😢 / 😠 on a bot reply is group feedback.
pub(super) async fn reaction(teams: Arc<Teams>, state: Arc<AppState>, activity: Value) {
    let Some(reply_to) = activity
        .get("replyToId")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    if kind_of(&activity) == "personal" {
        return;
    }
    let (Some(conv), Some(user)) = (
        activity.pointer("/conversation/id").and_then(Value::as_str),
        user_key(activity.get("from")),
    ) else {
        return;
    };
    let base = split_conversation_id(conv).0.to_owned();
    let changes: Vec<(Vec<Value>, bool)> = [("reactionsAdded", false), ("reactionsRemoved", true)]
        .into_iter()
        .map(|(k, removed)| {
            (
                activity
                    .get(k)
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                removed,
            )
        })
        .collect();
    let deps = Deps::new(teams, state, activity);
    for (list, removed) in changes {
        for r in list {
            let Some(value) = r
                .get("type")
                .and_then(Value::as_str)
                .and_then(feedback_value)
            else {
                continue;
            };
            if let Err(err) =
                group::handle_feedback(&user, &base, &reply_to, value, removed, &deps).await
            {
                tracing::error!(%err, "Teams group feedback failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn group_chats_and_channels_map_onto_the_group_rules() {
        let a = json!({
            "type": "message", "id": "1700",
            "text": "<at>Octipus</at> when &amp; where?<br>soon",
            "from": { "id": "29:x", "aadObjectId": "aad-7", "name": "Anna" },
            "recipient": { "id": "28:bot", "name": "Octipus" },
            "conversation": { "id": "19:c@thread.tacv2;messageid=1600", "conversationType": "channel" },
            "entities": [{ "type": "mention", "text": "<at>Octipus</at>", "mentioned": { "id": "28:bot" } }]
        });
        let i = to_inbound(&a).expect("a channel post");
        assert!(i.mentioned);
        assert_eq!(i.text, "when & where?\nsoon");
        assert_eq!(i.user, "aad-7");
        assert_eq!(i.channel, "19:c@thread.tacv2");
        assert_eq!(i.thread.as_deref(), Some("1600"));
        assert_eq!(i.reply_thread, "1600");

        let chat = json!({
            "id": "5", "text": "hi", "from": { "id": "29:y" }, "recipient": { "id": "28:bot" },
            "conversation": { "id": "19:g@thread.v2", "conversationType": "groupChat" }
        });
        let i = to_inbound(&chat).expect("a group chat post");
        assert!(!i.mentioned);
        assert_eq!((i.reply_thread.as_str(), i.thread), (MAIN_THREAD, None));
        let personal = json!({ "id": "5", "from": { "id": "29:y" }, "recipient": { "id": "28:bot" },
            "conversation": { "id": "a:1", "conversationType": "personal" } });
        assert!(to_inbound(&personal).is_none());
        assert_eq!(feedback_value("heart"), Some(1));
        assert_eq!(feedback_value("angry"), Some(-1));
        assert_eq!(feedback_value("laugh"), None);
    }
}
