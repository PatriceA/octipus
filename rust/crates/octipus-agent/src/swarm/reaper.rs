//! The swarm orphan reaper (`src/core/swarm/orphan-reaper.ts`): cancel
//! `running` nodes nobody is running any more and stop their workers. Runs at
//! boot and on an interval; idempotent.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::store::SwarmStore;
use super::worktree::{
    StaleWorktreeResult, WorktreeSweep, has_lane_worktrees, is_lane_worktree_id,
    reap_stale_worktrees,
};

/// A non-blocked worker silent this long is wedged (`WEDGE_INACTIVITY_MS`).
pub const WEDGE_INACTIVITY: Duration = Duration::from_mins(30);
/// How often the periodic loop runs (`DEFAULT_CHECK_INTERVAL_MS`); not the
/// staleness threshold.
pub const CHECK_INTERVAL: Duration = Duration::from_mins(2);

/// An in-process worker's heartbeat (`getActivity()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activity {
    pub last_activity: Instant,
    /// Set while blocked on a tool, model call, approval or children.
    pub blocked_since: Option<Instant>,
}

/// The worker registry the reaper consults and stops through
/// (`AgentManager`; node id = agent id).
pub trait Workers: Send + Sync {
    /// `None`: not in this process (a crash leftover). A worker that reports
    /// no activity should answer "active now".
    fn activity(&self, id: &str) -> Option<Activity>;
    /// `stop(id, { cascade: true })`; a no-op for an unknown id.
    fn stop(&self, id: &str);
}

/// `ReapResult`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReapResult {
    /// Age-based rows flipped to `cancelled` (`orphaned_stale`).
    pub reaped: usize,
    pub uncollected_detached: usize,
    /// The worktree pass, when it ran.
    pub stale_worktrees: Option<StaleWorktreeResult>,
}

/// `reapOrphanedSwarmNodes`: one pass. Errors are logged, never returned —
/// a reaper must not take the server down. `worktrees: None` skips the
/// worktree pass (Node's `worktrees: false`).
pub async fn reap_orphaned_swarm_nodes(
    store: &dyn SwarmStore,
    workers: &dyn Workers,
    older_than: Duration,
    worktrees: Option<&WorktreeSweep>,
) -> ReapResult {
    let mut result = ReapResult::default();
    let mut orphans: Vec<String> = Vec::new();

    // Age pass, liveness-gated: a blocked or recently active worker is alive.
    match store.find_running_older_than(older_than).await {
        Ok(candidates) => {
            let inactivity = older_than.max(WEDGE_INACTIVITY);
            let stale: Vec<String> = candidates
                .iter()
                .filter(|id| match workers.activity(id) {
                    None => true,
                    Some(a) => a.blocked_since.is_none() && a.last_activity.elapsed() > inactivity,
                })
                .cloned()
                .collect();
            if stale.is_empty() {
                tracing::debug!(
                    candidates = candidates.len(),
                    "Swarm orphan reaper — no wedged nodes (all candidates alive or blocked)"
                );
            } else {
                match store.cancel_nodes(&stale, "orphaned_stale").await {
                    Ok(()) => {
                        result.reaped = stale.len();
                        tracing::warn!(
                            reaped = stale.len(),
                            candidates = candidates.len(),
                            "Swarm orphan reaper — cancelled wedged/zombie nodes (healthy ones left running)"
                        );
                        orphans.extend(stale);
                    }
                    Err(err) => {
                        tracing::error!(%err, "Swarm orphan reaper age-based pass failed — continuing");
                    }
                }
            }
        }
        Err(err) => {
            tracing::error!(%err, "Swarm orphan reaper age-based pass failed — continuing");
        }
    }

    // Detached children whose parent finished without collecting them.
    match store.reap_uncollected_detached().await {
        Ok(rows) => {
            result.uncollected_detached = rows.len();
            if !rows.is_empty() {
                tracing::warn!(
                    uncollected_detached = rows.len(),
                    "Swarm orphan reaper — cancelled detached subagents whose parent forgot to collect"
                );
            }
            orphans.extend(rows.into_iter().map(|(id, _)| id));
        }
        Err(err) => {
            tracing::error!(%err, "Swarm orphan reaper uncollected-detached pass failed");
        }
    }

    // Relabelling alone would leave a live orphan burning budget.
    orphans.sort();
    orphans.dedup();
    for id in &orphans {
        workers.stop(id);
    }
    if !orphans.is_empty() {
        tracing::warn!(
            stopped = orphans.len(),
            "Orphan reaper — stopped orphaned workers"
        );
    }

    // Worktrees left by children that are gone. Only with
    // `swarm.worktreeIsolation` on: an install that never opted in must not
    // have git run against its projects by a timer. Pipeline-lane leftovers
    // (`lane-*`) are swept whatever the flag says — and only theirs.
    if let Some(sweep) = worktrees {
        let lanes = !sweep.isolation && has_lane_worktrees(&sweep.root);
        if sweep.isolation || lanes {
            let only = lanes.then_some(is_lane_worktree_id as fn(&str) -> bool);
            result.stale_worktrees =
                Some(reap_stale_worktrees(&sweep.root, sweep.min_age, only).await);
        }
    }
    result
}

