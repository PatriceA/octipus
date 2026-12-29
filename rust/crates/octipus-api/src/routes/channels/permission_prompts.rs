//! Permission prompts in chat (KI #68; Node `forwardPermissionRequestToChannel`
//! and `tryResolvePermissionFromChannel`, src/channels/index.ts): an
//! ASK-level permission request is posted in the messaging chat its session
//! came from and answered by a typed yes/no there.
//!
//! A reply answers only the newest prompt asked of that user in that chat
//! (and group thread) when the reply came in; in a group thread only a bare
//! yes/no counts. A prompt with details goes only to a chat that is still
//! one of the user's verified private chats. A prompt
//! resolved by any other route (web app, expiry) is forgotten. A prompt that
//! cannot be delivered, or one from a group thread whose channel was removed
//! or paused, is denied so the turn does not hang.
//!
//! Deviations from Node, recorded in docs/handoffs/ad09077b.md:
//! - The prompt is recorded before it is sent, not after (as in
//!   `approvals::post_recorded`): a reply is handled on another task, so a
//!   reply typed at once must find it.
//! - The adapters have no `sendPrivate`: a group thread gets the prompt
//!   without details and Node's "could not show you the details privately"
//!   text.
//! - A bridged room's request is left to the web app (Node asks in the
//!   bridged thread for a turn asked from the platform).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use octipus_agent::permissions::{PermissionManager, PermissionRequestEvent, SettleError};
use octipus_agent::swarm::CLI_QUESTION_TOOL;
use serde_json::Value;

use super::approvals::{self, Reply};
use super::registry::{self, Outbound};
use crate::AppState;

/// `MESSAGING_CHANNELS`: channel types a human can be prompted on.
const MESSAGING: [&str; 6] = [
    "telegram",
    "teams",
    "slack",
    "discord",
    "mattermost",
    "whatsapp",
];
/// `recentlyResolved` bound.
const RESOLVED_CAP: usize = 1_000;

/// `PendingChannelPermission`.
#[derive(Debug, Clone)]
pub(super) struct Pending {
    request_id: String,
    channel_type: String,
    channel_id: String,
    /// Group channels only: the thread the prompt was posted in.
    thread: Option<String>,
    /// Named in the confirmation, so the user sees what the reply decided.
    tool_name: String,
    /// When it was recorded (ms): a reply answers the newest prompt.
    posted_at: i64,
}

/// Prompts waiting for a typed reply, keyed by user, chat and thread.
static PENDING: LazyLock<Mutex<HashMap<String, Vec<Pending>>>> = LazyLock::new(Mutex::default);
/// `recentlyResolved`: requests resolved before their prompt was recorded.
static RESOLVED: LazyLock<Mutex<VecDeque<String>>> = LazyLock::new(Mutex::default);
/// The process's manager (`getPermissionManager()`); a reply settles through
/// it so the waiting agent wakes.
// ponytail: one manager per process; a second `listen` replaces the first.
static MANAGER: LazyLock<Mutex<Weak<PermissionManager>>> = LazyLock::new(Mutex::default);

fn key(user: &str, kind: &str, chat: &str, thread: Option<&str>) -> String {
    [user, kind, chat, thread.unwrap_or_default()].join("\0")
}

fn remove(key: &str, request: &str) {
    let mut book = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(list) = book.get_mut(key) {
        list.retain(|p| p.request_id != request);
        if list.is_empty() {
            book.remove(key);
        }
    }
}

fn recently_resolved(request: &str) -> bool {
    RESOLVED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|r| r == request)
}

/// `forgetResolvedChannelPermission`.
fn forget_resolved(user: &str, request: &str) {
    {
        let mut seen = RESOLVED.lock().unwrap_or_else(PoisonError::into_inner);
        seen.retain(|r| r != request);
        seen.push_back(request.to_owned());
        if seen.len() > RESOLVED_CAP {
            seen.pop_front();
        }
    }
    let prefix = format!("{user}\0");
    let mut book = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
    book.retain(|k, list| {
        if k.starts_with(&prefix) {
            list.retain(|p| p.request_id != request);
        }
        !list.is_empty()
    });
}

