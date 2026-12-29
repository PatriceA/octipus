//! Swarm delegation (`src/core/swarm/`): `spawn_child`'s gates, the token
//! pool cascade, the fan-out slot, cascaded cancellation and the mapping of
//! a child's failure onto its result status.
//!
//! Library only. The caller supplies the child's run (an [`crate::Agent`] on
//! the child node's budget) and, through [`SpawnPolicy`], the call graph, the
//! role registry, the result cache and the global/per-user caps.
//! [`spawn_child_routed`] adds the attempt ladder (crash retry, lane backup,
//! contract retries), receipts and scorer gates. [`SpawnPolicy::persist`]
//! records each node (`swarm_nodes`, ledger) and publishes its events;
//! [`DetachedChildren`], [`SwarmLedger`] and [`reap_orphaned_swarm_nodes`]
//! carry the detach, restart and orphan lifecycle. Every node runs on an
//! [`ActiveClock`] whose pauses (user waits, awaited/collected children) do
//! not count against its wall-clock cap.

mod attempts;
mod budget;
mod call_graph;
mod clock;
mod detached;
mod errors;
mod ledger;
mod policy;
mod reaper;
mod receipt;
mod routing;
mod scorers;
mod store;
pub(crate) mod worktree;

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use serde_json::json;
use tokio_util::sync::CancellationToken;

pub use attempts::{
    AppliedRoutePolicy, Attempt, AttemptPlan, AttemptRunner, BackupResolver, Fork, ModelChoice,
    Route, SpawnReason, prefer_earlier_attempt, run_attempts,
};
pub use budget::{
    AGENT_TOKENS, BUDGET_RESERVE_FRACTION, BUDGET_WARN_FRACTION, InsufficientBudget, LevelDefault,
    LevelDefaults, MIN_CHILD_TOKENS, MIN_RETRY_WALL, NodeBudget, ROOT_TOKENS, SUBAGENT_TOKENS,
    derive_child_budget,
};
pub use call_graph::{
    BriefKey, CallGraph, CallGraphs, Duplicate, GraphNode, build_topic_path, task_fingerprint,
};
pub use clock::{ActiveClock, PauseGuard};
pub use detached::{
    CLI_QUESTION_TOOL, ChildRequestOpened, ChildUserRequest, DetachedChildren, PendingInfo,
    PendingSummary, RequestHooks, SteerFn, UserRequestKind, describe_user_request,
    format_attempt_history, format_child_result, format_collected_results,
};
pub use errors::{
    ChildError, classify_child_error, is_cancellation_error, is_provider_quota_error,
};
pub use ledger::{
    RECONCILE_REASON, ReconcileAction, ReplayNode, ReplayState, SwarmLedger,
    compute_reconciliation, replay_events,
};
pub use octipus_core::swarm::SwarmConfig;
pub use policy::{
    AgentPermit, FILE_CHANGE_TOOLS, FanOutLimiter, KvFanOutLimiter, RateDecision, RoleRegistry,
    RoleRule, RunningAgents, ScopeContext, SpaceRole, SpaceToolCall, SpawnCache, ToolAction,
    ToolScope, check_user_fan_out, child_tools, clamp_to_role_limits, commenter_may_run,
    concurrency_refusal, is_read_call, personal_only_reason, personal_source_read,
    resolve_child_tools, spawn_refusal, strip_mutating_tools, unknown_role_message,
    without_personal_only_tools, writes_withheld,
};
pub use reaper::{
    Activity, CHECK_INTERVAL, ReapResult, WEDGE_INACTIVITY, Workers, reap_orphaned_swarm_nodes,
    start_at_boot, start_periodic,
};
pub use receipt::{RECEIPT_NOT_CERTIFIED, SideEffectCounters, SwarmReceipt};
pub use routing::{
    ChildRoute, MAX_REASON_CHARS, PreSpawn, PreSpawnRoute, RegistryBackup, Requester, RouteHost,
    RoutedBy, Target, as_lane, canonical_topic, check_model_availability, describe_model,
    is_personal_bindable_topic, personal_row_allowed, resolve_by_name, resolve_by_topic,
    resolve_child_model, route_around_unavailable, route_mismatch_message, route_refusal,
};
pub use scorers::{
    MAX_REGEX_PATTERN_LEN, MAX_SCORER_GATE, NotEvaluated, Scorable, Scorer, ScorerContext,
    ScorerFailure, ScorerHost, ScorerOutcome, ScorerTarget, apply_scorer_verdict,
    derive_code_diff_scorer, derive_schema_scorer, derive_tool_outage_scorer, effective_scorers,
    format_command_output, looks_catastrophic, render_contract_feedback, run_scorers, truncate,
    wants_file_evidence,
};
pub use store::{
    LedgerEvent, LedgerRow, NewNode, NodeRow, NodeUpdate, PgSwarmStore, StoreError, SwarmStore,
    TASK_BRIEF_PREVIEW_MAX, brief_preview, child_result_from_json, child_result_json,
};
pub use worktree::{
    MergeOutcome, Removal, SERVER_GIT_CONFIG, StaleReport, StaleWorktreeResult,
    WORKTREE_BRANCH_PREFIX, WorktreeHandle, WorktreeReport, WorktreeSweep, create_worktree,
    finish_worktree, git_top_level_of, has_lane_worktrees, has_tracked_changes, has_uncommitted,
    inherited_tree_metadata, is_lane_worktree_id, is_valid_worktree_id, is_worktree_live,
    prepare_worktree, reap_stale_worktrees, release_worktree, remove_if_nothing_lost,
    remove_worktree, settle_worktree, worktree_cwd_override, worktrees_root,
};

use crate::{GuardAction, guard_input};

/// `ChildResultStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildStatus {
    Ok,
    Budget,
    Timeout,
    ToolError,
    ProviderError,
    Cancelled,
    Denied,
    ConcurrencyLimit,
    CacheHit,
    ContractFailed,
}

impl ChildStatus {
    /// Node's wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Budget => "budget",
            Self::Timeout => "timeout",
            Self::ToolError => "tool_error",
            Self::ProviderError => "provider_error",
            Self::Cancelled => "cancelled",
            Self::Denied => "denied",
            Self::ConcurrencyLimit => "concurrency_limit",
            Self::CacheHit => "cache_hit",
            Self::ContractFailed => "contract_failed",
        }
    }

    /// `swarm_nodes.status` for this result (`mapChildResultToNodeStatus`).
    #[must_use]
    pub const fn node_status(self) -> &'static str {
        match self {
            Self::Ok => "completed",
            s => s.as_str(),
        }
    }
}

/// `SwarmNodeKind` of a spawned child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildKind {
    Agent,
    Subagent,
}

impl ChildKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Subagent => "subagent",
        }
    }
}

