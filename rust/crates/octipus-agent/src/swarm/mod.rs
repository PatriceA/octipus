//! Swarm delegation (`src/core/swarm/`): `spawn_child`'s gates, the token
//! pool cascade, the fan-out slot, cascaded cancellation and the mapping of
//! a child's failure onto its result status.
//!
//! Library only. The caller supplies the child's run (an [`crate::Agent`] on
//! the child node's budget), so persistence, events, the call graph, the
//! spawn cache, routing and scorers stay with the items that own them.

mod budget;
mod errors;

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
pub use errors::{
    ChildError, classify_child_error, is_cancellation_error, is_provider_quota_error,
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
        Arc::new(Self {
            id: id.into(),
            role: role.into(),
            depth: 0,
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

/// Holds one of the parent's fan-out slots and settles the child's spend
/// into the parent's pool when the child ends, however it ends (including
/// the spawn future being dropped).
struct Slot<'a> {
    parent: &'a SwarmNode,
    child: Arc<SwarmNode>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let spent = self.child.own_spend();
        let mut b = self.parent.lock();
        b.fan_out_used = b.fan_out_used.saturating_sub(1);
        b.child_tokens_used = b.child_tokens_used.saturating_add(spent);
    }
}

fn denial(parent: &SwarmNode, reason: String) -> ChildResult {
    tracing::warn!(parent_node_id = %parent.id, depth = parent.depth, %reason, "Swarm spawn denied");
    ChildResult::refused(ChildKind::Agent, ChildStatus::Denied, reason)
}

/// Gates and reservation, in Node's order: depth, same role, input guard,
/// fan-out, budget cascade. The fan-out check, the pool sync, the derivation
/// and the reservation share one lock, so concurrent siblings can never
/// overrun the cap.
fn admit<'a>(
    parent: &'a Arc<SwarmNode>,
    req: &SpawnRequest,
    defaults: &LevelDefaults,
) -> Result<Slot<'a>, ChildResult> {
    if parent.depth >= 2 {
        return Err(denial(
            parent,
            format!(
                "spawn_child is not available at depth {} (hard leaf — Subagent cannot spawn children).",
                parent.depth
            ),
        ));
    }
    let child_depth = parent.depth + 1;
    let kind = if child_depth == 1 {
        ChildKind::Agent
    } else {
        ChildKind::Subagent
    };
    if parent.role == req.role && child_depth == 1 {
        return Err(denial(
            parent,
            format!(
                "spawn_child refused: child role '{0}' equals parent role '{1}'. \
                 You ARE the expert for '{0}' — synthesize directly instead of delegating to yourself.",
                req.role, parent.role
            ),
        ));
    }
    let guard = guard_input(&req.task_brief);
    if guard.action == GuardAction::Block {
        return Err(denial(
            parent,
            format!(
                "spawn_child refused: taskBrief blocked by input guard ({}){}.",
                guard.flags.join(", "),
                guard
                    .block_reason
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ),
        ));
    }

    let mut b = parent.lock();
    if b.fan_out_used >= b.fan_out_cap {
        tracing::warn!(parent_node_id = %parent.id, used = b.fan_out_used, cap = b.fan_out_cap, "Swarm fan-out cap reached — refusing spawn");
        return Err(ChildResult::refused(
            kind,
            ChildStatus::ConcurrencyLimit,
            format!(
                "fan-out cap ({}) reached: that many children are running at once (not a per-turn limit); wait for one to finish or synthesize with existing results",
                b.fan_out_cap
            ),
        ));
    }
    b.sync_token_usage(parent.own_spend());
    let budget = derive_child_budget(&mut b, child_depth, defaults).map_err(|e| {
        tracing::warn!(parent_node_id = %parent.id, available = e.available, minimum = e.minimum, "Swarm spawn refused — parent near token exhaustion");
        ChildResult::refused(kind, ChildStatus::Budget, e.to_string())
    })?;
    if b.should_warn() {
        tracing::info!(parent_node_id = %parent.id, used = b.tokens_used, cap = b.tokens_cap, "Swarm budget warning");
    }
    b.fan_out_used += 1;
    drop(b);

    let child = Arc::new(SwarmNode {
        id: req.id.clone(),
        role: req.role.clone(),
        depth: child_depth,
        parent: Some(Arc::clone(parent)),
        budget: Mutex::new(budget),
        own_spend: AtomicU64::new(0),
        cancel: parent.cancel.child_token(),
        cancel_reason: OnceLock::new(),
    });
    Ok(Slot { parent, child })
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
    mut run: F,
) -> ChildResult
where
    F: FnMut(Arc<SwarmNode>) -> Fut,
    Fut: Future<Output = Result<String, ChildError>>,
{
    let slot = match admit(parent, &req, defaults) {
        Ok(slot) => slot,
        Err(refusal) => return refusal,
    };
    let child = &slot.child;
    let kind = if child.depth == 1 {
        ChildKind::Agent
    } else {
        ChildKind::Subagent
    };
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
