//! Tells the user's phones that a chat turn they waited for ended
//! (docs/CHAT-CONTINUITY.md, "Told on the phone"): for a message sent with
//! `notify`, unless the chat is open on one of their clients at that moment.
//!
//! The push goes through Google's and Apple's servers, so it carries nothing
//! of the answer: the chat's title at most, and not that either once the
//! chat has read anything above "public".

use std::sync::{Arc, Weak};

use octipus_agent::root_turn::TurnOutcome;
use octipus_agent::service::{MessageResult, TurnCancelled, TurnNotify};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::AppState;
use crate::gateway::ConnectionContext;

/// The connection metadata key a `ping` sets: the chat on the screen.
pub(crate) const VIEWING: &str = "viewing";

/// A client pings every 30 seconds while it is open. One that was silent for
/// longer than two of them has gone without saying so.
const SEEN_FOR_MS: i64 = 75_000;

const TITLE_MAX_CHARS: usize = 100;

/// The heading of the push, `None` when the end is not one to be told of: a
/// command's answer, a turn of Octipus itself, or one the user stopped.
fn heading(ended: &Result<MessageResult, TurnCancelled>) -> Option<&'static str> {
    let r = ended.as_ref().ok()?;
    if r.control || r.internal || r.outcome == Some(TurnOutcome::Cancelled) {
        return None;
    }
    let failed = r.outcome == Some(TurnOutcome::Failed) || r.not_started || r.limit.is_some();
    Some(if failed {
        "Octipus could not finish"
    } else {
        "Octipus answered"
    })
}

/// Whether one of `clients` shows `session` now.
fn on_screen(clients: &[ConnectionContext], session: &str, now: i64) -> bool {
    clients.iter().any(|c| {
        c.metadata.get(VIEWING).and_then(Value::as_str) == Some(session)
            && now - c.last_activity_at < SEEN_FOR_MS
    })
}

/// What the push says below its heading.
pub(crate) fn body(title: Option<&str>, level: Option<i16>) -> String {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(title) if level.is_none_or(|l| l <= 1) => {
            title.chars().take(TITLE_MAX_CHARS).collect()
        }
        _ => "Open the chat to read it.".to_owned(),
    }
}

/// Its title, protection level and workspace.
type Chat = (Option<String>, Option<i16>, Option<String>);

/// [`turn_ended`] for the turns the agent service runs.
pub(crate) fn on_turn_end(state: Weak<AppState>) -> TurnNotify {
    Arc::new(move |user, session, ended| {
        if let Some(state) = state.upgrade() {
            turn_ended(&state, user, session, ended);
        }
    })
}

/// Best effort and off the turn's path, as the push of an approval.
pub(crate) fn turn_ended(
    state: &Arc<AppState>,
    user: &str,
    session: &str,
    ended: &Result<MessageResult, TurnCancelled>,
) {
    let Some(heading) = heading(ended) else {
        return;
    };
    // As the row and a client's `viewing` spell it.
    let Ok(session) = Uuid::parse_str(session).map(|id| id.to_string()) else {
        return;
    };
    if let Some(gateway) = state.gateway()
        && on_screen(&gateway.connections_by_user(user), &session, gateway.now())
    {
        return;
    }
    let (state, user) = (Arc::clone(state), user.to_owned());
    tokio::spawn(async move {
        let Some(native) = state.native.as_ref() else {
            return;
        };
        let row = sqlx::query_as::<_, Chat>(
            "SELECT title, protection_level, workspace_id::text FROM sessions WHERE id = $1::uuid",
        )
        .bind(&session)
        .fetch_optional(&native.db)
        .await;
        let (title, level, workspace) = match row {
            Ok(Some(row)) => row,
            // Deleted meanwhile: there is nothing to open.
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(%err, session_id = session, "No push for the answer: its chat is unreadable");
                return;
            }
        };
        let mut data = Map::from_iter([
            ("kind".to_owned(), Value::from("reply")),
            ("type".to_owned(), Value::from("chat_reply")),
            ("sessionId".to_owned(), Value::from(session)),
        ]);
        if let Some(workspace) = workspace {
            data.insert("workspaceId".to_owned(), workspace.into());
        }
        let body = body(title.as_deref(), level);
        crate::routes::devices::send_to_user(native, &user, heading, &body, None, &data).await;
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_title_is_told_only_of_a_chat_that_read_nothing_sensitive() {
        assert_eq!(body(Some(" Trip "), None), "Trip");
        assert_eq!(body(Some("Trip"), Some(1)), "Trip");
        for (title, level) in [(Some("Trip"), Some(2)), (Some(" "), None), (None, None)] {
            assert_eq!(body(title, level), "Open the chat to read it.");
        }
        assert_eq!(body(Some(&"ä".repeat(300)), None).chars().count(), 100);
    }
}
