//! The in-process agent registry (`src/core/agent-manager.ts`): the global
//! concurrency cap, the parent → child index for cascade stops, per-agent
//! event ring buffers for polling, and the event fan-out the gateway bridge
//! subscribes to. Each agent is an [`AgentHandle`]: its context, status and
//! counters, a cancellation token, and the worker-side event emitters
//! (`AgentWorker.emit` call sites).
//!
//! With [`crate::persistence::AgentPersistence`] attached the registry also
//! writes what Node's manager and worker write: the `agents` row and the
//! `agent_spawned` audit row on spawn, one `agent_events` row per buffered
//! event (not for content-storage-off sessions), the terminal row update,
//! the zombie-row stop and the DB cascade over `swarm_nodes.parent_node_id`.
//! [`AgentManager::spawn_admitted`] runs the per-user quota and spend checks
//! first. Prompt staging and tool registration stay with the spawn path of
//! the native chat routes (item c9764a53).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::persistence::AgentPersistence;
use crate::swarm::{Activity, DetachedChildren, SideEffectCounters, Workers};
use crate::trajectories::TurnLog;

/// Events kept per agent for polling.
pub const MAX_BUFFERED_EVENTS: usize = 200;
/// How long a finished agent stays in memory (`cleanup`).
pub const FINISHED_RETENTION: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

/// The worker's event kinds (`AgentEvent.type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventKind {
    Thought,
    Action,
    Observation,
    Error,
    Complete,
    StatusChange,
    PermissionRequest,
}

impl AgentEventKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thought => "thought",
            Self::Action => "action",
            Self::Observation => "observation",
            Self::Error => "error",
            Self::Complete => "complete",
            Self::StatusChange => "status_change",
            Self::PermissionRequest => "permission_request",
        }
    }
}

/// One worker event (`AgentEvent`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentEvent {
    pub kind: AgentEventKind,
    pub agent_id: String,
    pub data: Value,
    pub timestamp: DateTime<Utc>,
}

/// A buffered event and its polling cursor: its time in microseconds, which
/// is also its row's `created_at`.
#[derive(Debug, Clone, PartialEq)]
pub struct BufferedEvent {
    pub seq: u64,
    pub event: AgentEvent,
}

/// `AgentStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Idle,
    Running,
    Completed,
    Failed,
    Stopped,
}

impl AgentStatus {
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Stopped)
    }
}

/// What a spawn needs (the registry part of Node's `SpawnOptions`).
#[allow(clippy::struct_excessive_bools)] // Node's option flags, one each
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    pub session_id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    /// `AgentFunding` (`personal`, `sponsored`, …).
    pub funding: Option<String>,
    pub topic: String,
    pub model: String,
    pub role: String,
    /// The turn's root agent.
    pub root: bool,
    pub parent_agent_id: Option<String>,
    /// Keep one slot free for chat (pipeline lanes).
    pub keep_chat_slot: bool,
    /// A spoken turn: its streamed text is marked `spoken`.
    pub spoken: bool,
    /// `model_config.name` of the row the agent runs on (`metadata.modelName`).
    pub model_name: Option<String>,
    /// The workspace's model settings chose that row (`metadata.modelSource`).
    pub model_from_workspace: bool,
    /// The orchestrated turn's `run_<uuid>`, stamped on every event row.
    pub run_id: Option<String>,
    /// `resolveAgentOrigin` (see [`crate::persistence::resolve_agent_origin`]);
    /// `agents.source` is its `source`.
    pub origin: Option<Value>,
    /// The session's text stays in its own rows (federation F-D11): no
    /// `agent_events` rows.
    pub content_storage_off: bool,
    /// An internal Companion handoff: events are persisted, never forwarded.
    pub companion_briefing: bool,
    /// `metadata.delegationDispatchId`.
    pub delegation_dispatch_id: Option<String>,
    /// `metadata.executionEnvironmentId` (the environment-settings recheck).
    pub execution_environment_id: Option<String>,
    /// The id to register under; `None`: a fresh one. A swarm child takes
    /// the id its node was admitted with (Node's node id is the worker id).
    pub id: Option<String>,
    /// A pipeline stage worker (known issue #28): the pipeline owns it, so
    /// neither a cascade from `parent_agent_id` (the coordinator) nor a
    /// chat/session stop reaches it; only a pipeline stop or a stop of the
    /// worker itself does.
    pub pipeline_owned: bool,
}

/// The agent's context as handlers see it (`AgentContext`).
#[allow(clippy::struct_excessive_bools)] // Node's context flags, one each
#[derive(Debug, Clone, PartialEq)]
pub struct AgentContext {
    pub id: String,
    pub session_id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub funding: Option<String>,
    pub topic: String,
    pub model: String,
    pub role: String,
    pub root: bool,
    pub spoken: bool,
    pub model_name: Option<String>,
    /// [`SpawnOptions::model_from_workspace`].
    pub model_from_workspace: bool,
    pub run_id: Option<String>,
    pub content_storage_off: bool,
    pub companion_briefing: bool,
    pub execution_environment_id: Option<String>,
    pub pipeline_owned: bool,
    /// The schedule it works for (`origin.hookId`).
    pub hook_id: Option<String>,
    pub status: AgentStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// `AgentInfo` (`list()`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentInfo {
    pub id: String,
    pub session_id: String,
    pub user_id: String,
    pub topic: String,
    pub model: String,
    pub role: String,
    pub status: AgentStatus,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    pub duration_ms: i64,
    pub total_tokens: u64,
    pub iteration: u64,
}

