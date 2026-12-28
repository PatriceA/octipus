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

fn key(kind: &str, user: &str, message: &str) -> String {
    format!("{PREFIX}{kind}:{user}:{message}")
}

/// Keeps `messages`, sent to `user` on `kind`, as ways back into `session`.
pub(crate) async fn remember(
    db: &PgPool,
    kind: &str,
    user: &str,
    messages: &[String],
    session: &str,
) -> Result<(), sqlx::Error> {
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
        .bind(key(kind, user, message))
        .bind(session)
        .bind(KEPT_DAYS)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// The session a reply to `message` continues, while the user still has it.
pub(crate) async fn session(
    db: &PgPool,
    kind: &str,
    user: &str,
    message: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT s.id::text FROM kv_store k JOIN sessions s ON s.id::text = k.value
          WHERE k.key = $1 AND k.expires_at > now() AND s.user_id = $2::uuid
            AND s.kind <> 'room' AND s.group_channel_id IS NULL",
    )
    .bind(key(kind, user, message))
    .bind(user)
    .fetch_optional(db)
    .await
}

/// The longest text each platform takes as one message, where the adapter
/// splits a longer one: a reply to any part must be known.
fn part_size(kind: &str) -> Option<usize> {
    match kind {
        "discord" => Some(1900),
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
