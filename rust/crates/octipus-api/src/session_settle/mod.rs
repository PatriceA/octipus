//! A session settles by itself when its linked pull request merges, and a
//! settling session does what its project's owner asked for ([`actions`]).
//!
//! The links are `session_pull_requests` rows: an agent's own pull requests
//! ([`octipus_tools::session_prs`]) and the ones the owner adds. [`sweep`]
//! asks GitHub about the unmerged ones ([`github`]) and settles a session once
//! none of its links is open and one of them merged. A kept session is never
//! settled, and one with a run still going waits.

pub(crate) mod actions;
mod github;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Duration, Utc};
use octipus_tools::session_prs::PullRequest;
use sqlx::PgPool;

use crate::AppState;
pub use github::GitHub;
use github::{Seen, State};

/// How many links one pass asks GitHub about. With [`EVERY_OPEN`] this bounds
/// the requests an install makes.
const BATCH: i64 = 30;
/// An open pull request is asked about this often.
const EVERY_OPEN: Duration = Duration::minutes(5);
/// One that is open for a week, or closed without a merge, or unreadable.
const EVERY_SLOW: Duration = Duration::hours(1);
const EVERY_CLOSED: Duration = Duration::hours(6);

/// A link that is due, and whose session it is.
#[derive(sqlx::FromRow)]
struct Link {
    id: String,
    repo: String,
    number: i32,
    user_id: String,
    workspace_id: Option<String>,
    shared: bool,
    age_days: i32,
}

const LINK: &str = "SELECT p.id::text AS id, p.repo, p.number, s.user_id::text AS user_id,
        s.workspace_id::text AS workspace_id, coalesce(w.kind = 'shared', false) AS shared,
        floor(extract(epoch FROM now() - p.created_at) / 86400)::int AS age_days
   FROM session_pull_requests p
   JOIN sessions s ON s.id = p.session_id
   JOIN users u ON u.id = s.user_id AND u.is_active
   LEFT JOIN workspaces w ON w.id = s.workspace_id";

/// One pass at `now`: ask about the due links of unsettled sessions, then
/// settle what a merge finished.
///
/// # Errors
/// The database error. What GitHub refuses is kept with its link, for the
/// owner to read.
pub async fn sweep(state: &Arc<AppState>, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    let Some(db) = state.native.as_ref().map(|n| &n.db) else {
        return Ok(());
    };
    let due: Vec<Link> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LINK} WHERE p.state <> 'merged' AND p.next_check_at <= $1::timestamptz
            AND s.status <> 'completed' AND s.settled_at IS NULL
          ORDER BY p.next_check_at LIMIT $2"
    )))
    .bind(now.to_rfc3339())
    .bind(BATCH)
    .fetch_all(db)
    .await?;
    for link in due {
        check(state, db, &link, now).await?;
    }
    settle_merged(db).await
}

/// [`sweep`] on its own task; nothing while an earlier one still runs.
pub(crate) fn spawn_sweep(state: &Arc<AppState>, now: DateTime<Utc>) {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let state = Arc::clone(state);
    tokio::spawn(async move {
        // Its own task, so that the flag is cleared after a panic too.
        match tokio::spawn(async move { sweep(&state, now).await }).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::error!(%err, "Pull request sweep failed"),
            Err(err) => tracing::error!(%err, "Pull request sweep stopped"),
        }
        RUNNING.store(false, Ordering::Release);
    });
}