/// The global cap refused a spawn (`ConcurrencyLimitError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Maximum concurrent agents ({max}) reached")]
pub struct ConcurrencyLimitError {
    pub max: usize,
}

impl ConcurrencyLimitError {
    pub const CODE: &'static str = "CONCURRENCY_LIMIT";
}

/// Called with an agent id whenever that agent is stopped.
pub type StopHook = Arc<dyn Fn(&str) + Send + Sync>;

/// The detached children of an agent id, if it has started some.
pub type ChildrenHook = Arc<dyn Fn(&str) -> Option<Arc<DetachedChildren>> + Send + Sync>;

/// A manager event subscriber.
pub type AgentEventHandler = Arc<dyn Fn(&AgentEvent) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct HandleState {
    context: AgentContext,
    /// A terminal event went out; a later stop only cancels.
    terminal_emitted: bool,
}

/// What a cache-parity fork of a run inherits (`ForkSeed`,
/// `AgentWorker.forkSnapshot`): its conversation up to, not including, the
/// assistant turn whose tool call is spawning the fork (exactly its last
/// request), the tools it advertised, and the model that request used.
#[derive(Debug, Clone)]
pub struct ForkSeed {
    pub messages: Arc<[octipus_models::Message]>,
    pub specs: Arc<[octipus_models::ToolSpec]>,
    pub model: String,
}

/// One registered agent: what the worker running it reports through.
pub struct AgentHandle {
    /// Refreshed by the loop before it runs each round of tool calls.
    fork: Mutex<Option<Arc<ForkSeed>>>,
    /// The root turn's trajectory log, which its child agents share.
    turn_log: Mutex<Option<Arc<TurnLog>>>,
    state: Mutex<HandleState>,
    iteration: AtomicU64,
    total_tokens: AtomicU64,
    billable_tokens: AtomicU64,
    /// Last event (`getActivity().lastActivity`) and the start of the current
    /// wait on a human, a tool or a model call (`blockedSince`).
    activity: Mutex<(Instant, Option<Instant>)>,
    /// Start of the vendor CLI run this agent is in.
    cli_run: Mutex<Option<Instant>>,
    /// What its vendor CLI runs did with the CLI's own tools, and the files
    /// it changed with Octipus's.
    effects: Mutex<Option<SideEffectCounters>>,
    cancel: CancellationToken,
    manager: Weak<Inner>,
}

/// See [`AgentHandle::cli_run`].
pub struct CliRunGuard(Arc<AgentHandle>);

impl Drop for CliRunGuard {
    fn drop(&mut self) {
        *lock(&self.0.cli_run) = None;
        lock(&self.0.activity).0 = Instant::now();
    }
}

impl std::fmt::Debug for AgentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHandle")
            .field("context", &lock(&self.state).context)
            .finish_non_exhaustive()
    }
}

impl AgentHandle {
    /// The seed a fork of this run starts from, if it has reached a tool call.
    #[must_use]
    pub fn fork_seed(&self) -> Option<Arc<ForkSeed>> {
        lock(&self.fork).clone()
    }

    pub(crate) fn set_fork_seed(&self, seed: ForkSeed) {
        *lock(&self.fork) = Some(Arc::new(seed));
    }

    /// The root turn's trajectory log, when the turn is recorded.
    #[must_use]
    pub fn turn_log(&self) -> Option<Arc<TurnLog>> {
        lock(&self.turn_log).clone()
    }

    pub fn set_turn_log(&self, log: Arc<TurnLog>) {
        *lock(&self.turn_log) = Some(log);
    }

    #[must_use]
    pub fn id(&self) -> String {
        lock(&self.state).context.id.clone()
    }

    #[must_use]
    pub fn context(&self) -> AgentContext {
        lock(&self.state).context.clone()
    }

    #[must_use]
    pub fn status(&self) -> AgentStatus {
        lock(&self.state).context.status
    }

    #[must_use]
    pub fn iteration(&self) -> u64 {
        self.iteration.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.total_tokens.load(Ordering::Relaxed)
    }

    /// This agent's detached children, once it has started some.
    #[must_use]
    pub fn children(&self) -> Option<Arc<DetachedChildren>> {
        let manager = self.manager.upgrade()?;
        manager.children.get().and_then(|of| of(&self.id()))
    }