/// Wire `pm`'s requests and resolutions to the chats (`onRequest` /
/// `onResolved` in Node's `initializeChannels`).
pub(crate) fn listen(state: &Arc<AppState>, pm: &Arc<PermissionManager>) {
    *MANAGER.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(pm);
    let weak_state = Arc::downgrade(state);
    let weak_pm = Arc::downgrade(pm);
    pm.on_request(Arc::new(move |r| {
        let (Some(state), Some(pm)) = (weak_state.upgrade(), weak_pm.upgrade()) else {
            return;
        };
        let r = r.clone();
        tokio::spawn(async move {
            if let Err(error) = forward(&state, &pm, &r).await {
                tracing::error!(%error, request_id = %r.request_id, "Could not post a permission request in chat");
            }
        });
    }));
    pm.on_resolved(Arc::new(|r| forget_resolved(&r.user_id, &r.request_id)));
}

type SessionRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
);

/// `forwardPermissionRequestToChannel`.
#[allow(clippy::too_many_lines)] // one Node function, kept in its order
async fn forward(
    state: &AppState,
    pm: &PermissionManager,
    r: &PermissionRequestEvent,
) -> Result<(), String> {
    let e = |e: sqlx::Error| e.to_string();
    let Some(session) = r
        .session_id
        .as_deref()
        .filter(|s| crate::pipeline::workspace::is_uuid(s))
    else {
        return Ok(());
    };
    if r.user_id.is_empty() || !approvals::channels_on(state).await {
        return Ok(());
    }
    let db = state.db().map_err(|f| format!("{f:?}"))?;
    let row: Option<SessionRow> = sqlx::query_as(
        "SELECT channel_type, channel_id, group_channel_id::text, thread_id,
                coalesce(kind = 'room', false)
         FROM sessions WHERE id = $1::uuid",
    )
    .bind(session)
    .fetch_optional(db)
    .await
    .map_err(e)?;
    let Some((kind, chat, group, thread, is_room)) = row else {
        return Ok(());
    };
    // A routine's session has no chat of its own: while its user carries it
    // on from one, they are asked there.
    let (kind, chat) = match approvals::talking_from(session) {
        Some((from, to))
            if !kind.as_deref().is_some_and(|k| MESSAGING.contains(&k)) && group.is_none() =>
        {
            (Some(from), Some(to))
        }
        _ => (kind, chat),
    };
    let (Some(kind), Some(chat)) = (kind, chat) else {
        return Ok(());
    };
    // ponytail: a bridged room's request waits in the web app; Node asks in
    // the bridged thread when the running turn came from the platform.
    if is_room || chat.is_empty() || !MESSAGING.contains(&kind.as_str()) {
        return Ok(());
    }
    let user = r.user_id.as_str();
    if let Some(group) = &group
        && !approvals::group_active(db, group, &kind, &chat)
            .await
            .map_err(e)?
    {
        // Permission requests do not expire: left pending, the turn (and its
        // session lock) would never be released.
        tracing::info!(
            session,
            chat,
            "Permission request from a group thread whose channel is removed or paused — denying it"
        );
        deny(
            pm,
            &r.request_id,
            user,
            "the group channel this conversation belongs to was removed or is paused",
        )
        .await;
        return Ok(());
    }
    if recently_resolved(&r.request_id) {
        return Ok(());
    }
    // The details go only to a chat that is still the user's own: the
    // session keeps its chat after the binding is revoked or moves to
    // another user. Such a request is answered in the web app.
    if group.is_none()
        && !super::delivery::owns_chat(db, user, &kind, &chat)
            .await
            .map_err(e)?
    {
        tracing::info!(
            session,
            kind,
            "Permission request not posted in chat: the chat is no longer the user's own; it can be answered in the web app"
        );
        return Ok(());
    }
    let thread = group.as_ref().and(thread);
    let tool_name = [&r.tool_name, &r.action]
        .into_iter()
        .find(|t| !t.is_empty())
        .map_or_else(|| "unknown".to_owned(), Clone::clone);
    let content = if group.is_some() {
        let name: Option<String> =
            sqlx::query_scalar("SELECT username FROM users WHERE id = $1::uuid")
                .bind(user)
                .fetch_optional(db)
                .await
                .map_err(e)?;
        let name = name.unwrap_or_else(|| "The requester".into());
        let how = super::group::answer_how(&kind, thread.as_deref());
        format!(
            "🔒 {name}: Octipus needs your permission to use \"{tool_name}\". I could not show you the details privately here; check the request in the Octipus web app, or reply \"no\".\n\nOnly {name} can reply \"yes\" to allow or \"no\" to deny, {how}."
        )
    } else {
        prompt(r, &tool_name)
    };
    let k = key(user, &kind, &chat, thread.as_deref());
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(k.clone())
        .or_default()
        .push(Pending {
            request_id: r.request_id.clone(),
            channel_type: kind.clone(),
            channel_id: chat.clone(),
            thread: thread.clone(),
            tool_name,
            posted_at: chrono::Utc::now().timestamp_millis(),
        });
    let msg = Outbound {
        content,
        thread_id: thread,
        reply_to: None,
        attachments: Vec::new(),
    };
    let sent = match registry::get(&kind) {
        Some(channel) => channel.send(&chat, &msg).await.map(|_| ()),
        None => Err("channel not running".into()),
    };
    if let Err(error) = sent {
        // The prompt never reached a human: denied now, not left to stall.
        remove(&k, &r.request_id);
        tracing::error!(%error, kind, "Failed to forward permission request to channel — denying it");
        deny(
            pm,
            &r.request_id,
            user,
            &format!("could not be delivered to the {kind} channel"),
        )
        .await;
    }
    Ok(())
}

