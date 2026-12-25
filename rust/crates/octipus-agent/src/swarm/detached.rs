//! Detached children (`src/core/agent-worker/detached-child-manager.ts`,
//! `swarm-tool.ts` detach branch, `collect-tool.ts`, `steer-tool.ts`): a
//! parent starts a child in the background, keeps working, steers it and
//! collects its result later. Waiting in a collect is credited back to the
//! parent's active clock. A child's approval or question to the user ends a
//! `collect_children` wait early, or reaches a parent busy elsewhere as one
//! notice.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{Notify, watch};
use tokio::task::AbortHandle;
// tokio's clock: the collect wait credited to the parent is measured on it.
use tokio::time::Instant;

use super::call_graph::js_space;
use super::store::SwarmStore;
use super::{ChildKind, ChildResult, ChildStatus, LevelDefaults, SwarmNode};
use crate::text::{js_len, js_slice};

const GUIDANCE_INTERRUPT: &str = "collect_children interrupted by new guidance; child is still running. Review guidance and decide whether to steer_child or handle it after collection.";
/// A cancelled child records its own end; one that has not by then is dropped.
const CANCEL_GRACE: Duration = Duration::from_secs(30);
const USER_REQUEST_PAUSE: &str =
    "collect_children paused: a child is waiting on the user; this one is still running.";

/// The tool id a CLI worker's question to the user is approved under
/// (`src/shared/cli-questions.ts`).
pub const CLI_QUESTION_TOOL: &str = "cli-native:AskUserQuestion";

/// `ChildUserRequest.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserRequestKind {
    Approval,
    Question,
}

impl UserRequestKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::Question => "question",
        }
    }
}

/// A child's open request to the user, as the parent sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildUserRequest {
    pub id: String,
    pub kind: UserRequestKind,
    /// One short line: the tool and its main argument, or the question.
    pub summary: String,
}

/// An approval or CLI question opened under some agent id (the permission
/// manager's `onRequest` event).
#[derive(Debug, Clone, PartialEq)]
pub struct ChildRequestOpened {
    pub request_id: String,
    pub agent_id: String,
    pub tool_id: String,
    pub tool_name: String,
    pub args: Value,
}

/// `isDescendant(agentId, ancestorId)` of [`RequestHooks`].
pub type DescendantFn = Box<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// What [`DetachedChildren`] needs from the runtime to attribute and
/// describe a child's request (`DetachedChildManagerOptions`). The runtime
/// that owns the permission manager forwards its opened and resolved
/// events to [`DetachedChildren::request_opened`] and
/// [`DetachedChildren::request_resolved`]. Both hooks run under the
/// manager's lock and must not call back into it.
pub struct RequestHooks {
    /// Whether the first agent was spawned, at any depth, under the second:
    /// a grandchild's request blocks the child waiting on it.
    pub is_descendant: DescendantFn,
    /// `redactedCommand` for a `command` argument.
    pub redact_command: Box<dyn Fn(&str) -> String + Send + Sync>,
}

impl Default for RequestHooks {
    /// No spawn tree; a command is withheld rather than shown unredacted.
    fn default() -> Self {
        Self {
            is_descendant: Box::new(|_, _| false),
            redact_command: Box::new(|_| "[REDACTED]".to_owned()),
        }
    }
}

/// The argument worth naming (`SUMMARY_ARGS`, in Node's key order). Any
/// other argument is left out: it can carry payloads and secrets.
const SUMMARY_ARGS: [&str; 5] = ["command", "file_path", "path", "url", "query"];

/// JS `s.replace(/\s+/g, ' ').trim()`.
fn collapse_js_space(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_space = false;
    for c in s.chars() {
        if js_space(c) {
            in_space = true;
        } else {
            if in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = false;
            out.push(c);
        }
    }
    out
}