/// The swarm half of Node's boot: `gateway.start()` runs the awaited first
/// reaper pass, then `index.ts` runs the ledger resume
/// (`reconcileAllIncomplete`) with the same age threshold. The reaper does the
/// node-table cleanup first; the reconcile only adds the replayable history.
/// Returns the periodic reaper task and the reconcile's `(roots, reconciled)`.
///
/// Call only from the process whose `workers` registry runs the swarm's
/// agents. Node's gateway reaps at start whatever `OCTIPUS_BACKGROUND_WORKERS`
/// says, and a registry that does not hold Node's agents reports every live
/// Node child as a zombie, so this must not run beside a Node gateway.
pub async fn start_at_boot<S, W, F, Fut>(
    store: Arc<S>,
    workers: Arc<W>,
    settings: F,
    every: Duration,
    now_ms: i64,
) -> (tokio::task::JoinHandle<()>, (usize, usize))
where
    S: SwarmStore + 'static,
    W: Workers + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = (Duration, Option<WorktreeSweep>)> + Send,
{
    let (older_than, _) = settings().await;
    let task = start_periodic(Arc::clone(&store), workers, settings, every).await;
    // A boot dropped mid-reconcile must not leave the detached loop reaping.
    let mut guard = AbortOnDrop(Some(task.abort_handle()));
    let resumed = super::ledger::SwarmLedger::new(&*store, older_than)
        .reconcile_all_incomplete(now_ms)
        .await;
    guard.0 = None;
    if resumed.1 > 0 {
        tracing::warn!(
            roots = resumed.0,
            reconciled = resumed.1,
            "Swarm ledger resume reconciled in-flight nodes"
        );
    }
    (task, resumed)
}

/// Aborts the periodic reaper unless the boot that started it completes.
struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

/// `startPeriodicOrphanReaper`: one pass now (awaited, so the boot reconcile
/// runs after it), then every `every`, re-reading the threshold and the
/// worktree sweep (`swarm.worktreeIsolation`) each tick. Abort the returned
/// task on shutdown.
pub async fn start_periodic<S, W, F, Fut>(
    store: Arc<S>,
    workers: Arc<W>,
    settings: F,
    every: Duration,
) -> tokio::task::JoinHandle<()>
where
    S: SwarmStore + 'static,
    W: Workers + 'static,
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = (Duration, Option<WorktreeSweep>)> + Send,
{
    let (older_than, sweep) = settings().await;
    reap_orphaned_swarm_nodes(&*store, &*workers, older_than, sweep.as_ref()).await;
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.tick().await; // the first tick is immediate; the pass above was it
        loop {
            tick.tick().await;
            let (older_than, sweep) = settings().await;
            reap_orphaned_swarm_nodes(&*store, &*workers, older_than, sweep.as_ref()).await;
        }
    })
}