/// `ChildResult`, the fields this library produces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildResult {
    /// Empty when no child ran (a denial).
    pub node_id: String,
    pub kind: ChildKind,
    pub status: ChildStatus,
    /// The child's answer; `None` unless it succeeded.
    pub output: Option<String>,
    /// The child's own billable spend.
    pub used_tokens: u64,
    pub duration_ms: u64,
    pub notes: Option<String>,
    /// Spend of attempts that ran and were thrown away (crash retry, backup,
    /// superseded contract retry); charged to the parent with `used_tokens`.
    pub discarded_tokens: u64,
    /// Built by [`spawn_child_routed`] from the executor's counters.
    pub receipt: Option<SwarmReceipt>,
    /// The scorer gate's verdict, when it ran.
    pub scorer_outcome: Option<ScorerOutcome>,
    pub applied_route_policy: Option<AppliedRoutePolicy>,
    /// The child's own worktree, once settled (`swarm.worktreeIsolation`).
    pub worktree: Option<WorktreeReport>,
    /// `recordAttemptTree`: the worktree the attempt that produced this
    /// result ran in. Only such an `ok` result may merge that worktree.
    pub attempt_tree: Option<std::path::PathBuf>,
    /// `dispatchId`: the handle every attempt of this spawn shares.
    pub dispatch_id: Option<String>,
    /// `attempts`: the `DelegationAttempt` records of this spawn, each a
    /// JSON object in the key order its producer built it (the trail is
    /// shown to the parent as `JSON.stringify` wrote it).
    pub attempts: Vec<serde_json::Value>,
    /// Requests to the user the child had open when a `collect_children`
    /// wait returned before it settled.
    pub user_requests: Vec<ChildUserRequest>,
}

impl ChildResult {
    /// A result with no receipt, gate or discarded attempts.
    #[must_use]
    pub const fn new(
        node_id: String,
        kind: ChildKind,
        status: ChildStatus,
        output: Option<String>,
        used_tokens: u64,
        notes: Option<String>,
    ) -> Self {
        Self {
            node_id,
            kind,
            status,
            output,
            used_tokens,
            duration_ms: 0,
            notes,
            discarded_tokens: 0,
            receipt: None,
            scorer_outcome: None,
            applied_route_policy: None,
            worktree: None,
            attempt_tree: None,
            dispatch_id: None,
            attempts: Vec::new(),
            user_requests: Vec::new(),
        }
    }

    fn refused(kind: ChildKind, status: ChildStatus, notes: String) -> Self {
        Self::new(String::new(), kind, status, None, 0, Some(notes))
    }
}

/// One node of a swarm tree (`AgentNode`): its budget, shared by every
/// sibling spawn running under it, and its cancellation, which reaches all
/// descendants.
#[derive(Debug)]
pub struct SwarmNode {
    pub id: String,
    pub role: String,
    pub depth: u8,
    /// `AgentNode.topicPath`: `parent / topic / subtopic`.
    pub topic_path: String,
    parent: Option<Arc<SwarmNode>>,
    budget: Mutex<NodeBudget>,
    own_spend: AtomicU64,
    cancel: CancellationToken,
    /// What this node's children stop on: `cancel`, or [`Self::cancel_children`].
    children: Mutex<CancellationToken>,
    cancel_reason: OnceLock<String>,
    clock: ActiveClock,
}

impl SwarmNode {
    /// The root of a turn's tree with the configured root pool.
    #[must_use]
    pub fn root(
        id: impl Into<String>,
        role: impl Into<String>,
        defaults: &LevelDefaults,
    ) -> Arc<Self> {
        Self::root_on(id, role, String::new(), defaults)
    }

    /// A root whose turn has a topic path (the call graph's root entry).
    #[must_use]
    pub fn root_on(
        id: impl Into<String>,
        role: impl Into<String>,
        topic_path: impl Into<String>,
        defaults: &LevelDefaults,
    ) -> Arc<Self> {
        let cancel = CancellationToken::new();
        Arc::new(Self {
            id: id.into(),
            role: role.into(),
            depth: 0,
            topic_path: topic_path.into(),
            parent: None,
            budget: Mutex::new(NodeBudget::root(defaults)),
            own_spend: AtomicU64::new(0),
            children: Mutex::new(cancel.child_token()),
            cancel,
            cancel_reason: OnceLock::new(),
            clock: ActiveClock::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, NodeBudget> {
        // Every critical section leaves the budget consistent; a panic in
        // another holder does not invalidate it.
        self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy of the node's budget.
    #[must_use]
    pub fn budget(&self) -> NodeBudget {
        self.lock().clone()
    }

    /// Report the node's own billable spend so far (`getBillableTokens`);
    /// monotonic.
    pub fn record_spend(&self, billable: u64) {
        self.own_spend.fetch_max(billable, Ordering::Relaxed);
    }

    /// The node's own spend as last reported.
    #[must_use]
    pub fn own_spend(&self) -> u64 {
        self.own_spend.load(Ordering::Relaxed)
    }

    /// The node's active wall clock; its worker pauses it while it waits on
    /// the user or on children.
    #[must_use]
    pub const fn clock(&self) -> &ActiveClock {
        &self.clock
    }

    /// Stop this node and every descendant (`AgentManager.stop`, cascade).
    pub fn cancel(&self, reason: &str) {
        let _ = self.cancel_reason.set(reason.to_owned());
        self.cancel.cancel();
    }

    /// Stop the children started so far; this node goes on and may start others.
    pub fn cancel_children(&self) {
        let next = self.cancel.child_token();
        let mut children = self.children.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *children, next).cancel();
    }

    /// The cancellation of a new child.
    fn child_token(&self) -> CancellationToken {
        self.children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .child_token()
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Resolves once this node or an ancestor is cancelled.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// The reason a cancellation reached this node: its own, else the nearest
    /// ancestor's (a worker stops with `String(parent.reason ?? 'Parent stopped')`).
    fn cancel_reason(&self) -> String {
        let mut node = Some(self);
        while let Some(n) = node {
            if let Some(r) = n.cancel_reason.get() {
                return r.clone();
            }
            node = n.parent.as_deref();
        }
        "Parent stopped".to_owned()
    }
}

/// What the parent asked for (`SpawnChildParams`, the fields the gates read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    /// The child's agent id.
    pub id: String,
    pub role: String,
    pub task_brief: String,
}

/// The rest of `SpawnChildParams` and the parent's metadata that the policy
/// gates read. `Default`: no topic, no inherited context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnBrief {
    pub topic: String,
    pub subtopic: String,
    /// `metadata.parentSummary`, input-guarded like the brief.
    pub parent_summary: String,
    /// `readTaskAncestry(metadata)`, each entry input-guarded.
    pub ancestry: Vec<String>,
    /// `inputArtifacts[].ref` (part of the fingerprint).
    pub input_artifacts: Vec<String>,
    pub fork: bool,
    pub expert_id: Option<String>,
    /// `await` pauses the parent's clock for the child's run; `detach` runs
    /// it through [`DetachedChildren`].
    pub mode: SpawnMode,
}

/// `SpawnChildParams.mode` (`swarm_nodes.spawn_mode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpawnMode {
    #[default]
    Await,
    Detach,
}

impl SpawnMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Await => "await",
            Self::Detach => "detach",
        }
    }
}

