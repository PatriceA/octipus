//! `scanCompanionStalls` (`stalls.ts`): a supervised root agent silent for
//! 30 minutes earns one `stall` event. A suspicion asks for inspection; it
//! never stops a worker or resumes a pause.
//!
//! ponytail: no `getActivity()` of a live CLI process (Node's `localActivity`);
//! persisted events, started commands and pending approvals decide. Add it
//! when the Rust agent manager exposes a CLI worker's activity.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use sqlx::PgPool;

pub(crate) const SILENCE_MS: i64 = 30 * 60_000;

/// `companionStallSuspected`.
pub(crate) fn suspected(silence_ms: i64, command_running: bool, awaiting_approval: bool) -> bool {
    !command_running && !awaiting_approval && silence_ms > SILENCE_MS
}

static LAST_SWEEP: Mutex<Option<Instant>> = Mutex::new(None);

type Candidate = (String, String, String, i64, i64, bool, bool, bool);

/// One sweep, at most a minute apart (`force` skips the throttle).
///
/// # Errors
/// A failed query; the next tick retries.
pub(crate) async fn scan(db: &PgPool, force: bool) -> Result<(), sqlx::Error> {
    {
        let mut last = LAST_SWEEP
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !force && last.is_some_and(|t| t.elapsed() < Duration::from_mins(1)) {
            return Ok(());
        }
        *last = Some(Instant::now());
    }
    let candidates: Vec<Candidate> = sqlx::query_as(
        "SELECT a.id, g.id::text, s.id::text, p.progress_ms, p.silence_ms,
           EXISTS (SELECT 1 FROM tool_actions t WHERE t.agent_id = a.id AND t.user_id = a.user_id
             AND t.status = 'started' AND t.created_at > now() - interval '2 hours'),
           EXISTS (SELECT 1 FROM tool_actions t WHERE t.agent_id = a.id AND t.user_id = a.user_id
             AND t.status = 'started' AND t.created_at <= now() - interval '2 hours'),
           EXISTS (SELECT 1 FROM permission_requests r WHERE r.agent_id = a.id AND r.status = 'pending'
             AND (r.expires_at IS NULL OR r.expires_at > now()))
         FROM agents a
         JOIN sessions s ON s.id = a.session_id
         JOIN companion_session_links l ON l.session_id = s.id
         JOIN companion_goals g ON g.id = l.goal_id
         JOIN companion_settings c ON c.user_id = g.user_id AND c.workspace_id = g.workspace_id
         CROSS JOIN LATERAL (SELECT
             (extract(epoch FROM coalesce((SELECT max(e.created_at) FROM agent_events e
               WHERE e.agent_id = a.id AND e.user_id = a.user_id), a.created_at)::timestamptz) * 1000)::bigint AS progress_ms,
             (extract(epoch FROM now() - coalesce((SELECT max(e.created_at) FROM agent_events e
               WHERE e.agent_id = a.id AND e.user_id = a.user_id), a.created_at)::timestamptz) * 1000)::bigint AS silence_ms) p
         WHERE a.status::text = 'running' AND a.created_at < now() - interval '30 minutes'
           AND a.parent_agent_id IS NULL AND s.status::text = 'active' AND g.state = 'active'
           AND l.active AND l.ownership = 'owner' AND c.enabled
           AND a.user_id = g.user_id::text AND a.workspace_id = g.workspace_id
           AND s.user_id = g.user_id AND s.workspace_id = g.workspace_id
         ORDER BY a.created_at LIMIT 100",
    )
    .fetch_all(db)
    .await?;
    for (agent, goal, session, progress_ms, silence_ms, running, stale, approval) in candidates {
        if !suspected(silence_ms, running, approval) {
            continue;
        }
        sqlx::query(
            "INSERT INTO companion_events (goal_id, session_id, kind, source_id, state)
             VALUES ($1::uuid, $2::uuid, 'stall', $3, $4) ON CONFLICT DO NOTHING",
        )
        .bind(goal)
        .bind(session)
        .bind(format!("{agent}:{progress_ms}"))
        .bind(if stale {
            "suspected_command_outcome"
        } else {
            "suspected_stall"
        })
        .execute(db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SILENCE_MS, suspected};

    #[test]
    fn silence_alone_is_not_enough() {
        assert!(suspected(SILENCE_MS + 1, false, false));
        assert!(!suspected(SILENCE_MS, false, false));
        assert!(!suspected(SILENCE_MS + 1, true, false));
        assert!(!suspected(SILENCE_MS + 1, false, true));
    }
}
