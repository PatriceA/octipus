//! What a settling session does besides, as the owner of its personal
//! workspace chose (off by default): stop the background commands it started,
//! and remove the worktrees Octipus made for its agents. Each thing done,
//! kept or failed is a `session_settle_log` row the owner can read.
//!
//! Nothing is removed that holds work found nowhere else
//! ([`octipus_agent::swarm::remove_if_nothing_lost`]), and nothing is stopped
//! that the session did not start ([`octipus_tools::session_processes`]).

use std::path::PathBuf;

use octipus_tools::session_processes::{self, StopOutcome};
use sqlx::PgPool;

const WORKTREES: &str = "clean_worktrees";
const PROCESSES: &str = "stop_processes";

async fn log(db: &PgPool, session: &str, action: &str, outcome: &str, detail: &str) {
    let written = sqlx::query(
        "INSERT INTO session_settle_log (session_id, action, outcome, detail, created_at)
         VALUES ($1::uuid, $2, $3, $4, clock_timestamp())",
    )
    .bind(session)
    .bind(action)
    .bind(outcome)
    .bind(detail)
    .execute(db)
    .await;
    if let Err(err) = written {
        tracing::warn!(%err, session, action, outcome, detail, "Settle action not logged");
    }
}

/// [`run`] on its own task: whoever settled does not wait, and a request that
/// is dropped does not stop a removal halfway.
pub(crate) fn spawn(db: &PgPool, sessions: Vec<String>) {
    let db = db.clone();
    tokio::spawn(async move {
        for session in sessions {
            run(&db, &session).await;
        }
    });
}

/// The settle actions of `session`, which just settled. A kept session has
/// none. Failures are logged; settling stands whatever happens here.
async fn run(db: &PgPool, session: &str) {
    if let Err(err) = try_run(db, session).await {
        tracing::warn!(%err, session, "Settle actions failed");
    }
}

async fn try_run(db: &PgPool, session: &str) -> Result<(), sqlx::Error> {
    // A session without a workspace is the default one's.
    let chosen: Option<(bool, bool)> = sqlx::query_as(
        "SELECT a.clean_worktrees, a.stop_processes FROM sessions s
           JOIN workspaces w ON w.kind = 'personal' AND (w.id = s.workspace_id
                OR (s.workspace_id IS NULL AND w.user_id = s.user_id AND w.is_default))
           JOIN workspace_settle_actions a ON a.workspace_id = w.id
          WHERE s.id = $1::uuid AND NOT s.pinned",
    )
    .bind(session)
    .fetch_optional(db)
    .await?;
    let Some((clean, stop)) = chosen else {
        return Ok(());
    };
    if !clean && !stop {
        return Ok(());
    }
    if super::busy(db, session).await? {
        for (on, action) in [(stop, PROCESSES), (clean, WORKTREES)] {
            if on {
                let why = "A run of this session was still going, so nothing was touched.";
                log(db, session, action, "skipped", why).await;
            }
        }
        return Ok(());
    }
    // First the commands: one may be running in a worktree.
    if stop {
        stop_processes(db, session).await;
    }
    if clean {
        clean_worktrees(db, session).await?;
    }
    Ok(())
}

async fn stop_processes(db: &PgPool, session: &str) {
    let id = session.to_owned();
    let stopped = match tokio::task::spawn_blocking(move || session_processes::stop(&id)).await {
        Ok(stopped) => stopped,
        Err(err) => {
            let why = format!("Stopping failed: {err}");
            log(db, session, PROCESSES, "failed", &why).await;
            return;
        }
    };
    if stopped.is_empty() {
        let none = "No background command this session started since Octipus last started was still running.";
        log(db, session, PROCESSES, "done", none).await;
    }
    for s in stopped {
        let (outcome, detail) = match s.outcome {
            StopOutcome::Stopped => (
                "done",
                format!("Stopped `{}` (process {}).", s.command, s.pid),
            ),
            StopOutcome::Remote => (
                "skipped",
                format!(
                    "`{}` runs on another machine over SSH. Stop it there.",
                    s.command
                ),
            ),
            StopOutcome::StillRunning => (
                "failed",
                format!("`{}` (process {}) did not stop.", s.command, s.pid),
            ),
        };
        log(db, session, PROCESSES, outcome, &detail).await;
    }
}

async fn clean_worktrees(db: &PgPool, session: &str) -> Result<(), sqlx::Error> {
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT result->'worktree'->>'worktreePath' FROM swarm_nodes
          WHERE root_session_id = $1::uuid AND result->'worktree'->>'worktreePath' IS NOT NULL
          ORDER BY 1",
    )
    .bind(session)
    .fetch_all(db)
    .await?;
    // What a merged pull request holds is on the remote, also once the
    // remote's branch is deleted.
    let pushed: Vec<String> = sqlx::query_scalar(
        "SELECT head_sha FROM session_pull_requests
          WHERE session_id = $1::uuid AND state = 'merged' AND head_sha IS NOT NULL",
    )
    .bind(session)
    .fetch_all(db)
    .await?;
    let root = octipus_agent::swarm::worktrees_root();
    let left: Vec<PathBuf> = paths
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    if left.is_empty() {
        let none = "No worktree of this session was left.";
        log(db, session, WORKTREES, "done", none).await;
    }
    for path in left {
        let (outcome, detail) =
            match octipus_agent::swarm::remove_if_nothing_lost(&path, &root, &pushed).await {
                Ok(()) => (
                    "done",
                    format!(
                        "Removed the worktree {}. Its branch is kept.",
                        path.display()
                    ),
                ),
                Err(why) => (
                    "skipped",
                    format!("Kept the worktree {}: {why}.", path.display()),
                ),
            };
        log(db, session, WORKTREES, outcome, &detail).await;
    }
    Ok(())
}