/// The per-user fan-out window to consult. Node ships the adapter
/// (`checkUserFanOutBudget`) but no spawn path calls it, so the runtime
/// leaves this off for parity until that changes.
#[derive(Clone, Copy)]
pub struct UserFanOut<'a> {
    pub limiter: &'a dyn FanOutLimiter,
    pub user_id: &'a str,
    /// `swarm.perUserSpawnsPerMinute`.
    pub per_minute: u32,
}

/// The live policy a spawn runs under. `Default` applies none of these gates
/// (item #43's bounded behaviour); the runtime passes all but `user_fan_out`.
#[derive(Clone, Copy, Default)]
pub struct SpawnPolicy<'a> {
    /// `getCallGraph(parent.rootSessionId)`; also scopes the cache.
    pub graph: Option<&'a CallGraph>,
    /// `ROLE_CONFIGS` for the runtime role rules and limits.
    pub roles: Option<&'a RoleRegistry>,
    /// Consulted only with a graph (it supplies session and brief hash).
    pub cache: Option<&'a dyn SpawnCache>,
    /// The process's running agents and `agent.maxConcurrentAgents`.
    pub running: Option<(&'a RunningAgents, usize)>,
    pub user_fan_out: Option<UserFanOut<'a>>,
    /// Record every child node (`swarm_nodes`, ledger) and publish its
    /// events. `None`: in memory only.
    pub persist: Option<Persist<'a>>,
}

/// A `swarm.*` event for the gateway hub (`hub.publishEvent`).
#[derive(Debug, Clone, PartialEq)]
pub struct SwarmEvent {
    /// `swarm.node_spawned` / `swarm.node_completed`.
    pub kind: &'static str,
    /// `swarm:<parent id>`.
    pub source: String,
    pub user_id: Option<String>,
    pub session_id: String,
    pub payload: serde_json::Value,
}

/// Where swarm events go; publishing never fails a spawn.
pub trait SwarmEvents: Send + Sync {
    fn publish(&self, event: SwarmEvent);
}

/// Where and as whom the children of one turn are recorded.
#[derive(Clone, Copy)]
pub struct Persist<'a> {
    pub store: &'a Arc<dyn SwarmStore>,
    /// The turn's root session (a UUID): the ledger run and cache scope.
    pub root_session_id: &'a str,
    pub user_id: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    /// `swarm_nodes.model` of the child.
    pub model: &'a str,
    /// The brief carries an execution plan.
    pub planned: bool,
    pub events: Option<&'a dyn SwarmEvents>,
}

/// What Node throws out of `spawnChild` instead of returning a result: the
/// cache read failing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SpawnFailure(pub String);

/// Holds one of the parent's fan-out slots (and a running-agent permit) and
/// settles the child's spend into the parent's pool when the child ends,
/// however it ends (including the spawn future being dropped).
struct Slot<'a> {
    parent: &'a Arc<SwarmNode>,
    child: Arc<SwarmNode>,
    /// Nodes of later attempts (crash retry, backup, contract retries).
    retries: Mutex<Vec<Arc<SwarmNode>>>,
    /// The derived child budget every attempt node starts from.
    template: NodeBudget,
    _permit: Option<AgentPermit<'a>>,
}

impl Slot<'_> {
    /// A fresh node for a later attempt: same derived budget with the
    /// attempt's caps, a fresh fan-out allowance and clock, under the parent's
    /// cancellation.
    fn retry_node(
        &self,
        id: String,
        tokens_cap: u64,
        wall_cap: std::time::Duration,
    ) -> Arc<SwarmNode> {
        let cancel = self.parent.child_token();
        let node = Arc::new(SwarmNode {
            id,
            role: self.child.role.clone(),
            depth: self.child.depth,
            topic_path: self.child.topic_path.clone(),
            parent: Some(Arc::clone(self.parent)),
            budget: Mutex::new(NodeBudget {
                tokens_cap,
                wall_cap,
                started_at: Instant::now(),
                ..self.template.clone()
            }),
            own_spend: AtomicU64::new(0),
            children: Mutex::new(cancel.child_token()),
            cancel,
            cancel_reason: OnceLock::new(),
            clock: ActiveClock::new(),
        });
        self.retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&node));
        node
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        // Every attempt that ran is charged, surviving or discarded.
        let spent = self
            .retries
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .fold(self.child.own_spend(), |sum, n| {
                sum.saturating_add(n.own_spend())
            });
        let mut b = self.parent.lock();
        b.fan_out_used = b.fan_out_used.saturating_sub(1);
        b.child_tokens_used = b.child_tokens_used.saturating_add(spent);
    }
}

/// A fingerprint `check_spawn` reserved; released on every exit before
/// registration (`denyAndRelease` / `releaseOnThrow`). [`Self::register`]
/// hands it to [`Registered`], the only owner from then on.
struct Reserved<'a> {
    graph: &'a CallGraph,
    fingerprint: String,
}

impl<'a> Reserved<'a> {
    /// Deviation (fix): Node releases the reservation again after the run,
    /// harmless single-threaded. Here a failed child's `Registered` cleanup
    /// and that second release are two lock acquisitions; a retry reserving
    /// the brief in between would lose its reservation to the stale release
    /// and let a third identical spawn through. Consuming the reservation
    /// leaves exactly one cleanup.
    fn register(mut self, mut node: GraphNode) -> Registered<'a> {
        node.brief_hash = std::mem::take(&mut self.fingerprint);
        let node_id = node.id.clone();
        self.graph.register(node);
        Registered {
            graph: self.graph,
            node_id,
            keep: false,
        }
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        if !self.fingerprint.is_empty() {
            self.graph.release_fingerprint(&self.fingerprint);
        }
    }
}

/// A registered child's fingerprint, freed unless the child succeeded, so a
/// corrected retry of a failed, cancelled or dropped spawn is not a duplicate.
struct Registered<'a> {
    graph: &'a CallGraph,
    node_id: String,
    keep: bool,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        if !self.keep {
            self.graph.unregister_fingerprint(&self.node_id);
        }
    }
}

fn denial(parent: &SwarmNode, reason: String) -> ChildResult {
    tracing::warn!(parent_node_id = %parent.id, depth = parent.depth, %reason, "Swarm spawn denied");
    ChildResult::refused(ChildKind::Agent, ChildStatus::Denied, reason)
}

const fn kind_at(depth: u8) -> ChildKind {
    if depth == 1 {
        ChildKind::Agent
    } else {
        ChildKind::Subagent
    }
}