    /// Cancelled once the agent is stopped; the loop selects on it.
    #[must_use]
    pub fn cancelled(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// The model reported (or the loop estimated) `n` more tokens.
    pub fn add_tokens(&self, n: u64) {
        self.total_tokens.fetch_add(n, Ordering::Relaxed);
    }

    /// The spend proxy so far (`billableTokensUsed`).
    #[must_use]
    pub fn billable_tokens(&self) -> u64 {
        self.billable_tokens.load(Ordering::Relaxed)
    }

    pub fn set_billable_tokens(&self, n: u64) {
        self.billable_tokens.store(n, Ordering::Relaxed);
    }

    /// The worker is blocked (on a human, a tool, a model call) or no longer.
    pub fn set_blocked(&self, blocked: bool) {
        let mut a = lock(&self.activity);
        a.1 = if blocked {
            a.1.or(Some(Instant::now()))
        } else {
            None
        };
    }

    /// The agent is in a vendor CLI run until the guard drops. The CLI works
    /// (or waits for a child) without events for as long as it likes: its own
    /// time limit ends it, not the orphan reaper.
    #[must_use]
    pub fn cli_run(self: &Arc<Self>) -> CliRunGuard {
        *lock(&self.cli_run) = Some(Instant::now());
        CliRunGuard(Arc::clone(self))
    }

    /// One of Octipus's tools changed a file for this agent.
    pub fn file_changed(&self) {
        self.add_effects(&SideEffectCounters {
            files_changed: 1,
            ..SideEffectCounters::default()
        });
    }

    /// Add what a vendor CLI run did with the CLI's own tools.
    pub fn add_effects(&self, run: &SideEffectCounters) {
        let mut all = lock(&self.effects);
        *all = Some(all.take().unwrap_or_default().merge(run));
    }

    /// `None`: nothing was added.
    #[must_use]
    pub fn effects(&self) -> Option<SideEffectCounters> {
        lock(&self.effects).clone()
    }

    /// `getActivity()`, for the orphan reaper.
    #[must_use]
    pub fn activity(&self) -> Activity {
        let a = lock(&self.activity);
        Activity {
            last_activity: a.0,
            blocked_since: a.1.or(*lock(&self.cli_run)),
        }
    }

    /// Emit a worker event: buffered for polling (except streamed text) and
    /// handed to the manager's subscribers.
    pub fn emit(&self, kind: AgentEventKind, data: Value) {
        let agent_id = self.id();
        lock(&self.activity).0 = Instant::now();
        if let Some(manager) = self.manager.upgrade() {
            manager.dispatch(AgentEvent {
                kind,
                agent_id,
                data,
                timestamp: Utc::now(),
            });
        }
    }

    fn set_status(&self, status: AgentStatus, terminal: bool) -> bool {
        let mut s = lock(&self.state);
        if s.terminal_emitted {
            return false;
        }
        s.context.status = status;
        s.context.updated_at = Utc::now();
        if terminal {
            s.terminal_emitted = true;
            s.context.completed_at = Some(s.context.updated_at);
        }
        true
    }

    /// The run started (`status_change: running`).
    pub fn start(&self) {
        if self.set_status(AgentStatus::Running, false) {
            self.emit(AgentEventKind::StatusChange, json!({"status": "running"}));
        }
    }

    /// Keep a finished agent for the work about to start: [`AgentManager::cleanup`]
    /// counts from now. `false` when it is forgotten already.
    #[must_use]
    pub fn keep(&self) -> bool {
        lock(&self.state).context.updated_at = Utc::now();
        // In this order: a clean-up in between took it, a later one sees the time.
        let manager = self.manager.upgrade();
        manager.is_some_and(|m| lock(&m.registry).agents.contains_key(&self.id()))
    }

    /// A finished worker given a new task (`AgentWorker.run` after
    /// `completed`): it runs, reports and finishes once more.
    pub fn reopen(&self) {
        let mut s = lock(&self.state);
        if s.context.status == AgentStatus::Completed {
            s.terminal_emitted = false;
            s.context.status = AgentStatus::Idle;
            s.context.completed_at = None;
        }
    }

    /// A new iteration (`thought: iteration_update`).
    pub fn next_iteration(&self) -> u64 {
        let n = self.iteration.fetch_add(1, Ordering::Relaxed) + 1;
        self.emit(
            AgentEventKind::Thought,
            json!({"type": "iteration_update", "iteration": n}),
        );
        n
    }

    /// Streamed answer text (`thought: text_delta`).
    pub fn text_delta(&self, delta: &str) {
        self.emit(
            AgentEventKind::Thought,
            json!({"type": "text_delta", "delta": delta, "iteration": self.iteration()}),
        );
    }

    /// The loop read `count` steered messages before its next model call
    /// (`thought: steering_delivered`; published as `chat.steer_read`).
    pub fn steering_read(&self, count: usize) {
        self.emit(
            AgentEventKind::Thought,
            json!({"type": "steering_delivered", "delivery": "next model call", "count": count}),
        );
    }

    /// The model asked for a tool (`action: tool_call`).
    pub fn tool_call(&self, tool_name: &str, tool_id: Option<&str>) {
        let session_id = lock(&self.state).context.session_id.clone();
        let mut data = Map::new();
        data.insert("type".into(), json!("tool_call"));
        data.insert("toolName".into(), json!(tool_name));
        if let Some(id) = tool_id {
            data.insert("toolId".into(), json!(id));
        }
        data.insert("sessionId".into(), json!(session_id));
        self.emit(AgentEventKind::Action, Value::Object(data));
    }

    /// The run answered (`status_change: completed`, `complete`).
    pub fn complete(&self, result: &str) {
        if self.set_status(AgentStatus::Completed, true) {
            self.emit(AgentEventKind::StatusChange, json!({"status": "completed"}));
            self.emit(AgentEventKind::Complete, json!({"result": result}));
            self.persist_terminal(AgentStatus::Completed, None);
        }
    }

    /// The run failed (`status_change: failed`, `error`).
    pub fn fail(&self, error: &str) {
        if self.set_status(AgentStatus::Failed, true) {
            self.emit(AgentEventKind::StatusChange, json!({"status": "failed"}));
            self.emit(AgentEventKind::Error, json!({"error": error}));
            self.persist_terminal(AgentStatus::Failed, Some(error));
        }
    }

    /// Mark the future driving this agent as live until the guard drops;
    /// [`AgentManager::stop_all`] waits for it, not for the status flip.
    #[must_use = "the worker counts as live only while the guard is held"]
    pub fn worker(&self) -> WorkerGuard {
        if let Some(m) = self.manager.upgrade() {
            m.workers.send_modify(|n| *n += 1);
        }
        WorkerGuard(self.manager.clone())
    }

    /// `AgentWorker.stop(reason)`: the terminal events once, then abort.
    pub fn stop(&self, reason: &str) {
        if self.set_status(AgentStatus::Stopped, true) {
            self.emit(
                AgentEventKind::StatusChange,
                json!({"status": "stopped", "reason": reason}),
            );
            self.emit(
                AgentEventKind::Complete,
                json!({"result": format!("Agent stopped: {reason}"), "stopped": true, "reason": reason}),
            );
            tracing::info!(agent_id = %self.id(), reason, "Agent stopped");
            self.persist_terminal(AgentStatus::Stopped, None);
        }
        self.cancel.cancel();
        // Node's `stop()` releases the agent's permission waits as unapproved.
        if let Some(manager) = self.manager.upgrade() {
            manager.run_stop_hook(&self.id());
        }
    }

    /// The worker's final `agents` update and audit row (`updateStatus`,
    /// `logAgentCompleted` / `logAgentFailed`; a stop is not audited).
    fn persist_terminal(&self, status: AgentStatus, error: Option<&str>) {
        // Nothing forks a finished run: free its conversation.
        lock(&self.fork).take();
        if let Some(persist) = self
            .manager
            .upgrade()
            .and_then(|m| m.persist.get().cloned())
        {
            persist.terminal(self, status, error);
        }
    }

    fn info(&self, now: DateTime<Utc>) -> AgentInfo {
        let c = self.context();
        AgentInfo {
            duration_ms: (c.completed_at.unwrap_or(now) - c.created_at).num_milliseconds(),
            total_tokens: self.total_tokens(),
            iteration: self.iteration(),
            id: c.id,
            session_id: c.session_id,
            user_id: c.user_id,
            topic: c.topic,
            model: c.model,
            role: c.role,
            status: c.status,
            created_at: c.created_at,
            completed_at: c.completed_at,
        }
    }
}

#[derive(Default)]
struct Registry {
    agents: HashMap<String, Arc<AgentHandle>>,
    children: HashMap<String, HashSet<String>>,
    buffers: HashMap<String, VecDeque<BufferedEvent>>,
}

struct Inner {
    registry: Mutex<Registry>,
    handlers: Mutex<Vec<(u64, AgentEventHandler)>>,
    next_handler: AtomicU64,
    event_seq: AtomicU64,
    max_concurrent: AtomicUsize,
    persist: OnceLock<AgentPersistence>,
    /// Called with the agent id when an agent is stopped, in memory or as a
    /// zombie row (`getPermissionManager().cancelWaits`).
    stop_hook: OnceLock<StopHook>,
    children: OnceLock<ChildrenHook>,
    /// Live worker futures ([`WorkerGuard`]s), stopped or not: Node's
    /// `isSettling` over `agents` and `retiring`.
    workers: tokio::sync::watch::Sender<usize>,
}

impl Inner {
    fn run_stop_hook(&self, agent_id: &str) {
        if let Some(hook) = self.stop_hook.get() {
            hook(agent_id);
        }
    }