async fn deny(pm: &PermissionManager, request: &str, user: &str, why: &str) {
    if let Err(error) = pm.deny(request, user, Some(why)).await {
        tracing::error!(%error, request, "Failed to deny an undeliverable permission request");
    }
}

/// A truthy argument as Node's `args.path || …` reads it.
fn arg(args: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| match &args[*k] {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(true) => Some("true".into()),
        Value::Array(_) | Value::Object(_) => Some(args[*k].to_string()),
        _ => None,
    })
}

fn clip(s: &str, max: usize) -> String {
    // ponytail: counts chars, Node counts UTF-16 units; equal for BMP text.
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max).collect::<String>())
    } else {
        s.to_owned()
    }
}

/// The prompt with its details, for the user's own chat.
fn prompt(r: &PermissionRequestEvent, tool_name: &str) -> String {
    let place = approvals::in_workspace(r.workspace.as_ref().map(|w| w.name.as_str()));
    if r.tool_id == CLI_QUESTION_TOOL
        && let Some(questions) = r.args["questions"].as_array().filter(|q| !q.is_empty())
    {
        let lines: Vec<String> = questions
            .iter()
            .map(|q| {
                let labels: Vec<&str> = q["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|o| o["label"].as_str())
                    .collect();
                let opts = if labels.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", labels.join(" / "))
                };
                format!("• {}{opts}", q["question"].as_str().unwrap_or_default())
            })
            .collect();
        let what = if questions.len() == 1 {
            "a question"
        } else {
            "questions"
        };
        return format!(
            "❓ The agent{place} has {what} for you:\n{}\n\nAnswer in the Octipus web app, or reply \"no\" to decline.",
            lines.join("\n")
        );
    }
    let a = &r.args;
    let detail = if let Some(path) = arg(a, &["path", "file_path", "filename", "directory"]) {
        format!("\nFile: {path}")
    } else if let Some(cmd) = arg(a, &["command"]) {
        format!("\nCommand: {}", clip(&cmd, 120))
    } else if let Some(url) = arg(a, &["url"]) {
        format!("\nURL: {url}")
    } else if let Some(query) = arg(a, &["query"]) {
        format!("\nQuery: {query}")
    } else if let (Some(target), Some(message)) =
        (arg(a, &["target", "channel"]), arg(a, &["message"]))
    {
        format!("\nTo: {target}\nMessage: {}", clip(&message, 100))
    } else {
        String::new()
    };
    format!(
        "🔒 Permission required{place}: the agent wants to use \"{tool_name}\".{detail}\n\nReply \"yes\" to allow or \"no\" to deny."
    )
}