/// `describeUserRequest`: one line for the parent, the question or the tool
/// and its main argument, at most 160 UTF-16 units (never half a surrogate
/// pair, where Node may keep one).
#[must_use]
pub fn describe_user_request(
    request: &ChildRequestOpened,
    via_descendant: bool,
    redact_command: &dyn Fn(&str) -> String,
) -> ChildUserRequest {
    let is_question = request.tool_id == CLI_QUESTION_TOOL;
    let text = if is_question {
        let questions = request.args.get("questions");
        let first = questions
            .and_then(|q| q.get(0).or_else(|| q.get("0")))
            .and_then(|q| q.get("question"))
            .and_then(Value::as_str);
        first.unwrap_or("a question").to_owned()
    } else {
        let main_arg = SUMMARY_ARGS
            .iter()
            .find_map(|&k| request.args.get(k)?.as_str().map(|v| (k, v)))
            .map_or_else(String::new, |(k, v)| match k {
                "command" => redact_command(v),
                // Origin and path only: a query string or userinfo can carry a token.
                "url" => url::Url::parse(v)
                    .map(|u| format!("{}{}", u.origin().ascii_serialization(), u.path()))
                    .unwrap_or_default(),
                _ => v.to_owned(),
            });
        if main_arg.is_empty() {
            request.tool_name.clone()
        } else {
            format!("{}: {main_arg}", request.tool_name)
        }
    };
    let prefix = if via_descendant {
        "from one of its own subagents: "
    } else {
        ""
    };
    let line = collapse_js_space(&format!("{prefix}{text}"));
    let summary = if js_len(&line) > 160 {
        format!("{}…", js_slice(&line, 0, 159))
    } else {
        line
    };
    ChildUserRequest {
        id: request.request_id.clone(),
        kind: if is_question {
            UserRequestKind::Question
        } else {
            UserRequestKind::Approval
        },
        summary,
    }
}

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
    task: AbortHandle,
    result: watch::Receiver<Option<ChildResult>>,
    /// Requests to the user the child's current attempt has open.
    user_requests: Vec<ChildUserRequest>,
}

/// A pending child as the parent sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSummary {
    pub child_id: String,
    pub agent_id: Option<String>,
    pub info: PendingInfo,
    pub settled: bool,
    pub running_ms: u64,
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
    /// Undelivered child-waiting notices by request id, in opening order.
    /// Not steering: a notice must not wake a collect as new guidance.
    notices: Vec<(String, String)>,
    /// Collect waits in progress, and those a child's request ends.
    waiting: usize,
    request_waiting: usize,
    /// Bumped when a request ends the request waits (none missed between
    /// a wait's loop turns).
    request_epoch: u64,
}

impl Inner {
    /// Nothing pending: Node unsubscribes and drops undelivered notices.
    fn forget_if_idle(&mut self) {
        if self.pending.is_empty() {
            self.notices.clear();
        }
    }
}