fn fan_out_refusal(parent: &SwarmNode, b: &NodeBudget, kind: ChildKind) -> ChildResult {
    tracing::warn!(parent_node_id = %parent.id, used = b.fan_out_used, cap = b.fan_out_cap, "Swarm fan-out cap reached — refusing spawn");
    ChildResult::refused(
        kind,
        ChildStatus::ConcurrencyLimit,
        format!(
            "fan-out cap ({}) reached: that many children are running at once (not a per-turn limit); wait for one to finish or synthesize with existing results",
            b.fan_out_cap
        ),
    )
}

/// The gates before the call graph, in Node's order: depth, same role,
/// runtime role rules, input guards on the brief and inherited context.
#[allow(clippy::result_large_err)] // the refusal is the result handed back
fn pre_gates(
    parent: &SwarmNode,
    req: &SpawnRequest,
    brief: &SpawnBrief,
    roles: Option<&RoleRegistry>,
) -> Result<(), ChildResult> {
    if parent.depth >= 2 {
        return Err(denial(
            parent,
            format!(
                "spawn_child is not available at depth {} (hard leaf — Subagent cannot spawn children).",
                parent.depth
            ),
        ));
    }
    if parent.role == req.role && parent.depth == 0 {
        return Err(denial(
            parent,
            format!(
                "spawn_child refused: child role '{0}' equals parent role '{1}'. \
                 You ARE the expert for '{0}' — synthesize directly instead of delegating to yourself.",
                req.role, parent.role
            ),
        ));
    }
    if let Some(reason) = roles.and_then(|r| spawn_refusal(r, &parent.role, &req.role)) {
        return Err(denial(parent, format!("spawn_child refused: {reason}")));
    }
    let fields = [
        ("taskBrief".to_owned(), req.task_brief.as_str()),
        ("parentSummary".to_owned(), brief.parent_summary.as_str()),
    ]
    .into_iter()
    .chain(
        brief
            .ancestry
            .iter()
            .enumerate()
            .map(|(i, a)| (format!("ancestry[{i}]"), a.as_str())),
    );
    for (field, value) in fields {
        if value.is_empty() {
            continue;
        }
        let guard = guard_input(value);
        if guard.action == GuardAction::Block {
            return Err(denial(
                parent,
                format!(
                    "spawn_child refused: {field} blocked by input guard ({}){}.",
                    guard.flags.join(", "),
                    guard
                        .block_reason
                        .map(|r| format!(": {r}"))
                        .unwrap_or_default()
                ),
            ));
        }
    }
    Ok(())
}

/// The gates that reserve, under the parent's lock so concurrent siblings can
/// never overrun a cap: fan-out (re-checked), global concurrency, budget
/// cascade + role clamp, then the slot. A refusal leaves no reservation.
#[allow(clippy::result_large_err)] // the refusal is the result handed back
fn reserve<'a>(
    parent: &'a Arc<SwarmNode>,
    req: &SpawnRequest,
    topic_path: String,
    defaults: &LevelDefaults,
    policy: SpawnPolicy<'a>,
) -> Result<Slot<'a>, ChildResult> {
    let child_depth = parent.depth + 1;
    let kind = kind_at(child_depth);
    let mut b = parent.lock();
    if b.fan_out_used >= b.fan_out_cap {
        return Err(fan_out_refusal(parent, &b, kind));
    }
    let permit = match policy.running {
        None => None,
        Some((running, max)) => Some(running.try_enter(max).map_err(|n| {
            tracing::warn!(parent_node_id = %parent.id, running = n, cap = max, "Swarm concurrency limit reached — refusing spawn");
            concurrency_refusal(kind, max)
        })?),
    };
    b.sync_token_usage(parent.own_spend());
    let mut budget = derive_child_budget(&mut b, child_depth, defaults).map_err(|e| {
        tracing::warn!(parent_node_id = %parent.id, available = e.available, minimum = e.minimum, "Swarm spawn refused — parent near token exhaustion");
        ChildResult::refused(kind, ChildStatus::Budget, e.to_string())
    })?;
    if let Some(roles) = policy.roles {
        let (tokens, wall_ms) =
            clamp_to_role_limits(roles, &req.role, budget.tokens_cap, millis(budget.wall_cap));
        budget.tokens_cap = tokens;
        budget.wall_cap = std::time::Duration::from_millis(wall_ms);
    }
    if b.should_warn() {
        tracing::info!(parent_node_id = %parent.id, used = b.tokens_used, cap = b.tokens_cap, "Swarm budget warning");
    }
    b.fan_out_used += 1;
    drop(b);

    let cancel = parent.child_token();
    let child = Arc::new(SwarmNode {
        id: req.id.clone(),
        role: req.role.clone(),
        depth: child_depth,
        topic_path,
        parent: Some(Arc::clone(parent)),
        budget: Mutex::new(budget.clone()),
        own_spend: AtomicU64::new(0),
        children: Mutex::new(cancel.child_token()),
        cancel,
        cancel_reason: OnceLock::new(),
        clock: ActiveClock::new(),
    });
    Ok(Slot {
        parent,
        child,
        retries: Mutex::new(Vec::new()),
        template: budget,
        _permit: permit,
    })
}

fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `SwarmSpawner.spawnChild`, the gates and the run: refuse what the gates
/// refuse, otherwise run `run` on the new child node under its wall-clock cap
/// and its cancellation, retry one non-quota provider error on the same node,
/// and settle the child's spend into the parent's pool.
///
/// `run` receives the child node: it reports its spend with
/// [`SwarmNode::record_spend`] and spawns grandchildren through it.
pub async fn spawn_child<F, Fut>(
    parent: &Arc<SwarmNode>,
    req: SpawnRequest,
    defaults: &LevelDefaults,
    run: F,
) -> ChildResult
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = Result<String, ChildError>>,
{
    spawn_child_with(
        parent,
        req,
        &SpawnBrief::default(),
        defaults,
        SpawnPolicy::default(),
        run,
    )
    .await
    // Unreachable without a cache, the only source of a failure.
    .unwrap_or_else(|e| ChildResult::refused(ChildKind::Agent, ChildStatus::ToolError, e.0))
}

/// A spawn every gate admitted: its slot (fan-out, permit, budget) and its
/// call-graph registration.
struct Admitted<'a> {
    slot: Slot<'a>,
    registered: Option<Registered<'a>>,
    kind: ChildKind,
    life: Option<Life<'a>>,
}

/// What a persisted attempt node is recorded with.
struct Life<'a> {
    persist: Persist<'a>,
    brief_hash: String,
    task_brief: String,
    subtopic: Option<String>,
    expert_id: Option<String>,
    mode: SpawnMode,
}

