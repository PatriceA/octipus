//! Detached children (`src/core/agent-worker/detached-child-manager.ts`,
//! `swarm-tool.ts` detach branch, `collect-tool.ts`, `steer-tool.ts`): a
//! parent starts a child in the background, keeps working, steers it and
//! collects its result later. Waiting in a collect is credited back to the
//! parent's active clock.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, watch};
// tokio's clock: the collect wait credited to the parent is measured on it.
use tokio::time::Instant;

use super::store::SwarmStore;
use super::{ChildKind, ChildResult, ChildStatus, LevelDefaults, SwarmNode};

const GUIDANCE_INTERRUPT: &str = "collect_children interrupted by new guidance; child is still running. Review guidance and decide whether to steer_child or handle it after collection.";

/// Delivers guidance to a running child's worker; `false` when it no longer
/// accepts any (a CLI child finishing its turn).
pub type SteerFn = Arc<dyn Fn(String) -> bool + Send + Sync>;

/// What the parent asked the child (`PendingChild` minus the promise).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingInfo {
    pub task_brief: String,
    pub topic: String,
    pub subtopic: Option<String>,
}

struct Pending {
    generation: u64,
    started: Instant,
    info: PendingInfo,
    agent_id: Option<String>,
    steer: Option<SteerFn>,
    result: watch::Receiver<Option<ChildResult>>,
}

/// A pending child as the parent sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSummary {
    pub child_id: String,
    pub agent_id: Option<String>,
    pub info: PendingInfo,
    pub settled: bool,
}

#[derive(Default)]
struct Inner {
    next: u64,
    pending: HashMap<String, Pending>,
    /// Generation of each id's newest registration.
    latest: HashMap<String, u64>,
    /// Children of the last `collect_all` — restorable when it settled them.
    last_collected: Vec<String>,
    /// Settled results of removed entries, kept for `redeliver_last`.
    collected: HashMap<String, (u64, Pending)>,
}

/// One parent's detached children. `has_guidance` reports queued user
/// guidance, which ends a collect wait early.
pub struct DetachedChildren {
    parent: Arc<SwarmNode>,
    inner: Mutex<Inner>,
    interrupt: Notify,
    /// An id was (re-)registered: collectors re-read their entry.
    regenerated: Notify,
    has_guidance: Box<dyn Fn() -> bool + Send + Sync>,
}

impl DetachedChildren {
    #[must_use]
    pub fn new(parent: Arc<SwarmNode>) -> Self {
        Self::with_guidance(parent, || false)
    }