/// One parent's detached children. `has_guidance` reports queued user
/// guidance, which ends a collect wait early.
pub struct DetachedChildren {
    parent: Arc<SwarmNode>,
    inner: Mutex<Inner>,
    interrupt: Notify,
    /// An id was (re-)registered: collectors re-read their entry.
    regenerated: Notify,
    /// A child opened a request to the user while request waits ran.
    requested: Notify,
    has_guidance: Box<dyn Fn() -> bool + Send + Sync>,
    hooks: RequestHooks,
    /// For [`Self::collect_before_answer`].
    finalize: Option<(LevelDefaults, Arc<dyn SwarmStore>)>,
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
            requested: Notify::new(),
            has_guidance: Box::new(has_guidance),
            hooks: RequestHooks::default(),
            finalize: None,
        }
    }

    /// Let the parent's run collect what is pending when it answers, waiting
    /// by `levels` and marking the results in `store`.
    #[must_use]
    pub fn with_finalize(mut self, levels: LevelDefaults, store: Arc<dyn SwarmStore>) -> Self {
        self.finalize = Some((levels, store));
        self
    }

    /// Attribute and describe children's requests with the runtime's spawn
    /// tree and command redaction.
    #[must_use]
    pub fn with_request_hooks(mut self, hooks: RequestHooks) -> Self {
        self.hooks = hooks;
        self
    }

    /// `takeNotices`: undelivered child-waiting notices, removed as they
    /// are returned. The worker adds them where it delivers other context.
    pub fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().notices)
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    /// `childRequestOpened`: a child (or one of its own subagents) opened an
    /// approval or CLI question. A `collect_children` wait returns at once
    /// with the child marked waiting; a parent doing other work gets one
    /// notice; an auto-collect (no request wake) is left alone. A child that
    /// has not started a worker yet is not matched.
    pub fn request_opened(&self, request: &ChildRequestOpened) {
        let mut inner = self.lock();
        let mut children: Vec<(u64, &String, &String)> = inner
            .pending
            .iter()
            .filter_map(|(id, p)| Some((p.generation, id, p.agent_id.as_ref()?)))
            .collect();
        // Node walks its pending map in registration order.
        children.sort();
        let direct = children.iter().find(|(_, _, a)| **a == request.agent_id);
        let via_descendant = direct.is_none();
        let Some(child_id) = direct
            .or_else(|| {
                children
                    .iter()
                    .find(|(_, _, a)| (self.hooks.is_descendant)(&request.agent_id, a))
            })
            .map(|(_, id, _)| (*id).clone())
        else {
            return;
        };
        let user_request =
            describe_user_request(request, via_descendant, &*self.hooks.redact_command);
        if let Some(p) = inner.pending.get_mut(&child_id) {
            p.user_requests.push(user_request.clone());
        }
        if inner.request_waiting > 0 {
            inner.request_epoch += 1;
            drop(inner);
            self.requested.notify_waiters();
            return;
        }
        if inner.waiting > 0 {
            return;
        }
        let text = format!(
            "Subagent {child_id} is waiting on the user ({} {}: {}). \
             The user is being asked in this session; the child was not cancelled and continues once they answer. \
             You cannot answer it for them. Carry on with other work; collect_children will wait for the child.",
            user_request.kind.as_str(),
            user_request.id,
            user_request.summary
        );
        // `Map.set`: the same id again keeps its place.
        if let Some(slot) = inner
            .notices
            .iter_mut()
            .find(|(id, _)| *id == user_request.id)
        {
            slot.1 = text;
        } else {
            inner.notices.push((user_request.id, text));
        }
    }

    /// `childRequestResolved`: answered, expired or its child stopped. An
    /// undelivered notice goes with it.
    pub fn request_resolved(&self, request_id: &str) {
        let mut inner = self.lock();
        inner.notices.retain(|(id, _)| id != request_id);
        for p in inner.pending.values_mut() {
            p.user_requests.retain(|r| r.id != request_id);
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
        // The child's `agent.child` span stays under the tool call that
        // spawned it.
        let task = tokio::spawn(tracing::Instrument::in_current_span(spawn));
        let abort = task.abort_handle();
        let handle = child_id.to_owned();
        tokio::spawn(async move {
            let result = task.await.unwrap_or_else(|e| {
                if e.is_panic() {
                    tracing::error!(child_id = %handle, error = %e, "Detached spawn_child execution threw");
                }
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
                task: abort,
                result: rx,
                user_requests: Vec::new(),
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
                running_ms: running_ms(p.started),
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
        r.duration_ms = running_ms(started);
        r
    }

    /// `collect`: the child's result, waiting up to `timeout`. A wait that
    /// ends first (time, guidance) returns `timeout` with Node's note and
    /// leaves the child pending. `None` for an unknown id.
    pub async fn collect(&self, child_id: &str, timeout: Duration) -> Option<ChildResult> {
        self.collect_with(child_id, timeout, false).await
    }

    /// [`Self::collect`]; with `wake_on_user_request` (the `collect_children`
    /// tool) a child opening a request to the user also ends the wait, and
    /// an unsettled result carries the child's open requests.
    pub async fn collect_with(
        &self,
        child_id: &str,
        timeout: Duration,
        wake_on_user_request: bool,
    ) -> Option<ChildResult> {
        let wait = WaitGuard::enter(self, wake_on_user_request);
        self.wait_for(child_id, timeout, &wait).await
    }

    /// One child's wait under `wait`, which a batch shares: a request opened
    /// after the batch began ends every child's wait, also those not yet
    /// polled when it was opened.
    async fn wait_for(
        &self,
        child_id: &str,
        timeout: Duration,
        wait: &WaitGuard<'_>,
    ) -> Option<ChildResult> {
        let wake_on_user_request = wait.wake;
        let deadline = Instant::now() + timeout;
        loop {
            let (generation, started, mut rx) = {
                let inner = self.lock();
                let p = inner.pending.get(child_id)?;
                (p.generation, p.started, p.result.clone())
            };
            let interrupted = self.interrupt.notified();
            let regenerated = self.regenerated.notified();
            let requested = self.requested.notified();
            tokio::pin!(interrupted, regenerated, requested);
            interrupted.as_mut().enable();
            regenerated.as_mut().enable();
            requested.as_mut().enable();
            // Read after enabling: a request opened since the wait began
            // either moved the epoch already or will notify `requested`.
            let request_seen = wake_on_user_request && self.lock().request_epoch != wait.epoch;
            let outcome = if (self.has_guidance)() {
                Err(GUIDANCE_INTERRUPT.to_owned())
            } else {
                tokio::select! {
                    biased;
                    r = rx.wait_for(Option::is_some) => Ok(r.ok().and_then(|r| (*r).clone())),
                    () = &mut interrupted => Err(GUIDANCE_INTERRUPT.to_owned()),
                    () = std::future::ready(()), if request_seen => Err(USER_REQUEST_PAUSE.to_owned()),
                    () = &mut requested, if wake_on_user_request => Err(USER_REQUEST_PAUSE.to_owned()),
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
                    inner.forget_if_idle();
                    result
                }
                // The sender vanished without a result: cannot happen (the
                // relay always sends), kept pending like a timeout.
                Ok(None) => Self::still_running(child_id, started, "detached spawn threw".into()),
                Err(notes) => {
                    let mut r = Self::still_running(child_id, started, notes);
                    // Only for the explicit tool: its text tells the parent to
                    // collect again later; the finalize auto-collect (after
                    // which a CLI parent cancels what is pending) must not.
                    if wake_on_user_request {
                        r.user_requests = inner
                            .pending
                            .get(child_id)
                            .map(|p| p.user_requests.clone())
                            .unwrap_or_default();
                    }
                    r
                }
            });
        }
    }

    /// `collectAll`: every pending child, concurrently. Pause the parent's
    /// clock during the wait, including when the collection future is dropped.
    /// A dropped collection never delivered its results: the children it had
    /// already settled go back to pending.
    pub async fn collect_all(&self, timeout: Duration) -> Vec<ChildResult> {
        self.collect_all_with(timeout, false).await
    }

    /// [`Self::collect_all`] with [`Self::collect_with`]'s request wake.
    pub async fn collect_all_with(
        &self,
        timeout: Duration,
        wake_on_user_request: bool,
    ) -> Vec<ChildResult> {
        // Before the snapshot: from here a request wakes the batch, never a
        // notice, and the shared epoch covers waits not yet polled.
        let wait = WaitGuard::enter(self, wake_on_user_request);
        let ids: Vec<(String, u64)> = {
            let mut inner = self.lock();
            let mut ids: Vec<_> = inner
                .pending
                .iter()
                .map(|(k, p)| (k.clone(), p.generation))
                .collect();
            // Node's Map iterates in registration order; generations count it.
            ids.sort_by_key(|(_, generation)| *generation);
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
        let results = futures_util::future::join_all(
            ids.iter().map(|(id, _)| self.wait_for(id, timeout, &wait)),
        )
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

    /// `cancelAll` (the parent ends): stop and forget every pending child.
    pub fn cancel_all(&self, reason: &str) {
        let mut inner = self.lock();
        if inner.pending.is_empty() {
            return;
        }
        tracing::warn!(parent = %self.parent.id, pending = inner.pending.len(), %reason, "Cancelling pending detached children (parent worker terminating)");
        let pending: Vec<Pending> = inner.pending.drain().map(|(_, p)| p).collect();
        inner.forget_if_idle();
        drop(inner);
        self.parent.cancel_children();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        for mut p in pending {
            rt.spawn(async move {
                let ended = p.result.wait_for(Option::is_some);
                if tokio::time::timeout(CANCEL_GRACE, ended).await.is_err() {
                    p.task.abort();
                }
            });
        }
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

    /// How long the parent's run waits for its children before it answers.
    pub fn finalize_timeout(&self) -> Duration {
        let levels = self.finalize.as_ref().map(|(levels, _)| *levels);
        Self::auto_collect_timeout(&levels.unwrap_or_default(), self.parent.budget().wall_cap)
    }

    /// What a parent that answers without `collect_children` still gets: the
    /// results of its pending children, marked collected.
    pub async fn collect_before_answer(&self) -> Vec<ChildResult> {
        let mut undelivered = Undelivered(Some(self));
        let results = self.collect_all(self.finalize_timeout()).await;
        if let Some((_, store)) = &self.finalize {
            mark_collected(store.as_ref(), &results).await;
        }
        undelivered.0 = None;
        results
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
        // A child opening an approval or question ends the wait, so the
        // parent learns it is blocked on the user (auto-collect does not).
        let results = self.collect_all_with(timeout, true).await;
        if let Some(store) = store {
            mark_collected(store, &results).await;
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

fn running_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn mark_collected(store: &dyn SwarmStore, results: &[ChildResult]) {
    for r in results.iter().filter(|r| r.status != ChildStatus::Timeout) {
        // Best effort: the reaper is the safety net.
        if let Err(err) = store.mark_collected(&r.node_id).await {
            tracing::debug!(%err, node_id = %r.node_id, "markCollected failed");
        }
    }
}

/// One collect wait, counted while it runs (also when its future is
/// dropped): the counts decide between waking a wait and leaving a notice.
struct WaitGuard<'a> {
    d: &'a DetachedChildren,
    wake: bool,
    /// `request_epoch` when the wait began.
    epoch: u64,
}

impl<'a> WaitGuard<'a> {
    fn enter(d: &'a DetachedChildren, wake: bool) -> Self {
        let mut inner = d.lock();
        inner.waiting += 1;
        if wake {
            inner.request_waiting += 1;
        }
        let epoch = inner.request_epoch;
        drop(inner);
        Self { d, wake, epoch }
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.d.lock();
        inner.waiting -= 1;
        if self.wake {
            inner.request_waiting -= 1;
        }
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

/// `escapeHtml` (src/shared/html.ts).
fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `formatUserRequests`: a child blocked on the user. Says plainly that the
/// user, not the parent, answers.
fn format_user_requests(requests: &[ChildUserRequest]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for r in requests {
        let element = match r.kind {
            UserRequestKind::Question => "pendingQuestion",
            UserRequestKind::Approval => "pendingApproval",
        };
        let _ = write!(
            out,
            "\n  <{element} id=\"{}\" kind=\"{}\" summary=\"{}\" />",
            escape_html(&r.id),
            r.kind.as_str(),
            escape_html(&r.summary)
        );
    }
    out.push_str(
        "\n  <notes>WAITING ON THE USER — this child asked the user in this session and is blocked until they answer. \
         It was NOT cancelled. You cannot answer this request for them; do not retry or duplicate the child. \
         Continue other work. A later collect_children waits for the child (it returns early only if another request opens).</notes>",
    );
    out
}

/// `formatAttemptHistory`: the spawn's attempt trail as `JSON.stringify`
/// writes `{ dispatchId, appliedRoutePolicy, attempts }`; empty without
/// attempts.
#[must_use]
pub fn format_attempt_history(r: &ChildResult) -> String {
    if r.attempts.is_empty() {
        return String::new();
    }
    let mut history = Map::new();
    if let Some(d) = &r.dispatch_id {
        history.insert("dispatchId".into(), Value::String(d.clone()));
    }
    if let Some(p) = &r.applied_route_policy {
        let mut policy = Map::new();
        policy.insert(
            "primaryModel".into(),
            Value::String(p.primary_model.clone()),
        );
        let backup = if p.backup_allowed {
            "configured_topic_backup"
        } else {
            "disabled"
        };
        policy.insert("backup".into(), Value::String(backup.into()));
        policy.insert("proseConstraintsControlRouting".into(), Value::Bool(false));
        history.insert("appliedRoutePolicy".into(), Value::Object(policy));
    }
    history.insert("attempts".into(), Value::Array(r.attempts.clone()));
    format!(
        "\n<delegationHistory>{}</delegationHistory>",
        Value::Object(history)
    )
}

/// The failed scorer gate, made explicit; `indent` before the element.
fn scorer_failure_block(r: &ChildResult, indent: &str) -> String {
    match &r.scorer_outcome {
        Some(o) if !o.passed => format!(
            "\n{indent}<scorers passed=\"false\">{}</scorers>",
            o.failures
                .iter()
                .map(|f| format!("{}: {}", f.scorer, f.reason))
                .collect::<Vec<_>>()
                .join("; ")
        ),
        _ => String::new(),
    }
}

/// `formatChildResult` (swarm-tool.ts): an awaited child's result for the
/// parent, status and metadata around the output.
#[must_use]
pub fn format_child_result(r: &ChildResult) -> String {
    let notes = r
        .notes
        .as_deref()
        .filter(|n| !n.is_empty())
        .map(|n| format!("\n<notes>{n}</notes>"))
        .unwrap_or_default();
    format!(
        "<ChildResult nodeId=\"{}\" status=\"{}\" tokens=\"{}\" durationMs=\"{}\">{}{}\n<output>{}</output>{notes}{}\n</ChildResult>",
        r.node_id,
        r.status.as_str(),
        r.used_tokens,
        r.duration_ms,
        r.receipt
            .as_ref()
            .map(super::SwarmReceipt::block)
            .unwrap_or_default(),
        format_attempt_history(r),
        r.output.as_deref().unwrap_or("null"),
        scorer_failure_block(r, ""),
    )
}

const GUIDANCE_NOTE: &str = "\n  <notes>STILL RUNNING — collection was interrupted by new user guidance. The child was not cancelled or automatically steered. Review the guidance; use steer_child only if this child needs to change course, or handle the change after collecting its result.</notes>";

/// `formatCollectedResults`.
#[must_use]
pub fn format_collected_results(results: &[ChildResult]) -> String {
    if results.is_empty() {
        return "<CollectChildren count=\"0\" />".to_owned();
    }
    let lines: Vec<String> = results
        .iter()
        .map(|r| {
            let notes = r.notes.as_deref();
            // A collect-wait timeout means the child is STILL RUNNING, not
            // failed; a child that exhausted its own wall keeps its notes.
            let still_running = r.status == ChildStatus::Timeout
                && ["timeout", "interrupted", "paused"]
                    .iter()
                    .any(|w| is_collect_wait(notes, w));
            let waiting = still_running && !r.user_requests.is_empty();
            let status = if waiting {
                "waiting"
            } else if still_running {
                "running"
            } else {
                r.status.as_str()
            };
            let interrupted = is_collect_wait(notes, "interrupted");
            // Guidance first: the user's new instruction outranks the child's wait.
            let notes_block = if waiting {
                format!(
                    "{}{}",
                    if interrupted { GUIDANCE_NOTE } else { "" },
                    format_user_requests(&r.user_requests)
                )
            } else if interrupted {
                GUIDANCE_NOTE.to_owned()
            } else if is_collect_wait(notes, "paused") {
                "\n  <notes>STILL RUNNING — collection returned early because another child is waiting on the user. This one was NOT cancelled and is still working. Call collect_children again to keep waiting for it.</notes>".to_owned()
            } else if still_running {
                "\n  <notes>STILL RUNNING — did not finish within the wait window; it was NOT cancelled and is still working. Do NOT spawn a retry or duplicate child. Call collect_children again to keep waiting for it.</notes>".to_owned()
            } else {
                notes
                    .filter(|n| !n.is_empty())
                    .map(|n| format!("\n  <notes>{n}</notes>"))
                    .unwrap_or_default()
            };
            format!(
                "<ChildResult nodeId=\"{}\" status=\"{status}\" tokens=\"{}\" durationMs=\"{}\">{}{}\n  <output>{}</output>{notes_block}{}\n</ChildResult>",
                r.node_id,
                r.used_tokens,
                r.duration_ms,
                r.receipt.as_ref().map(super::SwarmReceipt::block).unwrap_or_default(),
                format_attempt_history(r),
                r.output.as_deref().unwrap_or("null"),
                scorer_failure_block(r, "  "),
            )
        })
        .collect();
    format!(
        "<CollectChildren count=\"{}\">\n{}\n</CollectChildren>",
        results.len(),
        lines.join("\n")
    )
}
