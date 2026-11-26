//! Per-node budget envelope and the token-pool cascade
//! (`src/core/swarm/types.ts`, `src/core/swarm/spawn-budget.ts`).

use std::time::{Duration, Instant};

/// `TOKEN_BUDGET_DEFAULTS` (`src/shared/token-budget-defaults.ts`), swarm part.
pub const ROOT_TOKENS: u64 = 2_000_000;
pub const AGENT_TOKENS: u64 = 800_000;
pub const SUBAGENT_TOKENS: u64 = 300_000;

/// Fraction of the parent's cap kept back for its own synthesis.
pub const BUDGET_RESERVE_FRACTION: f64 = 0.1;
/// Pool consumption at which a node warns it is running out.
pub const BUDGET_WARN_FRACTION: f64 = (1.0 - BUDGET_RESERVE_FRACTION) * 0.75;
/// Below this a child is refused rather than started into its own cap.
pub const MIN_CHILD_TOKENS: i64 = 4_000;
/// Least wall clock worth starting a corrective retry with.
pub const MIN_RETRY_WALL: Duration = Duration::from_secs(30);

/// One depth's envelope (`swarm.levelDefaults.<root|agent|subagent>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelDefault {
    pub tokens: u64,
    pub wall: Duration,
    pub fan_out: u32,
    pub max_pending_detached: u32,
}

/// `swarm.levelDefaults`; `Default` is Node's `src/config/defaults.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelDefaults {
    pub root: LevelDefault,
    pub agent: LevelDefault,
    pub subagent: LevelDefault,
}

impl Default for LevelDefaults {
    fn default() -> Self {
        let hour = Duration::from_hours(1);
        Self {
            root: LevelDefault {
                tokens: ROOT_TOKENS,
                wall: hour * 10,
                fan_out: 6,
                max_pending_detached: 6,
            },
            agent: LevelDefault {
                tokens: AGENT_TOKENS,
                wall: hour,
                fan_out: 4,
                max_pending_detached: 3,
            },
            subagent: LevelDefault {
                tokens: SUBAGENT_TOKENS,
                wall: hour,
                fan_out: 0,
                max_pending_detached: 0,
            },
        }
    }
}

impl LevelDefaults {
    /// `getLevelDefault(depth)`; depths past 2 read as subagent.
    #[must_use]
    pub const fn get(&self, depth: u8) -> LevelDefault {
        match depth {
            0 => self.root,
            1 => self.agent,
            _ => self.subagent,
        }
    }
}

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