    fn dispatch(&self, mut event: AgentEvent) {
        // Streamed text is transient: forwarded, never buffered or persisted.
        let streamed = event.data.get("type").and_then(Value::as_str) == Some("text_delta");
        let ctx;
        {
            let mut r = lock(&self.registry);
            // A late worker callback must not recreate state after removal.
            let Some(agent) = r.agents.get(&event.agent_id) else {
                return;
            };
            ctx = agent.context();
            if !streamed {
                // Its time in microseconds, and later than the one before: a cursor
                // that also finds its place among the stored events.
                let now = event.timestamp.timestamp_micros();
                let seq = (self.event_seq.load(Ordering::Relaxed) + 1).max(now.unsigned_abs());
                self.event_seq.store(seq, Ordering::Relaxed);
                if let Some(time) = i64::try_from(seq)
                    .ok()
                    .and_then(DateTime::from_timestamp_micros)
                {
                    event.timestamp = time;
                }
                let buf = r.buffers.entry(event.agent_id.clone()).or_default();
                buf.push_back(BufferedEvent {
                    seq,
                    event: event.clone(),
                });
                while buf.len() > MAX_BUFFERED_EVENTS {
                    buf.pop_front();
                }
            }
        }
        // These rows outlive a session whose text stays in its own rows.
        if !streamed
            && !ctx.content_storage_off
            && let Some(persist) = self.persist.get()
        {
            persist.event(&event, &ctx);
        }
        // Internal handoff text stays in the audit trail, out of chat streams.
        if ctx.companion_briefing {
            return;
        }
        let handlers: Vec<AgentEventHandler> = lock(&self.handlers)
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(&event);
        }
    }
}

/// Node's `AgentManager`.
#[derive(Clone)]
pub struct AgentManager(Arc<Inner>);

/// A subscription stored by the manager must not own that same manager.
pub(crate) struct WeakAgentManager(Weak<Inner>);

