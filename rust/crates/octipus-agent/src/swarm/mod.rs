//! Swarm delegation (`src/core/swarm/`): `spawn_child`'s gates, the token
//! pool cascade, the fan-out slot, cascaded cancellation and the mapping of
//! a child's failure onto its result status.
//!
//! Library only. The caller supplies the child's run (an [`crate::Agent`] on
//! the child node's budget) and, through [`SpawnPolicy`], the call graph, the
//! role registry, the result cache and the global/per-user caps; persistence,
//! events, routing and scorers stay with the items that own them.

mod budget;
mod call_graph;
mod errors;
mod policy;

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

use tokio_util::sync::CancellationToken;

pub use budget::{
    AGENT_TOKENS, BUDGET_RESERVE_FRACTION, BUDGET_WARN_FRACTION, InsufficientBudget, LevelDefault,
    LevelDefaults, MIN_CHILD_TOKENS, MIN_RETRY_WALL, NodeBudget, ROOT_TOKENS, SUBAGENT_TOKENS,
    derive_child_budget,
};
pub use call_graph::{
    BriefKey, CallGraph, CallGraphs, Duplicate, GraphNode, build_topic_path, task_fingerprint,
};
pub use errors::{
    ChildError, classify_child_error, is_cancellation_error, is_provider_quota_error,
};
pub use policy::{
    AgentPermit, FILE_CHANGE_TOOLS, FanOutLimiter, RateDecision, RoleRegistry, RoleRule,
    RunningAgents, ScopeContext, SpaceRole, SpaceToolCall, SpawnCache, ToolAction, ToolScope,
    check_user_fan_out, child_tools, clamp_to_role_limits, commenter_may_run, concurrency_refusal,
    is_read_call, personal_only_reason, resolve_child_tools, spawn_refusal, strip_mutating_tools,
    unknown_role_message, without_personal_only_tools, writes_withheld,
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
}

impl ChildResult {
    fn refused(kind: ChildKind, status: ChildStatus, notes: String) -> Self {
        Self {
            node_id: String::new(),
            kind,
            status,
            output: None,
            used_tokens: 0,
            duration_ms: 0,
            notes: Some(notes),
        }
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
    cancel_reason: OnceLock<String>,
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
        Arc::new(Self {
            id: id.into(),
            role: role.into(),
            depth: 0,
            topic_path: topic_path.into(),
            parent: None,
            budget: Mutex::new(NodeBudget::root(defaults)),
            own_spend: AtomicU64::new(0),
            cancel: CancellationToken::new(),
            cancel_reason: OnceLock::new(),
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

    /// Stop this node and every descendant (`AgentManager.stop`, cascade).
    pub fn cancel(&self, reason: &str) {
        let _ = self.cancel_reason.set(reason.to_owned());
        self.cancel.cancel();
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
    parent: &'a SwarmNode,
    child: Arc<SwarmNode>,
    _permit: Option<AgentPermit<'a>>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let spent = self.child.own_spend();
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

    let child = Arc::new(SwarmNode {
        id: req.id.clone(),
        role: req.role.clone(),
        depth: child_depth,
        topic_path,
        parent: Some(Arc::clone(parent)),
        budget: Mutex::new(budget),
        own_spend: AtomicU64::new(0),
        cancel: parent.cancel.child_token(),
        cancel_reason: OnceLock::new(),
    });
    Ok(Slot {
        parent,
        child,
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

/// [`spawn_child`] under the full spawn policy, gates in Node's order:
/// depth, same role, role rules, input guards, call graph (duplicate →
/// `cancelled` with the existing node), fan-out, result cache
/// (`cache_hit`), per-user window (when on), global concurrency, budget
/// cascade with the role's limits. A refusal reserves nothing: no slot, no
/// permit, no fingerprint, and `run` is never called.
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
    run: F,
) -> Result<ChildResult, SpawnFailure>
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = Result<String, ChildError>>,
{
    if let Err(refusal) = pre_gates(parent, &req, brief, policy.roles) {
        return Ok(refusal);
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
                    return Ok(ChildResult {
                        node_id: d.existing_node_id.unwrap_or_default(),
                        kind,
                        status: ChildStatus::Cancelled,
                        output: None,
                        used_tokens: 0,
                        duration_ms: 0,
                        notes: Some(d.parent_notice),
                    });
                }
            }
        }
    };

    {
        let b = parent.lock();
        if b.fan_out_used >= b.fan_out_cap {
            return Ok(fan_out_refusal(parent, &b, kind));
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
        return Ok(hit);
    }
    if let Some(u) = policy.user_fan_out
        && let Some(refusal) =
            check_user_fan_out(u.limiter, u.user_id, u.per_minute, &parent.id, &topic_path).await
    {
        return Ok(refusal);
    }

    let slot = match reserve(parent, &req, topic_path.clone(), defaults, policy) {
        Ok(slot) => slot,
        Err(refusal) => return Ok(refusal),
    };
    let mut registered = reserved.map(|r| {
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
    let result = run_child(parent, &slot, kind, run).await;
    if let Some(r) = registered.as_mut() {
        r.keep = matches!(result.status, ChildStatus::Ok | ChildStatus::CacheHit);
    }
    Ok(result)
}

async fn run_child<F, Fut>(
    parent: &SwarmNode,
    slot: &Slot<'_>,
    kind: ChildKind,
    mut run: F,
) -> ChildResult
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = Result<String, ChildError>>,
{
    let child = &slot.child;
    let started = Instant::now();
    let wall_cap = child.lock().wall_cap;
    let mut provider_retry_used = false;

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
            r = tokio::time::timeout(wall_cap, run(Arc::clone(child))) => r.unwrap_or_else(|_| {
                let elapsed_ms = millis(started.elapsed());
                // The timeout aborts the child's own subtree too.
                child.cancel(&format!("timeout:{elapsed_ms}ms"));
                Err(ChildError::Timeout {
                    agent_id: child.id.clone(),
                    elapsed_ms,
                    cap_ms: millis(wall_cap),
                })
            }),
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
    ChildResult {
        node_id: child.id.clone(),
        kind,
        status,
        output,
        used_tokens,
        duration_ms: millis(started.elapsed()),
        notes,
    }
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
