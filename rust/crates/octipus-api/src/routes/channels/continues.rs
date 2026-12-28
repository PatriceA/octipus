//! Replying to a routine's result in a chat carries that routine's
//! conversation on: each message sent with a result is kept with its session,
//! and a direct reply to one runs there. So does a reply to the answer.
//!
//! Only direct chats reach here (`super::inbound::route`), and a message is
//! looked up for the sending user and for that user's own sessions.

use sqlx::PgPool;

use super::inbound;
use super::registry::{Channel, Outbound};

const PREFIX: &str = "chat:continues:";
/// How long a sent message can be replied to.
const KEPT_DAYS: i32 = 30;

fn key(kind: &str, user: &str, chat: &str, message: &str) -> String {
    format!("{PREFIX}{kind}:{user}:{}:{chat}:{message}", chat.len())
}

pub(super) async fn canonical_chat(
    db: &PgPool,
    kind: &str,
    user: &str,
    chat: &str,
) -> Result<String, sqlx::Error> {
    if kind == "slack"
        && let Some(identity) = super::delivery::slack_dm_identity(db, chat).await?
    {
        return Ok(identity);
    }
    if kind == "email"
        && let Some(address) = super::email::thread_address(db, user, chat).await?
    {
        return Ok(address);
    }
    Ok(chat.to_owned())
}

/// Keeps `messages`, sent to `user` on `kind`, as ways back into `session`.
pub(crate) async fn remember(
    db: &PgPool,
    kind: &str,
    user: &str,
    chat: &str,
    messages: &[String],
    session: &str,
) -> Result<(), sqlx::Error> {
    let chat = canonical_chat(db, kind, user, chat).await?;
    sqlx::query("DELETE FROM kv_store WHERE key LIKE $1 AND expires_at < now()")
        .bind(format!("{PREFIX}%"))
        .execute(db)
        .await?;
    for message in messages.iter().filter(|m| !m.is_empty()) {
        sqlx::query(
            "INSERT INTO kv_store (key, value, expires_at)
             VALUES ($1, $2, now() + make_interval(days => $3))
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at",
        )
        .bind(key(kind, user, &chat, message))
        .bind(session)
        .bind(KEPT_DAYS)
        .execute(db)
        .await?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReplyTarget {
    Active(String),
    Inactive,
    Legacy,
}

/// Look up the exact conversation. An unscoped legacy record cannot safely
/// route a reply, but it can prevent the reply from becoming unrelated work.
pub(crate) async fn session(
    db: &PgPool,
    kind: &str,
    user: &str,
    chat: &str,
    message: &str,
) -> Result<Option<ReplyTarget>, sqlx::Error> {
    let chat = canonical_chat(db, kind, user, chat).await?;
    // A mail draft sent by hand got its Message-ID then; the draft is what
    // was kept.
    let draft = match kind {
        "email" => super::email::sent_draft(db, user, message).await?,
        _ => None,
    };
    let message = draft.as_deref().unwrap_or(message);
    let scoped = key(kind, user, &chat, message);
    let linked: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT k.key, s.id::text, s.status = 'active' FROM kv_store k
          JOIN sessions s ON s.id::text = k.value
          WHERE k.key IN ($1, $2) AND k.expires_at > now() AND s.user_id = $3::uuid
            AND s.kind <> 'room' AND s.group_channel_id IS NULL
          ORDER BY (k.key = $1) DESC LIMIT 1",
    )
    .bind(&scoped)
    .bind(format!("{PREFIX}{kind}:{user}:{message}"))
    .bind(user)
    .fetch_optional(db)
    .await?;
    Ok(linked.map(|(found, id, active)| {
        if found != scoped {
            ReplyTarget::Legacy
        } else if active {
            ReplyTarget::Active(id)
        } else {
            ReplyTarget::Inactive
        }
    }))
}

/// The enabled controller in the reply's workspace, or the user's default
/// personal workspace for a new conversation. Protected source conversations
/// stay with their own runtime and provider restrictions, and one that only
/// observes takes no replies: it could not act on them.
pub(super) async fn companion(
    db: &PgPool,
    user: &str,
    source: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    if source
        .and_then(octipus_tools::session_level::raised_level)
        .is_some_and(|level| level > 1)
    {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT s.id::text FROM companion_settings c
          JOIN workspaces w ON w.id = c.workspace_id AND w.user_id = c.user_id
          JOIN users u ON u.id = c.user_id
          JOIN sessions s ON s.id = c.supervisor_session_id AND s.user_id = c.user_id AND s.workspace_id = w.id
          WHERE c.user_id = $1::uuid AND c.enabled AND u.is_active
            AND (($2::uuid IS NULL AND w.is_default) OR w.id = (
                SELECT workspace_id FROM sessions WHERE id = $2::uuid AND user_id = u.id AND status = 'active'
                  AND coalesce(protection_level, 1) <= 1 AND coalesce(flow_label, '{}'::jsonb) = '{}'::jsonb))
            AND ($2::uuid IS NULL OR c.autonomy <> 'observe')
            AND w.kind = 'personal' AND w.archived_at IS NULL AND s.status = 'active'
            AND s.kind = 'chat' AND s.group_channel_id IS NULL
            AND jsonb_typeof(s.context->'companionSupervisor') = 'object'",
    )
    .bind(user)
    .bind(source)
    .fetch_optional(db)
    .await
}

/// The longest text each platform takes as one message, where the adapter
/// splits a longer one: a reply to any part must be known.
fn part_size(kind: &str) -> Option<usize> {
    match kind {
        "discord" => Some(1900),
        "slack" => Some(2900),
        "telegram" | "whatsapp" => Some(4000),
        "mattermost" => Some(16_000),
        _ => None,
    }
}

/// Sends `msg` to `chat` and returns the ids of the messages it became.
pub(crate) async fn send_parts(
    channel: &dyn Channel,
    chat: &str,
    msg: &Outbound,
) -> Result<Vec<String>, String> {
    let mut parts = match part_size(channel.kind()) {
        Some(max) if msg.content.len() > max => inbound::split_message(&msg.content, max),
        _ => vec![msg.content.clone()],
    };
    // Files and the reference to the question go with the last part.
    let last = parts.pop().unwrap_or_default();
    let mut ids = Vec::new();
    for part in parts {
        let part = Outbound {
            content: part,
            thread_id: msg.thread_id.clone(),
            ..Outbound::default()
        };
        ids.push(channel.send(chat, &part).await?);
    }
    let rest = Outbound {
        content: last,
        thread_id: msg.thread_id.clone(),
        reply_to: msg.reply_to.clone(),
        attachments: msg.attachments.clone(),
    };
    ids.push(channel.send(chat, &rest).await?);
    Ok(ids)
}