impl Life<'_> {
    fn emit(&self, parent: &SwarmNode, kind: &'static str, payload: serde_json::Value) {
        if let Some(events) = self.persist.events {
            let mut payload = payload;
            payload["rootSessionId"] = json!(self.persist.root_session_id);
            events.publish(SwarmEvent {
                kind,
                source: format!("swarm:{}", parent.id),
                user_id: self.persist.user_id.map(str::to_owned),
                session_id: self.persist.root_session_id.to_owned(),
                payload,
            });
        }
    }

    /// The child's durable start: its row, then its ledger `spawn`. Either
    /// failing means the child must not run (the row, if written, is
    /// cancelled as `spawn_not_recorded`). The settlement is armed before
    /// the first write, so a spawn dropped mid-start still settles. A
    /// cancellation reaching the child mid-write abandons the writes and
    /// settles the node `cancelled` with its cascade reason.
    async fn start(
        &self,
        parent: &SwarmNode,
        child: &SwarmNode,
        kind: ChildKind,
        retry: bool,
    ) -> Result<Settle, StartError> {
        let p = self.persist;
        let b = child.budget();
        let node = NewNode {
            id: child.id.clone(),
            root_session_id: p.root_session_id.to_owned(),
            user_id: p.user_id.map(str::to_owned),
            workspace_id: p.workspace_id.map(str::to_owned),
            parent_node_id: Some(parent.id.clone()),
            depth: child.depth,
            kind,
            role: child.role.clone(),
            expert_id: self.expert_id.clone(),
            topic_path: child.topic_path.clone(),
            subtopic: self.subtopic.clone(),
            model: p.model.to_owned(),
            token_cap: b.tokens_cap,
            wall_clock_cap_ms: millis(b.wall_cap),
            fan_out_cap: b.fan_out_cap,
            brief_hash: self.brief_hash.clone(),
            task_brief_preview: brief_preview(&self.task_brief),
            spawn_mode: self.mode,
            planned: p.planned,
        };
        // ponytail: a dropped in-flight INSERT may commit after the drop's
        // cancel ran; the reaper's running-older-than sweep is the backstop.
        let mut settle = Settle {
            store: Arc::clone(p.store),
            root: p.root_session_id.to_owned(),
            node: child.id.clone(),
            parent: parent.id.clone(),
            topic_path: child.topic_path.clone(),
            role: child.role.clone(),
            depth: child.depth,
            update: None,
            row_owed: true,
            ledger_owed: true,
        };
        let ledger = SwarmLedger::new(p.store.as_ref(), std::time::Duration::ZERO);
        let writes = async {
            match p.store.create_node(&node).await {
                Ok(()) => ledger
                    .record_spawn(
                        p.root_session_id,
                        &child.id,
                        Some(&parent.id),
                        &child.topic_path,
                        &child.role,
                        child.depth,
                    )
                    .await
                    .map_err(|e| (e, true)),
                Err(e) => Err((e, false)),
            }
        };
        let recorded = tokio::select! {
            biased;
            () = child.cancelled() => {
                // ponytail: an abandoned INSERT may still commit after this
                // settlement; the reaper's running-older-than sweep is the backstop.
                let r = cancelled_result(child, kind);
                // `settle` drops here and writes this terminal, once.
                settle.update = Some(terminal_update(&r));
                return Err(StartError::Cancelled(Box::new(r)));
            }
            r = writes => r,
        };
        if let Err((msg, row_written)) = recorded {
            tracing::error!(error = %msg, child_id = %child.id, parent_node_id = %parent.id, "Could not record the child spawn — aborting it rather than running it unrecorded");
            if row_written
                && let Err(e) = p
                    .store
                    .cancel_if_running(&child.id, "spawn_not_recorded")
                    .await
            {
                tracing::error!(error = %e, child_id = %child.id, "Failed to cancel the unrecorded child node row");
            }
            settle.disarm();
            return Err(StartError::NotRecorded(msg));
        }
        let mut payload = json!({
            "nodeId": child.id,
            "parentNodeId": parent.id,
            "kind": kind.as_str(),
            "depth": child.depth,
            "topicPath": child.topic_path,
            "role": child.role,
            "model": p.model,
            "budget": {
                "tokens": { "cap": b.tokens_cap, "used": 0 },
                "wallClockMs": { "cap": millis(b.wall_cap), "startedAt": iso_at(b.started_at) },
                "fanOut": { "cap": b.fan_out_cap, "used": 0 },
                "depth": b.depth,
            },
            "taskBriefPreview": node.task_brief_preview,
            "retryAttempt": u8::from(retry),
        });
        // `undefined` members are not sent.
        if let Some(expert) = &self.expert_id {
            payload["expertId"] = json!(expert);
        }
        self.emit(parent, "swarm.node_spawned", payload);
        Ok(settle)
    }

    /// The child's terminal: row, ledger, `swarm.node_completed`. Each
    /// write stays owed by `settle` until it completed, so a drop mid-finish
    /// replays what is left with this terminal instead of losing it.
    async fn finish(&self, parent: &SwarmNode, mut settle: Settle, r: &ChildResult) {
        let update = terminal_update(r);
        let (status, error) = (update.status, update.error.clone());
        settle.update = Some(update.clone());
        if let Err(e) = settle.store.update_status(&settle.node, &update).await {
            tracing::error!(error = %e, child_id = %settle.node, "Failed to update swarm_node status");
        }
        settle.row_owed = false;
        SwarmLedger::new(settle.store.as_ref(), std::time::Duration::ZERO)
            .record_terminal(&settle.root, &settle.node, Some(&settle.parent), status)
            .await;
        settle.ledger_owed = false;
        let output: Option<String> = r.output.as_deref().map(|o| {
            let mut units = 0;
            o.chars()
                .take_while(|c| {
                    units += c.len_utf16();
                    units <= 400
                })
                .collect()
        });
        let mut payload = json!({
            "nodeId": settle.node,
            "parentNodeId": parent.id,
            "kind": r.kind.as_str(),
            "depth": settle.depth,
            "topicPath": settle.topic_path,
            "role": settle.role,
            "status": status,
            "usedTokens": r.used_tokens,
            "durationMs": r.duration_ms,
        });
        // `undefined` members are not sent.
        if let Some(o) = output {
            payload["output"] = json!(o);
        }
        if let Some(e) = error {
            payload["error"] = json!(e);
        }
        self.emit(parent, "swarm.node_completed", payload);
    }
}