    #[must_use]
    pub fn with_guidance(
        parent: Arc<SwarmNode>,
        has_guidance: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            parent,
            inner: Mutex::new(Inner::default()),
            interrupt: Notify::new(),
            regenerated: Notify::new(),
            has_guidance: Box::new(has_guidance),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The pending cap for a `max_pending_detached` setting: bounded by the
    /// parent's fan-out cap. 0 = no detach (the await path).
    #[must_use]
    pub fn cap(&self, max_pending_detached: u32) -> u32 {
        max_pending_detached.min(self.parent.budget().fan_out_cap)
    }

    /// `spawn_child` with `mode: "detach"`: refuse at the pending cap,
    /// otherwise run `spawn` (the routed spawn of this child, under the
    /// parent) in the background and return Node's pending reply. A panic in
    /// it settles as `tool_error`. The same id again replaces a stale entry
    /// (a resumed pipeline).
    ///
    /// # Errors
    /// Node's refusal text when `cap` children are already pending.
    pub fn detach<F>(
        &self,
        child_id: &str,
        info: PendingInfo,
        cap: u32,
        spawn: F,
    ) -> Result<String, String>
    where
        F: Future<Output = ChildResult> + Send + 'static,
    {
        let mut inner = self.lock();
        if inner.pending.len() >= cap as usize {
            return Err(format!(
                "spawn_child: already at max pending detached ({cap}). The limit counts children pending at once \
                 (running, or finished but not yet collected), not spawns per turn. \
                 Call collect_children to pick up results before spawning more."
            ));
        }
        let (tx, rx) = watch::channel(None);
        let task = tokio::spawn(spawn);
        let handle = child_id.to_owned();
        tokio::spawn(async move {
            let result = task.await.unwrap_or_else(|e| {
                tracing::error!(child_id = %handle, error = %e, "Detached spawn_child execution threw");
                ChildResult::new(
                    handle,
                    ChildKind::Subagent,
                    ChildStatus::ToolError,
                    None,
                    0,
                    Some("detached spawn threw".to_owned()),
                )
            });
            let _ = tx.send(Some(result));
        });
        inner.next += 1;
        let generation = inner.next;
        inner.collected.remove(child_id);
        inner.latest.insert(child_id.to_owned(), generation);
        inner.pending.insert(
            child_id.to_owned(),
            Pending {
                generation,
                started: Instant::now(),
                info,
                agent_id: None,
                steer: None,
                result: rx,
            },
        );
        drop(inner);
        // A collector waiting on this id re-reads it (`generationWaiters`).
        self.regenerated.notify_waiters();
        Ok(format!(
            "<ChildResult nodeId=\"{child_id}\" dispatchId=\"{child_id}\" status=\"pending\" mode=\"detach\">\n\
             <output>Subagent started in the background. Result is NOT yet available — call collect_children \
             (or let the framework auto-collect before your final answer) to retrieve it.</output>\n</ChildResult>"
        ))
    }

    /// `onWorkerStarted`: the child's current attempt runs as `agent_id` and
    /// takes guidance through `steer` (replaced when a retry starts).
    pub fn worker_started(&self, child_id: &str, agent_id: &str, steer: SteerFn) {
        if let Some(p) = self.lock().pending.get_mut(child_id) {
            p.agent_id = Some(agent_id.to_owned());
            p.steer = Some(steer);
        }
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.lock().pending.len()
    }

    /// `listPendingDetached`.
    #[must_use]
    pub fn list(&self) -> Vec<PendingSummary> {
        let mut v: Vec<_> = self
            .lock()
            .pending
            .iter()
            .map(|(id, p)| PendingSummary {
                child_id: id.clone(),
                agent_id: p.agent_id.clone(),
                info: p.info.clone(),
                settled: p.result.borrow().is_some(),
            })
            .collect();
        v.sort_by(|a, b| a.child_id.cmp(&b.child_id));
        v
    }

    /// Wake every collect wait (new user guidance); children keep running.
    pub fn interrupt_waits(&self) {
        self.interrupt.notify_waiters();
    }

    fn still_running(child_id: &str, started: Instant, notes: String) -> ChildResult {
        let mut r = ChildResult::new(
            child_id.to_owned(),
            ChildKind::Subagent,
            ChildStatus::Timeout,
            None,
            0,
            Some(notes),
        );
        r.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        r
    }

    /// `collect`: the child's result, waiting up to `timeout`. A wait that
    /// ends first (time, guidance) returns `timeout` with Node's note and
    /// leaves the child pending. `None` for an unknown id.
    pub async fn collect(&self, child_id: &str, timeout: Duration) -> Option<ChildResult> {
        let deadline = Instant::now() + timeout;
        loop {
            let (generation, started, mut rx) = {
                let inner = self.lock();
                let p = inner.pending.get(child_id)?;
                (p.generation, p.started, p.result.clone())
            };
            let interrupted = self.interrupt.notified();
            let regenerated = self.regenerated.notified();
            tokio::pin!(interrupted, regenerated);
            interrupted.as_mut().enable();
            regenerated.as_mut().enable();
            let outcome = if (self.has_guidance)() {
                Err(GUIDANCE_INTERRUPT.to_owned())
            } else {
                tokio::select! {
                    biased;
                    r = rx.wait_for(Option::is_some) => Ok(r.ok().and_then(|r| (*r).clone())),
                    () = &mut interrupted => Err(GUIDANCE_INTERRUPT.to_owned()),
                    () = &mut regenerated => continue,
                    () = tokio::time::sleep_until(deadline) => Err(format!(
                        "collect_children timeout after {}ms",
                        timeout.as_millis()
                    )),
                }
            };
            let mut inner = self.lock();
            let current = inner.pending.get(child_id).map(|p| p.generation);
            if current != Some(generation) {
                // Re-registered while we waited: wait for the new run.
                drop(inner);
                current?;
                continue;
            }
            return Some(match outcome {
                Ok(Some(result)) => {
                    if let Some(p) = inner.pending.remove(child_id) {
                        inner.collected.insert(child_id.to_owned(), (generation, p));
                    }
                    result
                }
                // The sender vanished without a result: cannot happen (the
                // relay always sends), kept pending like a timeout.
                Ok(None) => Self::still_running(child_id, started, "detached spawn threw".into()),
                Err(notes) => Self::still_running(child_id, started, notes),
            });
        }
    }

    /// `collectAll`: every pending child, concurrently. Pause the parent's
    /// clock during the wait, including when the collection future is dropped.
    /// A dropped collection never delivered its results: the children it had
    /// already settled go back to pending.
    pub async fn collect_all(&self, timeout: Duration) -> Vec<ChildResult> {
        let ids: Vec<(String, u64)> = {
            let mut inner = self.lock();
            let mut ids: Vec<_> = inner
                .pending
                .iter()
                .map(|(k, p)| (k.clone(), p.generation))
                .collect();
            ids.sort();
            // `redeliver_last` restores only the ones settled and not since
            // re-registered, so the whole batch is the restorable set.
            inner.last_collected = ids.iter().map(|(id, _)| id.clone()).collect();
            ids
        };
        if ids.is_empty() {
            return Vec::new();
        }
        let _pause = self.parent.clock().pause();
        let mut undelivered = Undelivered(Some(self));
        let results =
            futures_util::future::join_all(ids.iter().map(|(id, _)| self.collect(id, timeout)))
                .await;
        undelivered.0 = None;
        results.into_iter().flatten().collect()
    }

    /// `redeliverLast`: the last `collect_all`'s answer never reached the
    /// caller; put its settled children back. Returns how many.
    pub fn redeliver_last(&self) -> usize {
        let mut inner = self.lock();
        let restore = std::mem::take(&mut inner.last_collected);
        let mut n = 0;
        for id in restore {
            // The generation the batch actually collected (a replacement
            // registered mid-wait included), unless re-registered since.
            let newest =
                inner.collected.get(&id).map(|(g, _)| *g) == inner.latest.get(&id).copied();
            if inner.pending.contains_key(&id) || !newest {
                continue;
            }
            if let Some((_, p)) = inner.collected.remove(&id) {
                inner.pending.insert(id, p);
                n += 1;
            }
        }
        n
    }

    /// `cancelAll` (parent failing or aborting): forget every pending child.
    /// The children stop through the parent's cancellation.
    pub fn cancel_all(&self, reason: &str) {
        let mut inner = self.lock();
        if inner.pending.is_empty() {
            return;
        }
        tracing::warn!(parent = %self.parent.id, pending = inner.pending.len(), %reason, "Cancelling pending detached children (parent worker terminating)");
        inner.pending.clear();
    }

    /// `computeAutoCollectTimeoutMs`: up to the child's wall plus 5 s, never
    /// past the parent's own (`worker_timeout`, zero = none), at least 10 s.
    #[must_use]
    pub fn auto_collect_timeout(levels: &LevelDefaults, worker_timeout: Duration) -> Duration {
        let child_wall = levels.agent.wall;
        let wall = if worker_timeout.is_zero() {
            child_wall
        } else {
            worker_timeout
        };
        (child_wall + Duration::from_secs(5))
            .min(wall)
            .max(Duration::from_secs(10))
    }

    /// The `collect_children` tool: wait for every pending child (an explicit
    /// `timeout_ms` is floored at 15 s, capped at 10 min and at the parent's
    /// remaining wall), mark the settled ones collected, format them.
    pub async fn collect_children(
        &self,
        store: Option<&dyn SwarmStore>,
        levels: &LevelDefaults,
        timeout_ms: Option<f64>,
    ) -> String {
        if self.count() == 0 {
            return "collect_children: no detached children pending. Nothing to collect."
                .to_owned();
        }
        let b = self.parent.budget();
        let remaining = b.wall_cap.saturating_sub(b.started_at.elapsed());
        let target = levels.agent.wall + Duration::from_secs(5);
        let floor = Duration::from_secs(15);
        let timeout = match timeout_ms.filter(|t| t.is_finite()) {
            Some(t) => {
                // Clamped to [15 s, 600 s] first, so the cast is in range.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let explicit = Duration::from_millis(t.clamp(15_000.0, 600_000.0) as u64);
                if remaining.is_zero() {
                    explicit
                } else {
                    explicit.min(remaining)
                }
            }
            None => (if remaining.is_zero() {
                target
            } else {
                remaining.min(target)
            })
            .max(floor),
        };
        // Until the formatted answer is returned, a drop (here: mid
        // `mark_collected`) puts the settled children back.
        let mut undelivered = Undelivered(Some(self));
        let results = self.collect_all(timeout).await;
        if let Some(store) = store {
            for r in results.iter().filter(|r| r.status != ChildStatus::Timeout) {
                // Best effort: the reaper is the safety net.
                if let Err(err) = store.mark_collected(&r.node_id).await {
                    tracing::debug!(%err, node_id = %r.node_id, "markCollected failed");
                }
            }
        }
        undelivered.0 = None;
        format_collected_results(&results)
    }

    /// The `steer_child` tool: queue guidance for one of this parent's
    /// running detached children.
    pub fn steer(&self, child_id: &str, message: &str) -> String {
        let refuse = |reason: &str| {
            tracing::warn!(agent_id = %self.parent.id, %child_id, %reason, "Child steering refused");
            format!("steer_child: {reason}")
        };
        if message.trim().is_empty() {
            return refuse("a pending childId and nonempty message are required.");
        }
        let (agent, steer, settled) = {
            let inner = self.lock();
            let Some(p) = inner.pending.get(child_id) else {
                return refuse(
                    "this child is not pending under you. Collect its result and handle the change yourself or delegate a follow-up.",
                );
            };
            (
                p.agent_id.clone(),
                p.steer.clone(),
                p.result.borrow().is_some(),
            )
        };
        let (Some(_), Some(steer)) = (agent, steer) else {
            return refuse(
                "this child has not started running yet. Try again shortly, or handle the change after collecting its result.",
            );
        };
        if settled || self.parent.is_cancelled() {
            return refuse(
                "child is no longer running or unavailable. Collect its result and decide on a follow-up.",
            );
        }
        if !steer(message.to_owned()) {
            return refuse(
                "child is finishing and no longer accepts guidance. This call did not deliver it. Collect its result and handle the change yourself or delegate a follow-up.",
            );
        }
        "Guidance queued for the selected child. Delivery occurs at its next supported input boundary; this is not confirmation that it has applied the change.".to_owned()
    }
}

/// Restores a dropped `collect_all`'s settled children (see there).
struct Undelivered<'a>(Option<&'a DetachedChildren>);

