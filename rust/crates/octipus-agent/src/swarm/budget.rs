//! Per-node budget envelope and the token-pool cascade
//! (`src/core/swarm/types.ts`, `src/core/swarm/spawn-budget.ts`).

use std::time::{Duration, Instant};

pub use octipus_core::swarm::{AGENT_TOKENS, ROOT_TOKENS, SUBAGENT_TOKENS};

/// Fraction of the parent's cap kept back for its own synthesis.
pub const BUDGET_RESERVE_FRACTION: f64 = 0.1;
/// Pool consumption at which a node warns it is running out.
pub const BUDGET_WARN_FRACTION: f64 = (1.0 - BUDGET_RESERVE_FRACTION) * 0.75;
/// Below this a child is refused rather than started into its own cap.
pub const MIN_CHILD_TOKENS: i64 = 4_000;
/// Least wall clock worth starting a corrective retry with.
pub const MIN_RETRY_WALL: Duration = Duration::from_secs(30);

pub use octipus_core::swarm::{LevelDefault, LevelDefaults};

/// `NodeBudget`. Token counts are the pool's spend unit (billable tokens).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeBudget {
    pub tokens_cap: u64,
    pub tokens_used: u64,
    pub wall_cap: Duration,
    pub started_at: Instant,
    pub fan_out_cap: u32,
    pub fan_out_used: u32,
    pub depth: u8,
    /// Sum of every returned child's spend (surviving plus discarded attempts).
    pub child_tokens_used: u64,
}

impl NodeBudget {
    /// `createRootBudget`.
    #[must_use]
    pub fn root(defaults: &LevelDefaults) -> Self {
        Self::fresh(defaults.root, 0)
    }

    fn fresh(d: LevelDefault, depth: u8) -> Self {
        Self {
            tokens_cap: d.tokens,
            tokens_used: 0,
            wall_cap: d.wall,
            started_at: Instant::now(),
            fan_out_cap: d.fan_out,
            fan_out_used: 0,
            depth,
            child_tokens_used: 0,
        }
    }

    /// `syncParentTokenUsage`: `used` becomes own spend plus children's,
    /// never lower than it was.
    pub fn sync_token_usage(&mut self, own_spend: u64) {
        self.tokens_used = self
            .tokens_used
            .max(own_spend.saturating_add(self.child_tokens_used));
    }

    /// `shouldWarnBudget`: a zero cap (never derived) never warns.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn should_warn(&self) -> bool {
        self.tokens_cap > 0
            && self.tokens_used as f64 >= self.tokens_cap as f64 * BUDGET_WARN_FRACTION
    }
}

/// `InsufficientBudgetError`: the parent's pool cannot fund a child.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "Insufficient token budget for child spawn: {available} available, {minimum} minimum required. \
     Parent is near token exhaustion — finalize with existing results instead of spawning."
)]
pub struct InsufficientBudget {
    /// May be negative: remaining minus the reserve.
    pub available: i64,
    pub minimum: i64,
}

/// `deriveChildBudget`: the child's envelope from the parent's pool.
///
/// The parent's cap follows a raised config default (never a lowered one).
/// The child's tokens are `min(level default, remaining − ⌈10 % of cap⌉)`;
/// its wall clock is the full level default (waiting does not count against
/// the parent).
///
/// # Errors
/// [`InsufficientBudget`] when the child would get fewer than
/// [`MIN_CHILD_TOKENS`].
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
pub fn derive_child_budget(
    parent: &mut NodeBudget,
    child_depth: u8,
    defaults: &LevelDefaults,
) -> Result<NodeBudget, InsufficientBudget> {
    let d = defaults.get(child_depth);
    parent.tokens_cap = parent.tokens_cap.max(defaults.get(parent.depth).tokens);
    let cap = parent.tokens_cap as i64;
    let remaining = (cap - parent.tokens_used as i64).max(0);
    let reserve = (cap as f64 * BUDGET_RESERVE_FRACTION).ceil() as i64;
    let token_cap = (d.tokens as i64).min(remaining - reserve);
    if token_cap < MIN_CHILD_TOKENS {
        return Err(InsufficientBudget {
            available: token_cap,
            minimum: MIN_CHILD_TOKENS,
        });
    }
    let mut child = NodeBudget::fresh(d, child_depth);
    child.tokens_cap = token_cap as u64;
    Ok(child)
}