impl WeakAgentManager {
    pub(crate) fn upgrade(&self) -> Option<AgentManager> {
        self.0.upgrade().map(AgentManager)
    }
}

impl std::fmt::Debug for AgentManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentManager")
            .field("agents", &lock(&self.0.registry).agents.len())
            .finish_non_exhaustive()
    }
}

impl AgentManager {
    pub(crate) fn downgrade(&self) -> WeakAgentManager {
        WeakAgentManager(Arc::downgrade(&self.0))
    }

    /// A registry under `agent.maxConcurrentAgents = max_concurrent`.
    #[must_use]
    pub fn new(max_concurrent: usize) -> Self {
        Self(Arc::new(Inner {
            registry: Mutex::default(),
            handlers: Mutex::default(),
            next_handler: AtomicU64::new(0),
            event_seq: AtomicU64::new(0),
            max_concurrent: AtomicUsize::new(max_concurrent),
            persist: OnceLock::new(),
            stop_hook: OnceLock::new(),
            children: OnceLock::new(),
            workers: tokio::sync::watch::Sender::new(0),
        }))
    }

    /// Write rows through `persist` from now on (once; later calls are
    /// ignored and return `false`).
    #[must_use = "false: persistence was already attached"]
    pub fn set_persistence(&self, persist: AgentPersistence) -> bool {
        self.0.persist.set(persist).is_ok()
    }

    /// The attached persistence, if any.
    #[must_use]
    pub fn persistence(&self) -> Option<&AgentPersistence> {
        self.0.persist.get()
    }

    /// Run `hook(agent_id)` whenever an agent is stopped (once; the
    /// permission manager's `cancel_waits`).
    pub fn set_stop_hook(&self, hook: StopHook) -> bool {
        self.0.stop_hook.set(hook).is_ok()
    }

    /// Where the detached children of an agent are (once; the swarm's
    /// runtime). Its run collects them before it answers.
    pub fn set_children(&self, children: ChildrenHook) -> bool {
        self.0.children.set(children).is_ok()
    }

    /// `agent.maxConcurrentAgents` changed.
    pub fn set_max_concurrent(&self, max: usize) {
        self.0.max_concurrent.store(max, Ordering::Relaxed);
    }

    fn running(r: &Registry) -> usize {
        r.agents
            .values()
            .filter(|a| a.status() == AgentStatus::Running)
            .count()
    }

    /// Slots taken: admitted (Idle) agents count, or spawning several before
    /// starting them would bypass the cap.
    fn occupied(r: &Registry) -> usize {
        r.agents
            .values()
            .filter(|a| !a.status().is_terminal())
            .count()
    }

    /// Register a new agent. The cap check and the registration are one
    /// step under the registry lock, so concurrent spawns cannot all pass.
    ///
    /// # Errors
    /// The admitted (idle or running) agents plus a kept chat slot already
    /// fill the cap.
    pub fn spawn(&self, mut opts: SpawnOptions) -> Result<Arc<AgentHandle>, ConcurrencyLimitError> {
        let max = self.0.max_concurrent.load(Ordering::Relaxed);
        let mut r = lock(&self.0.registry);
        if Self::occupied(&r) + usize::from(opts.keep_chat_slot) >= max {
            return Err(ConcurrencyLimitError { max });
        }
        // Whoever works for an agent of a schedule works for the schedule.
        let parent = opts.parent_agent_id.as_ref();
        let schedule = parent.and_then(|p| r.agents.get(p)?.context().hook_id);
        if let Some(hook) = schedule {
            let origin = opts
                .origin
                .get_or_insert_with(|| json!({"source": "spawned"}));
            origin["hookId"] = hook.into();
        }
        let id = opts
            .id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
        let now = Utc::now();
        let handle = Arc::new(AgentHandle {
            fork: Mutex::new(None),
            turn_log: Mutex::new(None),
            state: Mutex::new(HandleState {
                context: AgentContext {
                    id: id.clone(),
                    session_id: opts.session_id.clone(),
                    user_id: opts.user_id.clone(),
                    workspace_id: opts.workspace_id.clone(),
                    funding: opts.funding.clone(),
                    topic: opts.topic.clone(),
                    model: opts.model.clone(),
                    role: if opts.role.is_empty() {
                        "general".into()
                    } else {
                        opts.role.clone()
                    },
                    root: opts.root,
                    spoken: opts.spoken,
                    model_name: opts.model_name.clone(),
                    run_id: opts.run_id.clone(),
                    content_storage_off: opts.content_storage_off,
                    model_from_workspace: opts.model_from_workspace,
                    companion_briefing: opts.companion_briefing,
                    execution_environment_id: opts.execution_environment_id.clone(),
                    pipeline_owned: opts.pipeline_owned,
                    hook_id: opts
                        .origin
                        .as_ref()
                        .and_then(|o| o["hookId"].as_str())
                        .map(str::to_owned),
                    status: AgentStatus::Idle,
                    created_at: now,
                    updated_at: now,
                    completed_at: None,
                },
                terminal_emitted: false,
            }),
            iteration: AtomicU64::new(0),
            total_tokens: AtomicU64::new(0),
            billable_tokens: AtomicU64::new(0),
            activity: Mutex::new((Instant::now(), None)),
            cli_run: Mutex::default(),
            effects: Mutex::default(),
            cancel: CancellationToken::new(),
            manager: Arc::downgrade(&self.0),
        });
        if let Some(parent) = opts
            .parent_agent_id
            .as_ref()
            .filter(|_| !opts.pipeline_owned)
        {
            r.children
                .entry(parent.clone())
                .or_default()
                .insert(id.clone());
        }
        r.agents.insert(id, Arc::clone(&handle));
        drop(r);
        if let Some(persist) = self.0.persist.get() {
            persist.spawned(&handle.context(), opts);
        }
        Ok(handle)
    }

