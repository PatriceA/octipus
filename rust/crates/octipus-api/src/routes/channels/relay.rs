//! `relayRoomMessage` (src/channels/group-bridge.ts): a bridged room, read in
//! its platform thread. A member's post from the web room and the room's
//! answers go out through the bound channel's adapter, per room in commit
//! order. Rows posted from the platform (`bridged`) and progress rows stay in
//! the room; a room that is not open, not in the channel's space now, or whose
//! channel is paused is never relayed.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::oneshot;

use super::registry::{self, Outbound};

/// Per room: the id and done signal of the last relay queued.
type Chains = (HashMap<String, (u64, oneshot::Receiver<()>)>, u64);
static CHAINS: LazyLock<Mutex<Chains>> = LazyLock::new(Mutex::default);

/// `relayRoomMessage`: queue the room row `message` for the platform behind
/// the room's earlier rows. Not awaited by the poster.
pub(crate) fn relay_room_message(db: PgPool, room: String, message: String) {
    let (done, waiter) = oneshot::channel();
    let (previous, id) = {
        let mut chains = CHAINS.lock().unwrap_or_else(PoisonError::into_inner);
        chains.1 += 1;
        let id = chains.1;
        let previous = chains.0.insert(room.clone(), (id, waiter)).map(|p| p.1);
        (previous, id)
    };
    tokio::spawn(async move {
        if let Some(previous) = previous {
            // A dropped sender (the earlier relay ended abnormally) releases too.
            let _ = previous.await;
        }
        if let Err(error) = relay(&db, &room, &message).await {
            tracing::error!(%error, room, message, "Group bridge relay failed");
        }
        let _ = done.send(());
        let mut chains = CHAINS.lock().unwrap_or_else(PoisonError::into_inner);
        if chains.0.get(&room).is_some_and(|(last, _)| *last == id) {
            chains.0.remove(&room);
        }
    });
}

type Row = (
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    bool,
);

async fn relay(db: &PgPool, room: &str, message: &str) -> Result<(), String> {
    // `bridgeTargetOf` + `isGroupChannelActive`: an open room of the
    // channel's current space, its owner active.
    let row: Option<Row> = sqlx::query_as(
        "SELECT m.role::text, m.content, coalesce(m.metadata, '{}'::jsonb)::text, u.username,
                g.channel_type, g.channel_id, r.thread_id,
                EXISTS(SELECT 1 FROM messages q WHERE q.id::text = m.metadata->>'replyTo'
                         AND q.session_id = m.session_id AND q.metadata ? 'bridged'
                         AND NOT q.metadata ? 'steered')
         FROM messages m
         JOIN sessions s ON s.id = m.session_id AND s.room_visibility = 'space'
         JOIN group_channel_rooms r ON r.session_id = s.id
         JOIN group_channels g ON g.id = r.group_channel_id AND g.workspace_id = s.workspace_id
         JOIN users owner ON owner.id = g.owner_user_id AND owner.is_active
         LEFT JOIN users u ON u.id = m.author_user_id
         WHERE m.id = $1::uuid AND m.session_id = $2::uuid
         LIMIT 1",
    )
    .bind(message)
    .bind(room)
    .fetch_optional(db)
    .await
    .map_err(|error| error.to_string())?;
    let Some((role, content, meta, author, kind, chat, thread, answers_bridged)) = row else {
        return Ok(());
    };
    let meta: Value = serde_json::from_str(&meta).unwrap_or_default();
    let Some(text) = relay_text(&role, &content, &meta, author.as_deref(), answers_bridged) else {
        return Ok(());
    };
    let Some(channel) = registry::get(&kind) else {
        return Err(format!("the {kind} channel is not running"));
    };
    let out = Outbound {
        content: text,
        thread_id: Some(thread),
        reply_to: None,
        attachments: Vec::new(),
    };
    channel.send(&chat, &out).await.map(drop)
}

/// `relayText`: the text a room row becomes in the thread; `None` for rows
/// that stay in the room.
fn relay_text(
    role: &str,
    content: &str,
    meta: &Value,
    author: Option<&str>,
    answers_bridged: bool,
) -> Option<String> {
    if meta.get("bridged").is_some_and(|b| !b.is_null()) || meta["kind"] == "progress" {
        return None;
    }
    if content.trim().is_empty() {
        return None;
    }
    let text = match role {
        // ponytail: the answer to a post from the platform goes back from
        // `group::bridged_reply` (as a reply, after the requester's access
        // is read again), not here; Node relays it here too. A steered post
        // (S11b) has no waiting reply: its answer comes here.
        "assistant" if answers_bridged => return None,
        "assistant" => super::inbound::for_channel(content),
        "user" => format!(
            "*{}* (in the web room): {content}",
            author.unwrap_or("A member")
        ),
        _ => return None,
    };
    (!text.trim().is_empty()).then(|| super::group::without_mentions(&text))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::relay_text;

    #[test]
    fn rows_from_the_platform_progress_and_bridged_answers_stay_in_the_room() {
        let none = json!({});
        assert_eq!(
            relay_text("user", "hi", &none, Some("ann"), false).as_deref(),
            Some("*ann* (in the web room): hi")
        );
        assert_eq!(
            relay_text("user", "hi", &none, None, false).as_deref(),
            Some("*A member* (in the web room): hi")
        );
        assert_eq!(
            relay_text("assistant", "Here.", &none, None, false).as_deref(),
            Some("Here.")
        );
        let bridged = json!({ "bridged": { "channelType": "slack" } });
        assert_eq!(relay_text("user", "hi", &bridged, None, false), None);
        assert_eq!(
            relay_text("assistant", "x", &json!({"kind":"progress"}), None, false),
            None
        );
        assert_eq!(relay_text("assistant", "Here.", &none, None, true), None);
        assert_eq!(relay_text("assistant", "  ", &none, None, false), None);
        assert_eq!(relay_text("system", "x", &none, None, false), None);
    }
}