/// `instant` as `Date.toISOString()`.
fn iso_at(instant: Instant) -> String {
    let at = chrono::Utc::now() - chrono::Duration::from_std(instant.elapsed()).unwrap_or_default();
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The row terminal of a settled attempt.
fn terminal_update(r: &ChildResult) -> NodeUpdate {
    NodeUpdate {
        status: r.status.node_status(),
        tokens_used: r.used_tokens,
        result: Some(child_result_json(r)),
        error: (r.status != ChildStatus::Ok)
            .then(|| r.notes.clone())
            .flatten(),
    }
}

/// Why [`Life::start`] did not hand back a running settlement.
enum StartError {
    /// A durable-start write failed: the child is refused.
    NotRecorded(String),
    /// The child was cancelled mid-start; this is its result.
    Cancelled(Box<ChildResult>),
}

/// The result of a child a cancellation reached before it ran.
fn cancelled_result(child: &SwarmNode, kind: ChildKind) -> ChildResult {
    let e = ChildError::Cascaded {
        agent_id: child.id.clone(),
        reason: Some(child.cancel_reason()),
    };
    ChildResult::new(
        child.id.clone(),
        kind,
        classify_child_error(&e),
        None,
        0,
        Some(e.to_string()),
    )
}

/// A node not yet settled. Dropped while a write is still owed (the spawn
/// future was dropped mid-start, mid-run or mid-finish), it performs the
/// owed writes on the runtime, once: the row (the terminal `update` when
/// finish had reached it, else `cancelled` if still running), then the
/// ledger terminal.
struct Settle {
    store: Arc<dyn SwarmStore>,
    root: String,
    node: String,
    parent: String,
    topic_path: String,
    role: String,
    depth: u8,
    update: Option<NodeUpdate>,
    row_owed: bool,
    ledger_owed: bool,
}

impl Settle {
    const fn disarm(&mut self) {
        self.row_owed = false;
        self.ledger_owed = false;
    }
}

/// `error` of a node whose spawn future was dropped before it settled.
pub const SPAWN_DROPPED: &str = "Spawn dropped before the child settled";

impl Drop for Settle {
    fn drop(&mut self) {
        if !self.row_owed && !self.ledger_owed {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::error!(child_id = %self.node, "Swarm node dropped outside a runtime — left running for the reaper");
            return;
        };
        let store = Arc::clone(&self.store);
        let (root, node, parent) = (
            std::mem::take(&mut self.root),
            std::mem::take(&mut self.node),
            std::mem::take(&mut self.parent),
        );
        let (update, row, ledger) = (self.update.take(), self.row_owed, self.ledger_owed);
        rt.spawn(async move {
            if row {
                let written = match &update {
                    Some(u) => store.update_status(&node, u).await.map(|()| true),
                    None => store.cancel_if_running(&node, SPAWN_DROPPED).await,
                };
                if let Err(e) = written {
                    tracing::error!(error = %e, child_id = %node, "Failed to settle a dropped swarm node");
                }
            }
            if ledger {
                let status = update.as_ref().map_or("cancelled", |u| u.status);
                SwarmLedger::new(store.as_ref(), std::time::Duration::ZERO)
                    .record_terminal(&root, &node, Some(&parent), status)
                    .await;
            }
        });
    }
}

impl Admitted<'_> {
    /// A successful child keeps its fingerprint; anything else frees it.
    fn settle(mut self, result: &ChildResult) {
        if let Some(r) = self.registered.as_mut() {
            r.keep = matches!(result.status, ChildStatus::Ok | ChildStatus::CacheHit);
        }
    }
}

/// The gates of a spawn in Node's order: depth, same role, role rules, input
/// guards, call graph (duplicate → `cancelled` with the existing node),
/// fan-out, result cache (`cache_hit`), per-user window (when on), global
/// concurrency, budget cascade with the role's limits. `Ok(Err(result))` is
/// a refusal, which reserves nothing.
async fn admit<'a>(
    parent: &'a Arc<SwarmNode>,
    req: &SpawnRequest,
    brief: &SpawnBrief,
    defaults: &LevelDefaults,
    policy: SpawnPolicy<'a>,
) -> Result<Result<Admitted<'a>, ChildResult>, SpawnFailure> {
    if let Err(refusal) = pre_gates(parent, req, brief, policy.roles) {
        return Ok(Err(refusal));
    }
    let kind = kind_at(parent.depth + 1);
    let topic_path = build_topic_path(&parent.topic_path, &brief.topic, &brief.subtopic);

    let reserved = match policy.graph {
        None => None,
        Some(graph) => {
            graph.register_root(&parent.id, &parent.topic_path, &parent.role);
            let key = BriefKey {
                topic_path: &topic_path,
                task_brief: &req.task_brief,
                input_artifacts: &brief.input_artifacts,
                fork: brief.fork,
            };
            match graph.check_spawn(&parent.id, &key) {
                Ok(fingerprint) => Some(Reserved { graph, fingerprint }),
                Err(d) => {
                    tracing::info!(parent_node_id = %parent.id, topic_path = %d.topic_path, existing = ?d.existing_node_id, "Swarm duplicate spawn rejected");
                    return Ok(Err(ChildResult::new(
                        d.existing_node_id.unwrap_or_default(),
                        kind,
                        ChildStatus::Cancelled,
                        None,
                        0,
                        Some(d.parent_notice),
                    )));
                }
            }
        }
    };

    {
        let b = parent.lock();
        if b.fan_out_used >= b.fan_out_cap {
            return Ok(Err(fan_out_refusal(parent, &b, kind)));
        }
    }
    if let (Some(cache), Some(r)) = (policy.cache, &reserved)
        && let Some(mut hit) = cache
            .lookup(&r.graph.root_session_id, &r.fingerprint)
            .await
            .map_err(SpawnFailure)?
    {
        tracing::info!(parent_node_id = %parent.id, cached_node_id = %hit.node_id, brief_hash = %r.fingerprint, %topic_path, "Swarm cache hit — skipping spawn");
        hit.status = ChildStatus::CacheHit;
        return Ok(Err(hit));
    }
    if let Some(u) = policy.user_fan_out
        && let Some(refusal) =
            check_user_fan_out(u.limiter, u.user_id, u.per_minute, &parent.id, &topic_path).await
    {
        return Ok(Err(refusal));
    }

    let slot = match reserve(parent, req, topic_path.clone(), defaults, policy) {
        Ok(slot) => slot,
        Err(refusal) => return Ok(Err(refusal)),
    };
    let brief_hash = reserved.as_ref().map_or_else(
        || {
            task_fingerprint(&BriefKey {
                topic_path: &topic_path,
                task_brief: &req.task_brief,
                input_artifacts: &brief.input_artifacts,
                fork: brief.fork,
            })
        },
        |r| r.fingerprint.clone(),
    );
    let life = policy.persist.map(|persist| Life {
        persist,
        brief_hash,
        task_brief: req.task_brief.clone(),
        subtopic: (!brief.subtopic.is_empty()).then(|| brief.subtopic.clone()),
        expert_id: brief.expert_id.clone(),
        mode: brief.mode,
    });
    let registered = reserved.map(|r| {
        r.register(GraphNode {
            id: req.id.clone(),
            parent_node_id: Some(parent.id.clone()),
            topic_path,
            role: req.role.clone(),
            brief_hash: String::new(),
            expert_id: brief.expert_id.clone(),
            escalation_used: false,
        })
    });
    Ok(Ok(Admitted {
        slot,
        registered,
        kind,
        life,
    }))
}