    /// `spawnReserved`'s admission: a real user's concurrent-agent quota and
    /// spend budgets are checked before the agent exists, then [`Self::spawn`].
    /// A spend check that fails for another reason (DB hiccup, table not
    /// migrated) does not block, as in Node.
    ///
    /// # Errors
    /// The global cap, the quota or a paused spend budget refused the spawn.
    pub async fn spawn_admitted(
        &self,
        opts: SpawnOptions,
        admission: &dyn SpawnAdmission,
    ) -> Result<Arc<AgentHandle>, SpawnRefused> {
        if is_real_user_id(&opts.user_id) {
            if let Err(reason) = admission.concurrent_agents(&opts.user_id).await {
                return Err(SpawnRefused::Quota(reason));
            }
            match admission.spend(&opts).await {
                Ok(()) => {}
                Err(SpendCheck::Exceeded(reason)) => return Err(SpawnRefused::SpendBudget(reason)),
                Err(SpendCheck::Unavailable(err)) => {
                    tracing::warn!(%err, user_id = %opts.user_id, "spend budget check unavailable (not blocking)");
                }
            }
        }
        self.spawn(opts).map_err(SpawnRefused::Concurrency)
    }

    /// Slots a new pipeline lane may use: the cap minus admitted agents,
    /// minus one kept for chat.
    #[must_use]
    pub fn free_lane_slots(&self) -> usize {
        let max = self.0.max_concurrent.load(Ordering::Relaxed);
        max.saturating_sub(Self::occupied(&lock(&self.0.registry)) + 1)
    }

    #[must_use]
    pub fn get(&self, agent_id: &str) -> Option<Arc<AgentHandle>> {
        lock(&self.0.registry).agents.get(agent_id).cloned()
    }