/// The newest prompt waiting for this reply's user in its chat (and thread).
pub(super) fn newest(r: &Reply<'_>) -> Option<Pending> {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key(r.user, r.kind, r.chat, r.thread))
        .and_then(|l| l.last().cloned())
}

/// The typed answer: a bare yes/no in a group thread, Node's looser prefix
/// match in a 1:1 chat.
fn answer(text: &str, group: bool) -> Option<bool> {
    static YES: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(yes|y|approve|allow|go|ok|sure|ja|confirm)\b")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    static NO: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(no|n|deny|reject|stop|cancel|nein|abort)\b")
            .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
    });
    if group {
        return super::group::bare_reply(text).map(|a| a == "yes");
    }
    let t = text.trim();
    if YES.is_match(t) {
        Some(true)
    } else if NO.is_match(t) {
        Some(false)
    } else {
        None
    }
}

/// `tryResolvePermissionFromChannel` for `pending`, the prompt that was
/// newest when the reply came in: a prompt posted after it is never
/// answered by it, and one resolved meanwhile is reported as stale. True
/// when the message was consumed. The prompt is dropped only after a
/// definite result, so a failed approve leaves it answerable.
pub(super) async fn try_resolve(r: &Reply<'_>, pending: Option<Pending>) -> Result<bool, String> {
    if r.has_attachments {
        return Ok(false);
    }
    let Some(pending) = pending else {
        return Ok(false);
    };
    let Some(approved) = answer(r.text, r.thread.is_some()) else {
        return Ok(false);
    };
    let pm = MANAGER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade();
    let Some(pm) = pm else {
        return Ok(false);
    };
    let settled = if approved {
        pm.approve(&pending.request_id, r.user, None).await
    } else {
        pm.deny(&pending.request_id, r.user, None).await
    };
    let tool = &pending.tool_name;
    let k = key(r.user, r.kind, r.chat, r.thread);
    let content = match settled {
        Ok(resolved) => {
            remove(&k, &pending.request_id);
            let waiting = PENDING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&k)
                .map_or(0, Vec::len);
            let more = match waiting {
                0 => String::new(),
                1 => " (1 more permission request waiting.)".into(),
                n => format!(" ({n} more permission requests waiting.)"),
            };
            match (resolved, approved) {
                (false, _) => format!(
                    "That permission request for \"{tool}\" was already answered elsewhere or has expired; nothing was changed.{more}"
                ),
                (true, true) => format!("Permission granted for \"{tool}\". Continuing...{more}"),
                (true, false) => format!("Permission denied for \"{tool}\".{more}"),
            }
        }
        // A question a typed "yes" cannot answer: the request and its prompt stay.
        Err(SettleError::NeedsAnswers(_)) => format!(
            "\"{tool}\" asks you questions, and \"yes\" alone does not answer them. Answer them in the Octipus web app, or reply \"no\" to decline."
        ),
        Err(SettleError::Db(error)) => return Err(error.to_string()),
    };
    let msg = Outbound {
        content,
        thread_id: pending.thread.clone(),
        reply_to: None,
        attachments: Vec::new(),
    };
    let sent = match registry::get(&pending.channel_type) {
        Some(channel) => channel.send(&pending.channel_id, &msg).await.map(|_| ()),
        None => Err("channel not running".into()),
    };
    if let Err(error) = sent {
        tracing::warn!(%error, kind = pending.channel_type, "Could not confirm a permission reply in the chat");
    }
    Ok(true)
}

/// `tryResolvePromptReply`: a typed yes/no for a prompt posted in this chat,
/// a permission request or an agent approval. Both are chosen once, when
/// the reply comes in, and each resolver answers only the one chosen. The
/// newer of the two is answered first, the other only if the reply does not
/// answer that one.
pub(crate) async fn try_resolve_prompt_reply(
    state: &AppState,
    r: &Reply<'_>,
) -> Result<bool, String> {
    // Both chosen as of now, before any await (KI #68).
    resolve_waiting(state, r, waiting(r)).await
}