/// [`spawn_child`] under the full spawn policy (see [`admit`] for the gates
/// and their order). A refusal reserves nothing: no slot, no permit, no
/// fingerprint, and `run` is never called.
///
/// # Errors
///
/// The cache read failed (Node throws out of `spawnChild`).
pub async fn spawn_child_with<F, Fut>(
    parent: &Arc<SwarmNode>,
    req: SpawnRequest,
    brief: &SpawnBrief,
    defaults: &LevelDefaults,
    policy: SpawnPolicy<'_>,
    mut run: F,
) -> Result<ChildResult, SpawnFailure>
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = Result<String, ChildError>>,
{
    let admitted = match admit(parent, &req, brief, defaults, policy).await? {
        Ok(a) => a,
        Err(refusal) => return Ok(refusal),
    };
    // The awaited child's run is not the parent's work (`onDelegationPause`).
    let _paused = (brief.mode == SpawnMode::Await).then(|| parent.clock.pause());
    let (result, _) = run_child(
        parent,
        &admitted.slot.child,
        admitted.kind,
        admitted.life.as_ref(),
        |n| {
            let run = run(n);
            async move {
                AttemptOutcome {
                    result: run.await,
                    counters: None,
                }
            }
        },
    )
    .await;
    admitted.settle(&result);
    Ok(result)
}

/// What one run of a child's worker produced.
#[derive(Debug)]
pub struct AttemptOutcome {
    /// The answer, or why the run failed.
    pub result: Result<String, ChildError>,
    /// The executor's side-effect counters; `None` when the worker exposes
    /// none (a CLI worker), which the receipt reports as unavailable.
    pub counters: Option<SideEffectCounters>,
}

/// The routing, retry and gate inputs of [`spawn_child_routed`]. The token
/// and wall caps come from the budget the gates derive.
pub struct Routing<'a> {
    pub model: ModelChoice,
    pub route: Route,
    pub reason: SpawnReason,
    pub requested_model: String,
    pub lane: String,
    pub allow_backup: bool,
    pub backup: Option<&'a dyn BackupResolver>,
    pub message: String,
    pub contract_retries: u32,
    /// Set for a fork spawn: see [`Fork`].
    pub fork: Option<Fork>,
    /// The gate, usually [`effective_scorers`].
    pub scorers: Vec<Scorer>,
    /// Measure the workspace diff for the gate ([`wants_file_evidence`]).
    pub wants_file_evidence: bool,
    pub scorer_host: Option<&'a dyn ScorerHost>,
}

/// [`spawn_child_with`] plus the attempt ladder: each attempt runs on its
/// own node (the first on the admitted child) with the provider retry, gets
/// a receipt from its counters and, when `ok`, the scorer gate; a failed gate
/// is `contract_failed`. See [`run_attempts`] for the crash retry, the lane
/// backup and the contract retries. The fan-out slot is held across every
/// attempt and every attempt's spend is charged to the parent, including
/// when the spawn future is dropped mid-ladder.
///
/// `run` receives the attempt's node and the attempt (model, route,
/// message, caps).
///
/// # Errors
///
/// The cache read failed (Node throws out of `spawnChild`).
pub async fn spawn_child_routed<F, Fut>(
    parent: &Arc<SwarmNode>,
    req: SpawnRequest,
    brief: &SpawnBrief,
    defaults: &LevelDefaults,
    policy: SpawnPolicy<'_>,
    routing: Routing<'_>,
    run: F,
) -> Result<ChildResult, SpawnFailure>
where
    F: FnMut(Arc<SwarmNode>, &Attempt) -> Fut,
    Fut: Future<Output = AttemptOutcome>,
{
    let admitted = match admit(parent, &req, brief, defaults, policy).await? {
        Ok(a) => a,
        Err(refusal) => return Ok(refusal),
    };
    let _paused = (brief.mode == SpawnMode::Await).then(|| parent.clock.pause());
    let budget = admitted.slot.child.budget();
    let plan = AttemptPlan {
        model: routing.model.clone(),
        route: routing.route,
        reason: routing.reason,
        requested_model: routing.requested_model.clone(),
        lane: routing.lane.clone(),
        allow_backup: routing.allow_backup,
        backup: routing.backup,
        message: routing.message.clone(),
        tokens_cap: budget.tokens_cap,
        wall_cap: budget.wall_cap,
        started: budget.started_at,
        contract_retries: routing.contract_retries,
        fork: routing.fork.clone(),
    };
    let mut runner = Routed {
        parent,
        admitted: &admitted,
        routing: &routing,
        run,
        attempts: 0,
    };
    let result = run_attempts(parent, &plan, &mut runner).await;
    admitted.settle(&result);
    Ok(result)
}

struct Routed<'a, 'r, F> {
    parent: &'a Arc<SwarmNode>,
    admitted: &'r Admitted<'a>,
    routing: &'r Routing<'r>,
    run: F,
    attempts: u32,
}

impl<F, Fut> AttemptRunner for Routed<'_, '_, F>
where
    F: FnMut(Arc<SwarmNode>, &Attempt) -> Fut,
    Fut: Future<Output = AttemptOutcome>,
{
    async fn attempt(&mut self, attempt: Attempt) -> ChildResult {
        let slot = &self.admitted.slot;
        let node = if attempt.new_node {
            self.attempts += 1;
            // ponytail: derived ids; the gateway item mints Node's UUIDs.
            let id = format!("{}-retry{}", slot.child.id, self.attempts);
            slot.retry_node(id, attempt.tokens_cap, attempt.wall_cap)
        } else {
            Arc::clone(&slot.child)
        };
        // Before the first attempt that measures the tree; later attempts
        // reuse that snapshot (the host keeps it).
        if self.routing.wants_file_evidence
            && let Some(host) = self.routing.scorer_host
        {
            host.baseline().await;
        }
        let run = &mut self.run;
        let (kind, life) = (self.admitted.kind, self.admitted.life.as_ref());
        // The row (what the result cache reads) and the terminal events are
        // written only after the receipt and the gate: a gate-rejected
        // output must persist as `contract_failed`, never as `completed`.
        let (mut result, counters, settle) =
            match begin(self.parent, &node, kind, life, attempt.new_node).await {
                Ok(settle) => {
                    let (r, c) =
                        Box::pin(run_node(self.parent, &node, kind, |n| run(n, &attempt))).await;
                    (r, c, settle)
                }
                Err(refusal) => (*refusal, None, None),
            };
        let cap = node.budget().tokens_cap;
        result.receipt = Some(SwarmReceipt::build(
            &result.node_id,
            result.kind,
            result.status,
            counters,
            (result.used_tokens, cap),
            result.duration_ms,
        ));
        if result.status == ChildStatus::Ok && !self.routing.scorers.is_empty() {
            self.gate(&mut result).await;
        }
        end(self.parent, life, settle, &result).await;
        result
    }
}