    /// Whether `agent_id` was spawned, at any depth, under `ancestor_id`.
    #[must_use]
    pub fn is_descendant(&self, agent_id: &str, ancestor_id: &str) -> bool {
        let r = lock(&self.0.registry);
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([ancestor_id.to_owned()]);
        while let Some(next) = queue.pop_front() {
            for child in r.children.get(&next).into_iter().flatten() {
                if child == agent_id {
                    return true;
                }
                if seen.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
        false
    }

    /// `egressRoleChain` of `agent_id`: its live ancestors' roles, root
    /// first (Node's `withEgressRoleChain` at every spawn), so a spawned
    /// worker's egress is judged under every role above it.
    // ponytail: walks the children map per call (O(agents) per level);
    // keep a parent index if spawn trees ever get large.
    #[must_use]
    pub fn ancestor_roles(&self, agent_id: &str) -> Vec<String> {
        let r = lock(&self.0.registry);
        let mut roles = Vec::new();
        let mut seen = HashSet::new();
        let mut current = agent_id.to_owned();
        while let Some(parent) = r
            .children
            .iter()
            .find(|(_, kids)| kids.contains(&current))
            .map(|(p, _)| p.clone())
        {
            if !seen.insert(parent.clone()) {
                break;
            }
            if let Some(role) = r
                .agents
                .get(&parent)
                .map(|a| a.context().role)
                .filter(|role| !role.is_empty())
            {
                roles.push(role);
            }
            current = parent;
        }
        roles.reverse();
        roles
    }

    fn matching(&self, keep: impl Fn(&AgentContext) -> bool) -> Vec<Arc<AgentHandle>> {
        lock(&self.0.registry)
            .agents
            .values()
            .filter(|a| keep(&a.context()))
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn get_by_session(&self, session_id: &str) -> Vec<Arc<AgentHandle>> {
        self.matching(|c| c.session_id == session_id)
    }

    /// The session's agents a chat or session stop may end: all but the
    /// pipeline-owned stage workers (known issue #28).
    #[must_use]
    pub fn turn_agents(&self, session_id: &str) -> Vec<Arc<AgentHandle>> {
        self.matching(|c| c.session_id == session_id && !c.pipeline_owned)
    }

    #[must_use]
    pub fn get_by_user(&self, user_id: &str) -> Vec<Arc<AgentHandle>> {
        self.matching(|c| c.user_id == user_id)
    }

    /// Stop an agent; with `cascade`, every in-memory descendant, then every
    /// `swarm_nodes` descendant (cross-process zombies) in the background.
    /// An unknown id is a zombie DB row: marked stopped, and its permission
    /// waits released.
    pub fn stop(&self, agent_id: &str, cascade: bool, actor_user_id: Option<&str>) {
        self.stop_inner(agent_id, cascade, actor_user_id);
        if cascade && let Some(persist) = self.0.persist.get() {
            persist.cascade_from_db(agent_id);
        }
    }

    fn stop_inner(&self, agent_id: &str, cascade: bool, actor_user_id: Option<&str>) {
        if let Some(agent) = self.get(agent_id) {
            let reason = match actor_user_id {
                Some(actor) => format!("user_stop:{actor}"),
                None if cascade => "cascade_cancelled_from_ancestor".into(),
                None => "system_stop".into(),
            };
            agent.stop(&reason);
        } else {
            if let Some(persist) = self.0.persist.get() {
                persist.zombie_stopped(agent_id);
            }
            self.0.run_stop_hook(agent_id);
        }
        if cascade {
            let children = lock(&self.0.registry).children.remove(agent_id);
            for child in children.into_iter().flatten() {
                self.stop_inner(&child, true, None);
            }
        }
    }

    /// `stopAll`: stop every running agent and wait (bounded) until none
    /// runs. `silence_listeners` drops the subscribers first — for process
    /// shutdown only; the live `/stop-all` keeps them.
    pub async fn stop_all(&self, timeout: Duration, silence_listeners: bool) -> StopAllResult {
        if silence_listeners {
            lock(&self.0.handlers).clear();
        }
        let agents: Vec<Arc<AgentHandle>> =
            lock(&self.0.registry).agents.values().cloned().collect();
        let mut stopped = 0;
        for agent in &agents {
            if !agent.status().is_terminal() {
                agent.stop("stopped");
                stopped += 1;
                tracing::info!(agent_id = %agent.id(), "Agent stopped during shutdown");
            }
        }
        // `stop` flips the status at once; the worker futures settle later.
        let deadline = tokio::time::Instant::now() + timeout;
        let mut live = self.0.workers.subscribe();
        let _ = tokio::time::timeout_at(deadline, live.wait_for(|n| *n == 0)).await;
        let left = *self.0.workers.borrow();
        if left > 0 {
            tracing::warn!(
                count = left,
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                "Agents still running after stop — shutdown continuing without them"
            );
        }
        if let Some(persist) = self.0.persist.get() {
            // ponytail: fixed grace past the deadline so the terminal rows of
            // workers that settled just in time still land; a stuck pool
            // cannot hold shutdown beyond it.
            let flush_by = deadline.max(tokio::time::Instant::now() + STOP_ALL_FLUSH_GRACE);
            if tokio::time::timeout_at(flush_by, persist.flush())
                .await
                .is_err()
            {
                tracing::warn!("Agent rows not flushed before shutdown deadline");
            }
        }
        StopAllResult {
            stopped,
            still_running: left,
        }
    }

    /// `security.executionEnvironments` changed from `previous` to `current`:
    /// stop (cascading, as the owner) every running agent whose environment
    /// was disabled or edited, and every legacy agent (no environment id)
    /// that `newly_matches` an environment now. Returns how many stopped.
    pub fn recheck_environments(
        &self,
        current: &[Value],
        previous: &[Value],
        newly_matches: impl Fn(&AgentContext) -> bool,
    ) -> usize {
        let find = |list: &[Value], id: &str| {
            list.iter()
                .find(|e| e.get("id").and_then(Value::as_str) == Some(id))
                .cloned()
        };
        let mut count = 0;
        for c in self.matching(|c| c.status == AgentStatus::Running) {
            let stop = match &c.context().execution_environment_id {
                None => newly_matches(&c.context()),
                Some(id) => {
                    let next = find(current, id);
                    let enabled = next
                        .as_ref()
                        .and_then(|n| n.get("enabled"))
                        .and_then(Value::as_bool)
                        == Some(true);
                    !enabled || next != find(previous, id)
                }
            };
            if stop {
                let ctx = c.context();
                self.stop(&ctx.id, true, Some(&ctx.user_id));
                count += 1;
            }
        }
        count
    }

    /// Stop (if running) and forget an agent.
    #[must_use = "the count/flag reports what was stopped"]
    pub fn remove(&self, agent_id: &str) -> bool {
        let mut r = lock(&self.0.registry);
        let Some(agent) = r.agents.remove(agent_id) else {
            return false;
        };
        r.buffers.remove(agent_id);
        r.children.remove(agent_id);
        for set in r.children.values_mut() {
            set.remove(agent_id);
        }
        drop(r);
        if !agent.status().is_terminal() {
            agent.stop("system_stop");
        }
        true
    }

    fn stop_all_of(&self, agents: &[Arc<AgentHandle>], actor: Option<&str>) -> usize {
        for agent in agents {
            self.stop(&agent.id(), false, actor);
        }
        agents.len()
    }

    /// Stop every agent of a session's turns; a pipeline's stage workers
    /// are left to the pipeline (known issue #28).
    #[must_use = "the count/flag reports what was stopped"]
    pub fn stop_session(&self, session_id: &str, actor: Option<&str>) -> usize {
        self.stop_all_of(&self.turn_agents(session_id), actor)
    }

    /// Stop every agent of a user.
    #[must_use = "the count/flag reports what was stopped"]
    pub fn stop_user(&self, user_id: &str, actor: Option<&str>) -> usize {
        self.stop_all_of(&self.get_by_user(user_id), actor)
    }

    /// Stop every agent of a workspace, or one user's / one funding's there.
    #[must_use = "the count/flag reports what was stopped"]
    pub fn stop_workspace(
        &self,
        workspace_id: &str,
        user_id: Option<&str>,
        funding: Option<&str>,
    ) -> usize {
        let agents = self.matching(|c| {
            c.workspace_id.as_deref() == Some(workspace_id)
                && user_id.is_none_or(|u| c.user_id == u)
                && funding.is_none_or(|f| c.funding.as_deref() == Some(f))
        });
        self.stop_all_of(&agents, None)
    }

    /// Stop every agent that works for one of these schedules, in whichever
    /// chat.
    #[must_use = "the count/flag reports what was stopped"]
    pub fn stop_hooks(&self, hooks: &[String]) -> usize {
        let agents = self.matching(|c| c.hook_id.as_ref().is_some_and(|h| hooks.contains(h)));
        self.stop_all_of(&agents, None)
    }

    /// Every agent in memory, newest first.
    #[must_use]
    pub fn list(&self) -> Vec<AgentInfo> {
        let now = Utc::now();
        let mut infos: Vec<AgentInfo> = lock(&self.0.registry)
            .agents
            .values()
            .map(|a| a.info(now))
            .collect();
        infos.sort_by_key(|i| std::cmp::Reverse(i.created_at));
        infos
    }

    #[must_use]
    pub fn running_count(&self) -> usize {
        Self::running(&lock(&self.0.registry))
    }

    /// Buffered events of an agent after the cursor (all for 0).
    #[must_use]
    pub fn events(&self, agent_id: &str, after_seq: u64) -> Vec<BufferedEvent> {
        lock(&self.0.registry)
            .buffers
            .get(agent_id)
            .map(|b| b.iter().filter(|e| e.seq > after_seq).cloned().collect())
            .unwrap_or_default()
    }

    /// Subscribe to every agent's events; the token unsubscribes.
    pub fn on_event(&self, handler: AgentEventHandler) -> u64 {
        let token = self.0.next_handler.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.0.handlers).push((token, handler));
        token
    }

    pub fn off_event(&self, token: u64) {
        lock(&self.0.handlers).retain(|(t, _)| *t != token);
    }

    /// Forget finished agents last updated more than `max_age` before `now`,
    /// but none that one still at work descends from: it keeps their limits
    /// ([`Self::ancestor_roles`]). Nor its children: what they did may still
    /// be checked, and the reaper takes one that is gone for a crash.
    pub fn cleanup(&self, max_age: chrono::TimeDelta, now: DateTime<Utc>) -> usize {
        let mut r = lock(&self.0.registry);
        let mut needed: HashSet<String> = HashSet::new();
        let mut from: Vec<String> = r
            .agents
            .iter()
            .filter(|(_, a)| !a.status().is_terminal())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &from {
            needed.extend(r.children.get(id).into_iter().flatten().cloned());
        }
        while let Some(id) = from.pop() {
            for (parent, children) in &r.children {
                if children.contains(&id) && needed.insert(parent.clone()) {
                    from.push(parent.clone());
                }
            }
        }
        let removed: HashSet<String> = r
            .agents
            .iter()
            .filter(|(_, a)| {
                let c = a.context();
                c.status.is_terminal() && now - c.updated_at > max_age && !needed.contains(&c.id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &removed {
            r.agents.remove(id);
            r.buffers.remove(id);
        }
        r.children.retain(|_, set| {
            set.retain(|c| !removed.contains(c));
            !set.is_empty()
        });
        if !removed.is_empty() {
            tracing::info!(count = removed.len(), "Cleaned up old agents");
        }
        removed.len()
    }
}

/// How long `stop_all` waits for queued rows when its own deadline is spent.
const STOP_ALL_FLUSH_GRACE: Duration = Duration::from_millis(500);

/// Held by the future driving an agent ([`AgentHandle::worker`]).
#[derive(Debug)]
pub struct WorkerGuard(Weak<Inner>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(m) = self.0.upgrade() {
            m.workers.send_modify(|n| *n = n.saturating_sub(1));
        }
    }
}

/// What `stop_all` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopAllResult {
    pub stopped: usize,
    pub still_running: usize,
}

/// Node's `isRealUserId`: a UUID (system jobs use names like `system`).
#[must_use]
pub fn is_real_user_id(user_id: &str) -> bool {
    uuid::Uuid::try_parse(user_id).is_ok_and(|_| user_id.len() == 36)
}

/// A spend check's failure (`checkSpend`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpendCheck {
    /// `SpendBudgetExceededError`: refuses the spawn.
    Exceeded(String),
    /// Anything else: logged, not blocking.
    Unavailable(String),
}

/// Why `spawn_admitted` refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpawnRefused {
    #[error(transparent)]
    Concurrency(ConcurrencyLimitError),
    /// `QuotaExceededError`.
    #[error("{0}")]
    Quota(String),
    /// `SpendBudgetExceededError`.
    #[error("{0}")]
    SpendBudget(String),
}

/// The per-user checks before a spawn (`getQuotaManager().willExceed(user,
/// 'concurrentAgents', 1)` and `checkSpend`). The security crate supplies
/// the database-backed implementation.
pub trait SpawnAdmission: Send + Sync {
    /// `Err(reason)` when one more agent would exceed the user's quota.
    fn concurrent_agents<'a>(
        &'a self,
        user_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>>;
    fn spend<'a>(
        &'a self,
        opts: &'a SpawnOptions,
    ) -> futures_util::future::BoxFuture<'a, Result<(), SpendCheck>>;
}

/// The orphan reaper's view of the registry (node id = agent id).
impl Workers for AgentManager {
    fn activity(&self, id: &str) -> Option<Activity> {
        self.get(id).map(|a| a.activity())
    }

    fn stop(&self, id: &str) {
        Self::stop(self, id, true, None);
    }
}
