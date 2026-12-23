//! Wait for a CLI subscription's usage limit to reset, then continue.
//!
//! When the owner's own turn ends on a usage limit, the conversation gets a
//! one-shot `time` monitor (docs/MONITORS.md) marked `source.usageLimit`. The
//! monitor worker wakes the same conversation after the reset, so the wait
//! survives a restart and shows, and can be cancelled, like any monitor.

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde_json::json;
use sqlx::PgPool;

/// The next try when the CLI did not say when its limit resets.
const UNKNOWN: TimeDelta = TimeDelta::hours(1);
/// Longest wait worth keeping: a weekly limit and a day.
const LONGEST: TimeDelta = TimeDelta::days(8);
/// Most waits one conversation gets in [`COUNTED`].
const MOST: i64 = 24;
const COUNTED: &str = "25 hours";

/// When to continue: a minute or two after the reset, spread by conversation
/// so that several do not start in the same second.
fn wake_at(session: &str, resets_at: Option<&str>, now: DateTime<Utc>) -> (DateTime<Utc>, bool) {
    let known = resets_at
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .filter(|at| *at > now && *at - now < LONGEST);
    let spread = session.bytes().map(i64::from).sum::<i64>() % 60;
    let after = known.unwrap_or(now + UNKNOWN);
    (after + TimeDelta::seconds(60 + spread), known.is_some())
}

/// The conversation waits for a reset.
pub(crate) async fn pending(db: &PgPool, session: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM monitors WHERE session_id = $1::uuid
                          AND source ? 'usageLimit' AND status IN ('armed', 'ready'))",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// Arm the wait for a personal conversation. `Some`: what to tell the owner.
/// `None`: it does not wait (not a personal chat, a wait the owner paused, or
/// too many waits in a day).
pub(crate) async fn arm(
    db: &PgPool,
    session: &str,
    user: &str,
    model: &str,
    resets_at: Option<&str>,
) -> Result<Option<String>, sqlx::Error> {
    let (at, known) = wake_at(session, resets_at, Utc::now());
    let at = at.to_rfc3339_opts(SecondsFormat::Millis, true);
    let source = json!({ "kind": "time", "at": at, "usageLimit": { "model": model } });
    let continuation = format!(
        "The usage limit of {model} should have reset. Continue the work the limit stopped: the last request in this conversation before this message. If it is already done, say so in one line."
    );
    // One wait per conversation: a later message during the wait moves it.
    let armed = sqlx::query(
        "WITH moved AS (
            UPDATE monitors SET source = $5::jsonb, next_check_at = $6::timestamptz,
                deadline = $6::timestamptz + interval '1 day', updated_at = now()
             WHERE session_id = $1::uuid AND user_id = $2::uuid AND status = 'armed'
               AND source ? 'usageLimit' RETURNING 1),
         added AS (
            INSERT INTO monitors (user_id, session_id, generation, role, name, continuation, source,
                                  interval_seconds, next_check_at, deadline)
            SELECT s.user_id, s.id, coalesce(s.context->>'conversationGeneration', s.context->>'clearedAt', ''),
                   'general', $3, $4, $5::jsonb, 3600, $6::timestamptz, $6::timestamptz + interval '1 day'
              FROM sessions s
             WHERE s.id = $1::uuid AND s.user_id = $2::uuid AND s.kind = 'chat' AND s.status = 'active'
               AND s.group_channel_id IS NULL
               AND (s.workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces w
                    WHERE w.id = s.workspace_id AND w.user_id = s.user_id AND w.kind = 'personal'
                      AND w.archived_at IS NULL))
               AND NOT EXISTS (SELECT 1 FROM monitors m WHERE m.session_id = s.id
                    AND m.source ? 'usageLimit' AND m.status IN ('armed', 'paused', 'ready'))
               AND (SELECT count(*) FROM monitors m WHERE m.session_id = s.id
                    AND m.source ? 'usageLimit' AND m.created_at > now() - $8::interval) < $7
            RETURNING 1)
         SELECT 1 FROM moved UNION ALL SELECT 1 FROM added",
    )
    .bind(session)
    .bind(user)
    .bind(format!("Wait for the {model} usage limit"))
    .bind(continuation)
    .bind(source.to_string())
    .bind(&at)
    .bind(MOST)
    .bind(COUNTED)
    .fetch_optional(db)
    .await?;
    Ok(armed.map(|_| {
        let when = format!("{} {} UTC", &at[..10], &at[11..16]);
        let when = if known {
            format!("Octipus continues here by itself after the reset, at {when}.")
        } else {
            format!("The reset time is not known, so Octipus tries again at {when}.")
        };
        format!("{when} To stop that, cancel the wait under Session tools → Monitors.")
    }))
}

/// A later turn worked: nothing is left to wait for.
pub(crate) async fn clear(db: &PgPool, session: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE monitors SET status = 'cancelled', lease_token = NULL, lease_until = NULL, updated_at = now()
          WHERE session_id = $1::uuid AND source ? 'usageLimit' AND status IN ('armed', 'paused', 'ready')",
    )
    .bind(session)
    .execute(db)
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_wakes_after_the_reset_or_in_an_hour() {
        let now = Utc::now();
        let at = |d: TimeDelta| (now + d).to_rfc3339();
        let minutes = |reset: Option<&str>| {
            let (wake, known) = wake_at("0b1c", reset, now);
            ((wake - now).num_minutes(), known)
        };
        let (wait, known) = minutes(Some(&at(TimeDelta::hours(3))));
        assert!(known && (181..=182).contains(&wait), "{wait}");
        // Unknown, unreadable, past or absurd: try again in an hour.
        for reset in [
            None,
            Some("3pm".to_owned()),
            Some(at(TimeDelta::hours(-1))),
            Some(at(TimeDelta::days(400))),
        ] {
            let (wait, known) = minutes(reset.as_deref());
            assert!(!known && (61..=62).contains(&wait), "{reset:?} {wait}");
        }
    }
}