impl<F> Routed<'_, '_, F> {
    /// The scorer gate on an `ok` attempt.
    async fn gate(&self, result: &mut ChildResult) {
        let host = self.routing.scorer_host;
        let files_touched = match host {
            Some(h) if self.routing.wants_file_evidence => h.files_touched().await,
            _ => None,
        };
        let outcome = run_scorers(
            &self.routing.scorers,
            Scorable {
                output: result.output.as_deref(),
                notes: result.notes.as_deref(),
                receipt: result.receipt.as_ref(),
            },
            ScorerContext {
                files_touched,
                deadline: None,
                host,
            },
        )
        .await;
        let (failed, notes) = apply_scorer_verdict(&outcome, result.notes.as_deref());
        result.notes = notes;
        if failed {
            tracing::info!(parent_node_id = %self.parent.id, child_id = %result.node_id, failures = outcome.failures.len(), "Swarm child failed scorer gate — marking contract_failed");
            result.status = ChildStatus::ContractFailed;
            if let Some(r) = result.receipt.as_mut() {
                r.status = ChildStatus::ContractFailed;
            }
        }
        result.scorer_outcome = Some(outcome);
    }
}

/// One attempt on `child`: the run under its wall-clock cap and its
/// cancellation, with one same-node retry of a non-quota provider error.
async fn run_child<F, Fut>(
    parent: &SwarmNode,
    child: &Arc<SwarmNode>,
    kind: ChildKind,
    life: Option<&Life<'_>>,
    run: F,
) -> (ChildResult, Option<SideEffectCounters>)
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = AttemptOutcome>,
{
    let settle = match begin(parent, child, kind, life, false).await {
        Ok(s) => s,
        Err(refusal) => return (*refusal, None),
    };
    let (result, counters) = Box::pin(run_node(parent, child, kind, run)).await;
    end(parent, life, settle, &result).await;
    (result, counters)
}

/// The persisted start of one attempt: `Ok(None)` without persistence,
/// `Err` the refusal returned instead of running it.
async fn begin(
    parent: &SwarmNode,
    child: &SwarmNode,
    kind: ChildKind,
    life: Option<&Life<'_>>,
    retry: bool,
) -> Result<Option<Settle>, Box<ChildResult>> {
    let Some(life) = life else {
        return Ok(None);
    };
    let started = Instant::now();
    Box::pin(life.start(parent, child, kind, retry))
        .await
        .map(Some)
        .map_err(|e| {
            let mut r = match e {
                StartError::Cancelled(r) => *r,
                // Empty id like every pre-run failure; `denied`, not
                // `tool_error`, so no crash/backup attempt hits the same write.
                StartError::NotRecorded(msg) => ChildResult::refused(
                    kind,
                    ChildStatus::Denied,
                    format!("Spawn could not be recorded: {msg}"),
                ),
            };
            r.duration_ms = millis(started.elapsed());
            Box::new(r)
        })
}

/// The persisted terminal of an attempt [`begin`] started.
async fn end(parent: &SwarmNode, life: Option<&Life<'_>>, settle: Option<Settle>, r: &ChildResult) {
    if let (Some(life), Some(settle)) = (life, settle) {
        Box::pin(life.finish(parent, settle, r)).await;
    }
}

/// [`run_child`] without persistence.
async fn run_node<F, Fut>(
    parent: &SwarmNode,
    child: &Arc<SwarmNode>,
    kind: ChildKind,
    mut run: F,
) -> (ChildResult, Option<SideEffectCounters>)
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = AttemptOutcome>,
{
    let started = Instant::now();
    let wall_cap = child.lock().wall_cap;
    let mut provider_retry_used = false;
    let mut counters = None;

    let cascaded = || {
        Err(ChildError::Cascaded {
            agent_id: child.id.clone(),
            reason: Some(child.cancel_reason()),
        })
    };
    let outcome = loop {
        // Check before `run` builds the worker: a stopped parent must not
        // start one (select! would construct it before picking a branch).
        if child.is_cancelled() {
            break cascaded();
        }
        let attempt = tokio::select! {
            biased;
            () = child.cancelled() => cascaded(),
            out = run(Arc::clone(child)) => {
                counters = out.counters;
                out.result
            },
            // Active time only: waits on the user or on children are paused.
            // Cumulative over the same-node provider retry, as Node's clock.
            () = child.clock.expired(wall_cap) => {
                let elapsed_ms = millis(child.clock.active());
                // The timeout aborts the child's own subtree too.
                child.cancel(&format!("timeout:{elapsed_ms}ms"));
                Err(ChildError::Timeout {
                    agent_id: child.id.clone(),
                    elapsed_ms,
                    cap_ms: millis(wall_cap),
                })
            },
        };
        match attempt {
            Err(e)
                if !provider_retry_used
                    && classify_child_error(&e) == ChildStatus::ProviderError
                    && !is_provider_quota_error(&e) =>
            {
                provider_retry_used = true;
                tracing::warn!(parent_node_id = %parent.id, child_id = %child.id, error = %e, "Swarm child provider_error — retrying on same node");
            }
            other => break other,
        }
    };

    let used_tokens = child.own_spend();
    let (status, output, notes) = match outcome {
        Ok(text) => (ChildStatus::Ok, Some(text), None),
        Err(e) => {
            let status = classify_child_error(&e);
            if status == ChildStatus::Cancelled || is_cancellation_error(&e) {
                tracing::info!(parent_node_id = %parent.id, child_id = %child.id, status = status.as_str(), reason = %e, "Swarm child cancelled");
            } else {
                tracing::warn!(parent_node_id = %parent.id, child_id = %child.id, status = status.as_str(), error = %e, "Swarm child failed");
            }
            (status, None, Some(e.to_string()))
        }
    };
    let mut result = ChildResult::new(child.id.clone(), kind, status, output, used_tokens, notes);
    result.duration_ms = millis(started.elapsed());
    (result, counters)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str) -> GraphNode {
        GraphNode {
            id: id.to_owned(),
            parent_node_id: Some("p".to_owned()),
            topic_path: "root/x".to_owned(),
            role: "research".to_owned(),
            brief_hash: String::new(),
            expert_id: None,
            escalation_used: false,
        }
    }

    /// Review #69: A fails and frees its brief, B reserves the same brief and
    /// stays pending, then A's remaining cleanup runs. B must stay protected.
    #[test]
    fn failed_child_cleanup_cannot_free_a_pending_retrys_reservation() {
        let graph = CallGraph::new("s");
        graph.register_root("p", "root", "general");
        let key = BriefKey {
            topic_path: "root/x",
            task_brief: "same work",
            input_artifacts: &[],
            fork: false,
        };
        let reserve = || {
            graph.check_spawn("p", &key).map(|fingerprint| Reserved {
                graph: &graph,
                fingerprint,
            })
        };

        let a = reserve().unwrap().register(node("a"));
        assert_eq!(graph.counts(), (2, 1));
        drop(a); // failed/cancelled: the only cleanup A has
        let b = reserve().unwrap();
        assert!(
            reserve().is_err(),
            "third spawn must be refused while B is pending"
        );
        drop(b);
        assert!(reserve().is_ok(), "B's own release still frees the brief");
    }
}