impl Drop for Undelivered<'_> {
    fn drop(&mut self) {
        if let Some(d) = self.0 {
            d.redeliver_last();
        }
    }
}

fn is_collect_wait(notes: Option<&str>, what: &str) -> bool {
    notes.is_some_and(|n| {
        n.to_ascii_lowercase()
            .contains(&format!("collect_children {what}"))
    })
}

/// `formatCollectedResults` (without the attempt trail and user-request
/// blocks, which arrive with their owners).
#[must_use]
pub fn format_collected_results(results: &[ChildResult]) -> String {
    if results.is_empty() {
        return "<CollectChildren count=\"0\" />".to_owned();
    }
    let lines: Vec<String> = results
        .iter()
        .map(|r| {
            let notes = r.notes.as_deref();
            let still_running = r.status == ChildStatus::Timeout
                && ["timeout", "interrupted", "paused"]
                    .iter()
                    .any(|w| is_collect_wait(notes, w));
            let status = if still_running { "running" } else { r.status.as_str() };
            let notes_block = if is_collect_wait(notes, "interrupted") && still_running {
                "\n  <notes>STILL RUNNING — collection was interrupted by new user guidance. The child was not cancelled or automatically steered. Review the guidance; use steer_child only if this child needs to change course, or handle the change after collecting its result.</notes>".to_owned()
            } else if is_collect_wait(notes, "paused") && still_running {
                "\n  <notes>STILL RUNNING — collection returned early because another child is waiting on the user. This one was NOT cancelled and is still working. Call collect_children again to keep waiting for it.</notes>".to_owned()
            } else if still_running {
                "\n  <notes>STILL RUNNING — did not finish within the wait window; it was NOT cancelled and is still working. Do NOT spawn a retry or duplicate child. Call collect_children again to keep waiting for it.</notes>".to_owned()
            } else {
                notes.map(|n| format!("\n  <notes>{n}</notes>")).unwrap_or_default()
            };
            let scorers = match &r.scorer_outcome {
                Some(o) if !o.passed => format!(
                    "\n  <scorers passed=\"false\">{}</scorers>",
                    o.failures
                        .iter()
                        .map(|f| format!("{}: {}", f.scorer, f.reason))
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
                _ => String::new(),
            };
            format!(
                "<ChildResult nodeId=\"{}\" status=\"{status}\" tokens=\"{}\" durationMs=\"{}\">{}\n  <output>{}</output>{notes_block}{scorers}\n</ChildResult>",
                r.node_id,
                r.used_tokens,
                r.duration_ms,
                r.receipt.as_ref().map(super::SwarmReceipt::block).unwrap_or_default(),
                r.output.as_deref().unwrap_or("null"),
            )
        })
        .collect();
    format!(
        "<CollectChildren count=\"{}\">\n{}\n</CollectChildren>",
        results.len(),
        lines.join("\n")
    )
}
