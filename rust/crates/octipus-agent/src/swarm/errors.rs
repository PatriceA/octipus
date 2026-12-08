//! The swarm's failure modes and their mapping onto a child's status
//! (`src/core/swarm/errors.ts`). Messages are Node's text: they reach the
//! parent model as the child result's `notes`.

use std::fmt;
use std::sync::LazyLock;

use octipus_models::{ClassifiedError, FailoverReason};
use regex::Regex;

use super::ChildStatus;

/// Everything that can end a child run unsuccessfully.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildError {
    /// `BudgetExceededError`: the node's token pool ran out (or the next call
    /// would overrun it, `projected`).
    Budget {
        agent_id: String,
        used: u64,
        cap: u64,
        projected: Option<u64>,
    },
    /// `DriftDetectedError`: tool activity stopped matching the brief.
    Drift {
        agent_id: String,
        consecutive: u32,
        brief_summary: String,
    },
    /// `ChildTimeoutError`: the node's wall-clock cap elapsed.
    Timeout {
        agent_id: String,
        elapsed_ms: u64,
        cap_ms: u64,
    },
    /// `DuplicateSpawnError`: the call graph refused the brief.
    DuplicateSpawn {
        topic_path: String,
        parent_notice: String,
        existing_node_id: Option<String>,
    },
    /// `CascadedCancellationError`: this node or an ancestor was stopped.
    Cascaded {
        agent_id: String,
        reason: Option<String>,
    },
    /// `QuotaExceededError` (the user's daily cap); the formatted message.
    Quota(String),
    /// `SpendBudgetExceededError`; the formatted message.
    SpendBudget(String),
    /// A provider or transport failure.
    Classified(ClassifiedError),
    /// An `Error` named `AbortError`.
    Abort(String),
    /// Any other error; the message.
    Other(String),
}