/// Ask about one link and keep the answer, or why there is none.
async fn check(
    state: &Arc<AppState>,
    db: &PgPool,
    link: &Link,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let pr = PullRequest {
        repo: link.repo.clone(),
        number: link.number,
    };
    let owner = github::Owner {
        user: &link.user_id,
        workspace: link.workspace_id.as_deref(),
        shared: link.shared,
    };
    match github::look(state, db, &owner, &pr).await {
        Ok(Seen {
            state: seen,
            title,
            head_sha,
            merged_at,
        }) => {
            let next = match seen {
                State::Open if link.age_days < 7 => EVERY_OPEN,
                State::Open => EVERY_SLOW,
                State::Closed | State::Merged => EVERY_CLOSED,
            };
            sqlx::query(
                "UPDATE session_pull_requests SET state = $2, title = $3, head_sha = $4,
                        checked_at = $5::timestamptz, check_error = NULL, next_check_at = $6::timestamptz,
                        merged_at = $7::timestamptz
                  WHERE id = $1::uuid AND state <> 'merged'",
            )
            .bind(&link.id)
            .bind(seen.as_str())
            .bind(title)
            .bind(head_sha)
            .bind(now.to_rfc3339())
            .bind((now + next).to_rfc3339())
            .bind(merged_at.map(|at| at.to_rfc3339()))
            .execute(db)
            .await?;
        }
        Err(why) => {
            tracing::warn!(url = pr.url(), why, "Pull request not checked");
            sqlx::query(
                "UPDATE session_pull_requests SET check_error = $2, checked_at = $3::timestamptz,
                        next_check_at = $4::timestamptz WHERE id = $1::uuid",
            )
            .bind(&link.id)
            .bind(why)
            .bind(now.to_rfc3339())
            .bind((now + EVERY_SLOW).to_rfc3339())
            .execute(db)
            .await?;
        }
    }
    Ok(())
}

/// Ask about the link `id` now, for its owner who just added it or asks
/// again. One that was merged when it was added settles nothing: the owner
/// links it to remember it.
pub(crate) async fn check_now(
    state: &Arc<AppState>,
    id: &str,
    added: bool,
) -> Result<(), sqlx::Error> {
    let Some(db) = state.native.as_ref().map(|n| &n.db) else {
        return Ok(());
    };
    let link: Option<Link> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LINK} WHERE p.id = $1::uuid AND p.state <> 'merged'"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(link) = link else {
        return Ok(());
    };
    check(state, db, &link, Utc::now()).await?;
    if added {
        sqlx::query(
            "UPDATE session_pull_requests SET merge_applied_at = now(), merge_outcome = 'earlier'
              WHERE id = $1::uuid AND state = 'merged' AND merge_applied_at IS NULL",
        )
        .bind(id)
        .execute(db)
        .await?;
        Ok(())
    } else {
        settle_merged(db).await
    }
}

