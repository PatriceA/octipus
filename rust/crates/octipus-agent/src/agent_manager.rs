//! The in-process agent registry (`src/core/agent-manager.ts`): the global
//! concurrency cap, the parent → child index for cascade stops, per-agent
//! event ring buffers for polling, and the event fan-out the gateway bridge
//! subscribes to. Each agent is an [`AgentHandle`]: its context, status and
//! counters, a cancellation token, and the worker-side event emitters
//! (`AgentWorker.emit` call sites).
//!
//! Persisting the agent row and its `agent_events`, quotas, spend budgets,
//! prompt staging and tool registration belong to the spawn path the native
//! chat routes wire up (item c9764a53); this registry is what they share.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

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

/// A buffered event and its polling cursor.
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
}

/// The agent's context as handlers see it (`AgentContext`).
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

/// One registered agent: what the worker running it reports through.
pub struct AgentHandle {
    state: Mutex<HandleState>,
    iteration: AtomicU64,
    total_tokens: AtomicU64,
    cancel: CancellationToken,
    manager: Weak<Inner>,
}

impl std::fmt::Debug for AgentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHandle")
            .field("context", &lock(&self.state).context)
            .finish_non_exhaustive()
    }
}

impl AgentHandle {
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

    /// Cancelled once the agent is stopped; the loop selects on it.
    #[must_use]
    pub fn cancelled(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// The model reported (or the loop estimated) `n` more tokens.
    pub fn add_tokens(&self, n: u64) {
        self.total_tokens.fetch_add(n, Ordering::Relaxed);
    }

    /// Emit a worker event: buffered for polling (except streamed text) and
    /// handed to the manager's subscribers.
    pub fn emit(&self, kind: AgentEventKind, data: Value) {
        let agent_id = self.id();
        if let Some(manager) = self.manager.upgrade() {
            manager.dispatch(&AgentEvent {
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
        }
    }

    /// The run failed (`status_change: failed`, `error`).
    pub fn fail(&self, error: &str) {
        if self.set_status(AgentStatus::Failed, true) {
            self.emit(AgentEventKind::StatusChange, json!({"status": "failed"}));
            self.emit(AgentEventKind::Error, json!({"error": error}));
        }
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
        }
        self.cancel.cancel();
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
}

impl Inner {
    fn dispatch(&self, event: &AgentEvent) {
        // Streamed text is transient: forwarded, never buffered.
        let streamed = event.data.get("type").and_then(Value::as_str) == Some("text_delta");
        {
            let mut r = lock(&self.registry);
            // A late worker callback must not recreate state after removal.
            if !r.agents.contains_key(&event.agent_id) {
                return;
            }
            if !streamed {
                let seq = self.event_seq.fetch_add(1, Ordering::Relaxed) + 1;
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
        let handlers: Vec<AgentEventHandler> = lock(&self.handlers)
            .iter()
            .map(|(_, h)| Arc::clone(h))
            .collect();
        for handler in handlers {
            handler(event);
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
        }))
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
    pub fn spawn(&self, opts: SpawnOptions) -> Result<Arc<AgentHandle>, ConcurrencyLimitError> {
        let max = self.0.max_concurrent.load(Ordering::Relaxed);
        let mut r = lock(&self.0.registry);
        if Self::occupied(&r) + usize::from(opts.keep_chat_slot) >= max {
            return Err(ConcurrencyLimitError { max });
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let now = Utc::now();
        let handle = Arc::new(AgentHandle {
            state: Mutex::new(HandleState {
                context: AgentContext {
                    id: id.clone(),
                    session_id: opts.session_id,
                    user_id: opts.user_id,
                    workspace_id: opts.workspace_id,
                    funding: opts.funding,
                    topic: opts.topic,
                    model: opts.model,
                    role: if opts.role.is_empty() {
                        "general".into()
                    } else {
                        opts.role
                    },
                    root: opts.root,
                    spoken: opts.spoken,
                    status: AgentStatus::Idle,
                    created_at: now,
                    updated_at: now,
                    completed_at: None,
                },
                terminal_emitted: false,
            }),
            iteration: AtomicU64::new(0),
            total_tokens: AtomicU64::new(0),
            cancel: CancellationToken::new(),
            manager: Arc::downgrade(&self.0),
        });
        if let Some(parent) = opts.parent_agent_id {
            r.children.entry(parent).or_default().insert(id.clone());
        }
        r.agents.insert(id, Arc::clone(&handle));
        Ok(handle)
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

    #[must_use]
    pub fn get_by_user(&self, user_id: &str) -> Vec<Arc<AgentHandle>> {
        self.matching(|c| c.user_id == user_id)
    }

    /// Stop an agent; with `cascade`, every in-memory descendant too.
    /// An unknown id is a zombie DB row in Node, marked stopped by the
    /// caller that owns the agent repository.
    pub fn stop(&self, agent_id: &str, cascade: bool, actor_user_id: Option<&str>) {
        if let Some(agent) = self.get(agent_id) {
            let reason = match actor_user_id {
                Some(actor) => format!("user_stop:{actor}"),
                None if cascade => "cascade_cancelled_from_ancestor".into(),
                None => "system_stop".into(),
            };
            agent.stop(&reason);
        }
        if cascade {
            let children = lock(&self.0.registry).children.remove(agent_id);
            for child in children.into_iter().flatten() {
                self.stop(&child, true, None);
            }
        }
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

    /// Stop every agent of a session.
    #[must_use = "the count/flag reports what was stopped"]
    pub fn stop_session(&self, session_id: &str, actor: Option<&str>) -> usize {
        self.stop_all_of(&self.get_by_session(session_id), actor)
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

    /// Forget finished agents last updated more than `max_age` before `now`.
    /// A removed parent's cascade edges stay while a child is in memory.
    pub fn cleanup(&self, max_age: chrono::TimeDelta, now: DateTime<Utc>) -> usize {
        let mut r = lock(&self.0.registry);
        let removed: HashSet<String> = r
            .agents
            .iter()
            .filter(|(_, a)| {
                let c = a.context();
                c.status.is_terminal() && now - c.updated_at > max_age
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