impl fmt::Display for ChildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Budget {
                agent_id,
                used,
                cap,
                projected,
            } => {
                match projected {
                    None => write!(f, "Token budget exceeded for {agent_id} ({used}/{cap})")?,
                    Some(p) => write!(
                        f,
                        "Next model call would exceed the token budget for {agent_id}: {used} spent, {p} projected, limit {cap}"
                    )?,
                }
                f.write_str(BUDGET_HELP)
            }
            Self::Drift {
                agent_id,
                consecutive,
                brief_summary,
            } => write!(
                f,
                "Task drift: {agent_id} ran {consecutive} consecutive iterations whose tool \
                 activity had nothing in common with its brief ({brief_summary}). Stopped rather than \
                 letting it run to budget and report success on unrelated work."
            ),
            Self::Timeout {
                agent_id,
                elapsed_ms,
                cap_ms,
            } => write!(
                f,
                "Child timeout: {agent_id} exceeded wall-clock ({elapsed_ms}ms / {cap_ms}ms)"
            ),
            Self::DuplicateSpawn { topic_path, .. } => {
                write!(f, "Duplicate spawn rejected for topic \"{topic_path}\"")
            }
            Self::Cascaded { agent_id, reason } => match reason.as_deref() {
                Some(r) if !r.is_empty() => write!(f, "Cascaded cancellation at {agent_id}: {r}"),
                _ => write!(f, "Cascaded cancellation at {agent_id}"),
            },
            Self::Classified(e) => f.write_str(&e.message),
            Self::Quota(m) | Self::SpendBudget(m) | Self::Abort(m) | Self::Other(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for ChildError {}

const BUDGET_HELP: &str = ". This is a run or shared-turn budget, separate from the daily cap. An admin can change agent.maxTokenBudget in Settings → System → Advanced configuration → Agent and swarm.levelDefaults.*.tokens in Advanced configuration → Swarm. An explicit session, goal or pipeline cap may be lower; raise that cap before resuming. Saved worker caps may require a new turn or worker to use updated defaults.";

impl ChildError {
    /// The `FailoverReason` Node's class carries, where it is one.
    #[must_use]
    pub const fn failover_reason(&self) -> Option<FailoverReason> {
        match self {
            Self::Budget { .. } => Some(FailoverReason::BudgetExceeded),
            Self::Drift { .. } => Some(FailoverReason::TaskDrift),
            Self::Timeout { .. } => Some(FailoverReason::ChildTimeout),
            Self::DuplicateSpawn { .. } => Some(FailoverReason::DuplicateSpawn),
            Self::Cascaded { .. } => Some(FailoverReason::CascadedCancellation),
            Self::Classified(e) => Some(e.reason),
            _ => None,
        }
    }

    /// The agent loop's failure as the child's error (`agent_id` names the child).
    #[must_use]
    pub fn from_agent(agent_id: &str, err: crate::AgentError) -> Self {
        match err {
            crate::AgentError::Model(e) => Self::Classified(e),
            crate::AgentError::BudgetExceeded {
                used,
                projected,
                cap,
            } => Self::Budget {
                agent_id: agent_id.to_owned(),
                used,
                cap,
                projected: Some(projected),
            },
            // A stopped child is a cascaded cancellation (its handle was stopped).
            crate::AgentError::Stopped => Self::Cascaded {
                agent_id: agent_id.to_owned(),
                reason: None,
            },
        }
    }
}

/// A JavaScript `/source/i` literal (no `u` flag) as a Rust regex. JS case
/// folding never maps a non-ASCII letter onto an ASCII one (no `ſ`→`s`,
/// `K`→`k`), `\d` is ASCII only and `.` stops at every JS line terminator;
/// Rust's Unicode defaults differ on all three, hence `(?i-u:…)` and the
/// explicit `.` class.
fn js_re(source: &str) -> Regex {
    // ponytail: assumes no escaped `.` or character class in `source`; true
    // for the literals below, which are fixed and tested.
    let body = source.replace('.', r"(?u:[^\n\r\x{2028}\x{2029}])");
    #[allow(clippy::expect_used)]
    Regex::new(&format!("(?i-u:{body})")).expect("static swarm regex")
}

static CANCEL: LazyLock<Regex> = LazyLock::new(|| js_re("abort|cancel|stopped"));
static DENIED: LazyLock<Regex> = LazyLock::new(|| js_re("permission denied"));
static BUDGET: LazyLock<Regex> =
    LazyLock::new(|| js_re("budget.*exceed|token.*limit|token.*budget.*exceed"));
static TIMEOUT: LazyLock<Regex> =
    LazyLock::new(|| js_re("child.*(timeout|timed.?out)|subagent.*timeout|agent.*timeout"));
static PROVIDER: LazyLock<Regex> =
    LazyLock::new(|| js_re(r"rate.?limit|overload|provider|ECONN|5\d\d"));

/// `isCancellationError`: an intentional termination, logged at info.
#[must_use]
pub fn is_cancellation_error(err: &ChildError) -> bool {
    matches!(
        err,
        ChildError::Cascaded { .. } | ChildError::DuplicateSpawn { .. } | ChildError::Abort(_)
    ) || CANCEL.is_match(&err.to_string())
}

/// `isProviderQuotaError`.
#[must_use]
pub fn is_provider_quota_error(err: &ChildError) -> bool {
    matches!(err, ChildError::Classified(e) if e.reason == FailoverReason::QuotaExhausted)
}

/// `classifyChildError`: the child's status for a failure.
#[must_use]
pub fn classify_child_error(err: &ChildError) -> ChildStatus {
    match err {
        ChildError::Quota(_) | ChildError::SpendBudget(_) | ChildError::Budget { .. } => {
            return ChildStatus::Budget;
        }
        e if is_provider_quota_error(e) => return ChildStatus::ProviderError,
        ChildError::Timeout { .. } => return ChildStatus::Timeout,
        // A drifted child did not do the work: a contract miss, not a crash
        // to retry (which would only drift again).
        ChildError::Drift { .. } => return ChildStatus::ContractFailed,
        ChildError::DuplicateSpawn { .. } | ChildError::Cascaded { .. } => {
            return ChildStatus::Cancelled;
        }
        _ => {}
    }
    let msg = err.to_string();
    if DENIED.is_match(&msg) {
        ChildStatus::Denied
    } else if BUDGET.is_match(&msg) {
        ChildStatus::Budget
    } else if TIMEOUT.is_match(&msg) {
        ChildStatus::Timeout
    } else if CANCEL.is_match(&msg) {
        ChildStatus::Cancelled
    } else if PROVIDER.is_match(&msg) {
        ChildStatus::ProviderError
    } else {
        ChildStatus::ToolError
    }
}