/// The owner took `session` up again: what had merged by now does not settle it.
pub(crate) async fn brought_back(db: &PgPool, session: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE session_pull_requests SET returned_at = now() WHERE session_id = $1::uuid")
        .bind(session)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether work of `session` is still going: it is not finished with.
pub(crate) async fn busy(db: &PgPool, session: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agents WHERE session_id = $1::uuid AND status = 'running')
             OR EXISTS (SELECT 1 FROM pipelines WHERE session_id = $1::uuid
                         AND status IN ('planning', 'running', 'awaiting_approval'))",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// A merge of link `p` that says nothing about the chat now: from before the
/// link, with ten minutes for an agent that creates and merges in one command
/// (one for the clocks otherwise), or from before the owner last wrote in the
/// chat or brought it back: a message a monitor, a schedule or a private
/// check-in sent is not theirs. One GitHub gives no time for counts as old.
const STALE: &str = "p.merged_at IS NULL
    OR p.merged_at < p.created_at
       - CASE p.source WHEN 'agent' THEN interval '10 minutes' ELSE interval '1 minute' END
    OR p.merged_at < p.returned_at
    OR EXISTS (SELECT 1 FROM messages m WHERE m.session_id = p.session_id
                AND m.role = 'user' AND m.created_at > p.merged_at
                AND coalesce(m.metadata->>'trigger', 'user') IN ('user', 'room', 'guest')
                AND coalesce(m.metadata->>'visibility', 'visible') <> 'internal'
                AND m.metadata->>'synthetic' IS NULL AND m.metadata->>'automated' IS NULL)";

/// A chat `s` that is still working or still needs its owner: it is not
/// finished with, whatever its pull request says.
const NEEDS_OWNER: &str = "s.status IN ('paused', 'failed')
    OR coalesce(s.metadata #> '{workPlan,current,steps}' @> '[{\"status\":\"blocked\"}]', false)
    OR EXISTS (SELECT 1 FROM agents a WHERE a.session_id = s.id AND a.status = 'running')
    OR coalesce((SELECT a.status = 'failed' FROM agents a
                  WHERE a.session_id = s.id AND a.parent_agent_id IS NULL
                    AND coalesce(a.metadata->>'companionBriefing', 'false') <> 'true'
                  ORDER BY a.created_at DESC, a.id DESC LIMIT 1), false)
    OR EXISTS (SELECT 1 FROM pipelines l WHERE l.session_id = s.id
                AND l.status IN ('planning', 'running', 'awaiting_approval', 'paused'))
    OR coalesce((SELECT l.status = 'failed' AND NOT EXISTS (
                        SELECT 1 FROM agents a WHERE a.session_id = s.id AND a.parent_agent_id IS NULL
                          AND a.status = 'completed'
                          AND coalesce(a.metadata->>'companionBriefing', 'false') <> 'true'
                          AND a.created_at > coalesce(l.completed_at, l.updated_at))
                   FROM pipelines l WHERE l.session_id = s.id
                  ORDER BY l.created_at DESC, l.id LIMIT 1), false)
    OR EXISTS (SELECT 1 FROM permission_requests r WHERE r.session_id = s.id
                AND r.status = 'pending' AND (r.expires_at IS NULL OR r.expires_at > now()))
    OR EXISTS (SELECT 1 FROM agent_approvals v WHERE v.session_id = s.id AND v.status = 'pending')";

/// A chat `s` with a merge to act on and no pull request still open.
const MERGE_DUE: &str = "s.id IN (SELECT session_id FROM session_pull_requests
                WHERE state = 'merged' AND merge_applied_at IS NULL)
    AND NOT EXISTS (SELECT 1 FROM session_pull_requests o
                     WHERE o.session_id = s.id AND o.state = 'open')";

/// Settle every session whose pull requests are done: one merged since it was
/// last looked at, and none open.
async fn settle_merged(db: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE session_pull_requests p SET merge_applied_at = now(), merge_outcome = 'earlier'
          WHERE p.state = 'merged' AND p.merge_applied_at IS NULL AND ({STALE})"
    )))
    .execute(db)
    .await?;
    // A kept chat stays, and one that is over has nothing left to settle.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE session_pull_requests p SET merge_applied_at = now(),
                merge_outcome = CASE WHEN s.pinned THEN 'kept' ELSE 'earlier' END
           FROM sessions s
          WHERE s.id = p.session_id AND p.state = 'merged' AND p.merge_applied_at IS NULL
            AND (s.pinned OR s.settled_at IS NOT NULL OR s.status = 'completed') AND {MERGE_DUE}"
    )))
    .execute(db)
    .await?;
    // Only those that can settle now: ones that must wait, for their owner or
    // for the open goal that supervises them, take no place in the pass.
    let ready = format!(
        "NOT s.pinned AND s.settled_at IS NULL AND s.status <> 'completed'
         AND {MERGE_DUE} AND {} AND NOT ({NEEDS_OWNER})",
        crate::cron::NOT_SUPERVISED
    );
    let done: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT s.id::text FROM sessions s WHERE {ready}
          ORDER BY (SELECT min(p.merged_at) FROM session_pull_requests p
                     WHERE p.session_id = s.id AND p.merge_applied_at IS NULL), s.id
          LIMIT 100"
    )))
    .fetch_all(db)
    .await?;
    for session in done {
        let mut tx = db.begin().await?;
        // Again, now that it is locked.
        let found: Option<i32> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT 1 FROM sessions s WHERE s.id = $1::uuid AND {ready} FOR UPDATE OF s"
        )))
        .bind(&session)
        .fetch_optional(&mut *tx)
        .await?;
        if found.is_none() {
            continue;
        }
        // As settling by hand: a snooze is over with it.
        sqlx::query(
            "UPDATE sessions SET settled_at = now(), snoozed_until = NULL WHERE id = $1::uuid",
        )
        .bind(&session)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE session_pull_requests SET merge_applied_at = now(), merge_outcome = 'settled'
              WHERE session_id = $1::uuid AND state = 'merged' AND merge_applied_at IS NULL",
        )
        .bind(&session)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tracing::info!(session, "Session settled: its pull request merged");
        // On their own task: a client that goes away cuts nothing short.
        actions::spawn(db, vec![session]);
    }
    Ok(())
}