/// What a reply could answer when it came in.
pub(crate) struct Waiting {
    permission: Option<Pending>,
    seen: u64,
}

/// [`Waiting`] for `r`, taken now. A caller that awaits before it resolves
/// takes this first, so that a prompt posted meanwhile is never answered.
pub(crate) fn waiting(r: &Reply<'_>) -> Waiting {
    Waiting {
        permission: newest(r),
        seen: approvals::seen(),
    }
}

/// [`try_resolve_prompt_reply`] among what was waiting at [`waiting`].
pub(crate) async fn resolve_waiting(
    state: &AppState,
    r: &Reply<'_>,
    Waiting { permission, seen }: Waiting,
) -> Result<bool, String> {
    let approval = approvals::newest_shown(state, r, seen).await?;
    let approval_first = approval.as_ref().map_or(0, approvals::Shown::at)
        > permission.as_ref().map_or(0, |p| p.posted_at);
    let (mut approval, mut permission) = (Some(approval), Some(permission));
    for first in [approval_first, !approval_first] {
        let consumed = if first {
            approvals::try_resolve(state, r, approval.take().flatten(), seen).await?
        } else {
            try_resolve(r, permission.take().flatten()).await?
        };
        if consumed {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Test seam (`_resetPendingChannelPermissionsForTests`).
#[cfg(test)]
pub(crate) fn forget_all() {
    PENDING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    RESOLVED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(tool_id: &str, args: Value) -> PermissionRequestEvent {
        PermissionRequestEvent {
            request_id: "r".into(),
            user_id: "u".into(),
            agent_id: "a".into(),
            tool_id: tool_id.into(),
            action: "execute".into(),
            tool_name: "shell".into(),
            args,
            session_id: None,
            workspace: None,
        }
    }

    #[test]
    fn typed_answers_and_prompt_text_follow_node_issue68() {
        assert_eq!(answer("Yes please", false), Some(true));
        assert_eq!(answer("ok", false), Some(true));
        assert_eq!(answer("nein", false), Some(false));
        assert_eq!(answer("maybe later", false), None);
        // A group thread: talk to colleagues is not an answer.
        assert_eq!(answer("yes, but ask Dana first", true), None);
        assert_eq!(answer("no.", true), Some(false));

        let long = "x".repeat(130);
        let p = prompt(&event("shell", json!({ "command": long })), "shell");
        assert!(p.contains(&format!("Command: {}…", "x".repeat(120))), "{p}");
        assert!(p.ends_with("Reply \"yes\" to allow or \"no\" to deny."));
        let p = prompt(&event("fs", json!({ "file_path": "/etc/hosts" })), "write");
        assert!(p.contains("\nFile: /etc/hosts"), "{p}");
        let q = json!({ "questions": [{ "question": "Which DB?", "options": [{ "label": "pg" }, { "label": "sqlite" }] }] });
        let p = prompt(&event(CLI_QUESTION_TOOL, q), "ask");
        assert!(
            p.starts_with("❓ The agent has a question for you:\n• Which DB? (pg / sqlite)"),
            "{p}"
        );
    }

    #[test]
    fn permission_prompt_reply_and_command_boundaries_issue68() {
        assert_eq!(answer("  YES  ", true), Some(true));
        assert_eq!(answer("yesman", false), None);
        assert_eq!(answer("nobody", false), None);
        assert_eq!(answer("   ", false), None);

        for (length, truncated) in [(119, false), (120, false), (121, true)] {
            let command = "x".repeat(length);
            let text = prompt(&event("shell", json!({ "command": command })), "shell");
            let suffix = if truncated { "…" } else { "" };
            let expected = format!("Command: {}{suffix}", "x".repeat(length.min(120)));
            assert_eq!(text.lines().nth(1), Some(expected.as_str()));
        }
    }
}
