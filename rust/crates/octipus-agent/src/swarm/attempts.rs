//! The attempt ladder of one spawn (`runChildAttempts` and
//! `retryOnContractFailure` in `src/core/swarm/spawner.ts`): a crashed child
//! is retried once on a new node, a child still failing on a model/provider
//! error gets one attempt on the lane's backup model, and a child that
//! failed its scorer gate is re-dispatched with the failures quoted back
//! until it passes or the bound, the token pool or the wall clock is spent.
//! Every attempt that ran is charged: the survivor's spend stays in
//! `used_tokens`, the rest is `discarded_tokens`.

use std::future::Future;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_models::workspace::ResolveError;

use super::scorers::render_contract_feedback;
use super::{ChildResult, ChildStatus, MIN_CHILD_TOKENS, MIN_RETRY_WALL, SwarmNode};
use crate::text::js_slice;

/// A model an attempt runs on: `model_config.model_id` and the row's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub model_id: String,
    pub name: String,
    /// The conversation's workspace set it (shown with the run).
    pub from_workspace: bool,
}

/// Which binding of the lane an attempt runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Primary,
    Backup,
}

impl Route {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Backup => "backup",
        }
    }
}

/// Why a node was spawned (`reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnReason {
    Normal,
    Escalation,
    Retry,
}

impl SpawnReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Escalation => "escalation",
            Self::Retry => "retry",
        }
    }
}

/// `appliedRoutePolicy` on the result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedRoutePolicy {
    pub primary_model: String,
    /// `configured_topic_backup` when true, `disabled` otherwise.
    pub backup_allowed: bool,
}

/// The lane's backup binding (`resolveModel({ topic: lane, backup: true })`
/// with the requester's scope, which the implementation carries).
pub trait BackupResolver: Send + Sync {
    /// # Errors
    ///
    /// The lookup failed: the ladder keeps the original result, and says so
    /// there when the workspace's backup cannot be used.
    fn backup_for<'a>(
        &'a self,
        lane: &'a str,
    ) -> BoxFuture<'a, Result<Option<ModelChoice>, ResolveError>>;
}

/// A fork spawn (`fork` + `ordinary` on the spawn options): the seed runs
/// on the parent's model; an attempt on any other model runs the ordinary
/// child the fork replaced (`forkOrOrdinary`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fork {
    /// The seed's model (`fork.model`).
    pub model_id: String,
    /// The ordinary child's message (`ordinary.childMessage`).
    pub ordinary_message: String,
}

/// One attempt the ladder asks for (`singleSpawnAndRun`'s options).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub model: ModelChoice,
    pub route: Route,
    pub reason: SpawnReason,
    /// A new node rather than the first (`isCrashRetry`).
    pub new_node: bool,
    /// Runs as the fork: the plan has one and this attempt is on its model.
    pub fork: bool,
    /// What the attempt runs: the ordinary child's message when a fork
    /// attempt left the seed's model.
    pub message: String,
    pub tokens_cap: u64,
    pub wall_cap: Duration,
}

/// Performs one attempt and returns its result (`singleSpawnAndRun`).
pub trait AttemptRunner {
    fn attempt(&mut self, attempt: Attempt) -> impl Future<Output = ChildResult>;
}

impl<F, Fut> AttemptRunner for F
where
    F: FnMut(Attempt) -> Fut,
    Fut: Future<Output = ChildResult>,
{
    fn attempt(&mut self, attempt: Attempt) -> impl Future<Output = ChildResult> {
        self(attempt)
    }
}

/// The spawn's routing and retry inputs.
pub struct AttemptPlan<'a> {
    pub model: ModelChoice,
    /// `Backup` when the pre-spawn check already moved off the primary.
    pub route: Route,
    pub reason: SpawnReason,
    /// The model the parent asked for (`requestedModel`).
    pub requested_model: String,
    pub lane: String,
    /// `routePolicy.allowBackup !== false` and not a maintenance review.
    pub allow_backup: bool,
    pub backup: Option<&'a dyn BackupResolver>,
    pub message: String,
    /// The child budget derived for this spawn.
    pub tokens_cap: u64,
    pub wall_cap: Duration,
    /// When that budget was derived (`wallClockMs.startedAt`).
    pub started: Instant,
    /// `swarm.contractRetries` (default 1).
    pub contract_retries: u32,
    pub fork: Option<Fork>,
}

impl AttemptPlan<'_> {
    /// `forkOrOrdinary`: whether an attempt on `model` runs as the fork, and
    /// its message with `prefix` (contract feedback) leading it.
    fn message_for(&self, model: &ModelChoice, prefix: Option<&str>) -> (bool, String) {
        let (fork, body) = match &self.fork {
            Some(f) if f.model_id != model.model_id => (false, f.ordinary_message.as_str()),
            f => (f.is_some(), self.message.as_str()),
        };
        (
            fork,
            prefix.map_or_else(|| body.to_owned(), |p| format!("{p}\n\n{body}")),
        )
    }
}

/// `noteFailure`: one line of the attempt trail.
fn note(r: &ChildResult) -> String {
    let errs = r
        .receipt
        .as_ref()
        .map_or(0, |rc| rc.side_effects.tool_errors);
    format!(
        "{}{}{}",
        r.status.as_str(),
        if errs > 0 {
            format!(" after {errs} failed tool call(s)")
        } else {
            String::new()
        },
        r.notes
            .as_deref()
            .filter(|n| !n.is_empty())
            .map(|n| format!(": {}", js_slice(n, 0, 200)))
            .unwrap_or_default()
    )
}

/// `preferEarlierAttempt`: a contract retry that failed more scorers and
/// provably changed nothing does not replace the attempt it retried.
#[must_use]
pub fn prefer_earlier_attempt(current: &ChildResult, retried: &ChildResult) -> bool {
    if current.status != ChildStatus::ContractFailed
        || retried.status != ChildStatus::ContractFailed
    {
        return false;
    }
    let failures = |r: &ChildResult| r.scorer_outcome.as_ref().map_or(0, |o| o.failures.len());
    if failures(retried) <= failures(current) {
        return false;
    }
    retried
        .receipt
        .as_ref()
        .filter(|r| r.unavailable.is_empty())
        .is_some_and(|r| r.side_effects.files_changed == 0 && r.side_effects.commands_run == 0)
}

/// The notes of a failed child whose backup the workspace sets but nobody can
/// use.
fn without_backup(notes: Option<String>, why: &str) -> String {
    let line = format!("No backup attempt: {why}");
    notes
        .filter(|n| !n.is_empty())
        .map_or_else(|| line.clone(), |n| format!("{n}\n{line}"))
}

/// `runChildAttempts`: the attempt ladder over `runner`.
///
/// Stricter than Node: a cancelled parent gets no crash-retry or backup
/// attempt (Node would start a node that stops at once).
pub async fn run_attempts<R: AttemptRunner>(
    parent: &SwarmNode,
    plan: &AttemptPlan<'_>,
    runner: &mut R,
) -> ChildResult {
    let first = |model: &ModelChoice, route, reason, new_node| {
        let (fork, message) = plan.message_for(model, None);
        Attempt {
            model: model.clone(),
            route,
            reason,
            new_node,
            fork,
            message,
            tokens_cap: plan.tokens_cap,
            wall_cap: plan.wall_cap,
        }
    };
    let mut prior: Vec<String> = Vec::new();
    let mut discarded = 0u64;

    // tool_error → once more on a new node.
    let mut last = runner
        .attempt(first(&plan.model, plan.route, plan.reason, false))
        .await;
    if last.status == ChildStatus::ToolError && !parent.is_cancelled() {
        tracing::warn!(parent_node_id = %parent.id, status = last.status.as_str(), attempt = 1, "Swarm child tool_error — retrying on new node");
        prior.push(note(&last));
        discarded += last.used_tokens;
        last = runner
            .attempt(first(&plan.model, plan.route, plan.reason, true))
            .await;
    }

    // Still a model/provider failure → once on the lane's backup binding.
    let mut surviving = (plan.model.clone(), plan.route);
    if plan.allow_backup
        && matches!(
            last.status,
            ChildStatus::ProviderError | ChildStatus::ToolError
        )
        && !parent.is_cancelled()
        && let Some(resolver) = plan.backup
    {
        match resolver.backup_for(&plan.lane).await {
            Ok(Some(b))
                if b.model_id != plan.model.model_id
                    || (!b.name.is_empty() && b.name != plan.model.name) =>
            {
                tracing::warn!(parent_node_id = %parent.id, failed_model = %plan.model.model_id, backup_model = %b.model_id, topic = %plan.lane, "Swarm child failed on primary model — retrying once on topic backup model");
                let superseded = std::mem::replace(
                    &mut last,
                    runner
                        .attempt(first(&b, Route::Backup, SpawnReason::Retry, true))
                        .await,
                );
                prior.push(note(&superseded));
                discarded += superseded.used_tokens;
                surviving = (b, Route::Backup);
            }
            Ok(_) => {}
            Err(ResolveError::Workspace(why)) => {
                tracing::warn!(parent_node_id = %parent.id, topic = %plan.lane, %why, "The workspace's backup model cannot be used — surfacing original child result");
                last.notes = Some(without_backup(last.notes.take(), &why));
            }
            Err(err) => {
                tracing::warn!(%err, parent_node_id = %parent.id, topic = %plan.lane, "Topic backup-model retry failed — surfacing original child result");
            }
        }
    }

    // A failed scorer gate → re-dispatch with the failures quoted back, on
    // the model that produced it.
    last = contract_retry(
        parent,
        plan,
        runner,
        surviving,
        last,
        &mut prior,
        &mut discarded,
    )
    .await;

    if !prior.is_empty() {
        let trail = if last.status == ChildStatus::Ok {
            format!(
                "Recovered after {} failed attempt(s): {}",
                prior.len(),
                prior.join(" | ")
            )
        } else {
            format!(
                "Still failing after {} attempt(s): {}",
                prior.len() + 1,
                prior.join(" | ")
            )
        };
        last.notes = Some(match last.notes.take() {
            Some(n) if !n.is_empty() => format!("{n}\n{trail}"),
            _ => trail,
        });
        tracing::warn!(parent_node_id = %parent.id, attempts = prior.len(), status = last.status.as_str(), "Swarm child needed more than one attempt — annotating result");
    }
    last.discarded_tokens = discarded;
    last.applied_route_policy = Some(AppliedRoutePolicy {
        primary_model: plan.requested_model.clone(),
        backup_allowed: plan.allow_backup,
    });
    last
}

/// `retryOnContractFailure`: re-dispatch a child whose scorer gate failed,
/// the failures quoted first, until it passes or the bound (`max`), the
/// token pool or the wall clock is spent. Only a verdict (`ok` or another
/// `contract_failed`) replaces the result; an unrelated failure is charged
/// and the original diagnosis kept.
async fn contract_retry<R: AttemptRunner>(
    parent: &SwarmNode,
    plan: &AttemptPlan<'_>,
    runner: &mut R,
    surviving: (ModelChoice, Route),
    mut last: ChildResult,
    prior: &mut Vec<String>,
    discarded: &mut u64,
) -> ChildResult {
    let (model, route) = surviving;
    let max = plan.contract_retries;
    let mut spent = *discarded + last.used_tokens;
    for attempt in 1..=max {
        if last.status != ChildStatus::ContractFailed {
            break;
        }
        // Not keyed on the status alone: a drift abort is `contract_failed`
        // too and carries no scorer failures.
        let failures = last
            .scorer_outcome
            .as_ref()
            .map(|o| o.failures.as_slice())
            .unwrap_or_default();
        if parent.is_cancelled() {
            tracing::info!(parent_node_id = %parent.id, "Swarm child contract retry skipped — run was cancelled");
            break;
        }
        if failures.iter().any(|f| f.retryable == Some(false)) {
            tracing::info!(parent_node_id = %parent.id, "Swarm child contract failure is not retryable — surfacing it as-is");
            break;
        }
        let Some(feedback) = render_contract_feedback(failures, attempt, max) else {
            break;
        };
        #[allow(clippy::cast_possible_wrap)] // token counts are far below i64::MAX
        let remaining = plan.tokens_cap as i64 - spent as i64;
        if remaining < MIN_CHILD_TOKENS {
            tracing::warn!(parent_node_id = %parent.id, remaining, spent, attempt, "Swarm child contract retry skipped — token pool exhausted");
            break;
        }
        let elapsed = plan.started.elapsed();
        let wall_left = plan.wall_cap.saturating_sub(elapsed);
        if wall_left < MIN_RETRY_WALL {
            tracing::warn!(parent_node_id = %parent.id, ?elapsed, cap = ?plan.wall_cap, attempt, "Swarm child contract retry skipped — wall-clock budget spent");
            break;
        }
        tracing::info!(parent_node_id = %parent.id, attempt, max_retries = max, "Swarm child failed its contract — re-dispatching with the failures quoted back");
        // A fork's attempt on another model runs the ordinary child's
        // message: it needs the feedback too.
        let (fork, message) = plan.message_for(&model, Some(&feedback));
        #[allow(clippy::cast_sign_loss)] // remaining >= MIN_CHILD_TOKENS > 0
        let retried = runner
            .attempt(Attempt {
                model: model.clone(),
                route,
                reason: SpawnReason::Retry,
                new_node: true,
                fork,
                message,
                // What is LEFT of the pool and of the deadline, not a new grant.
                tokens_cap: remaining.max(MIN_CHILD_TOKENS) as u64,
                wall_cap: wall_left.max(Duration::from_millis(1)),
            })
            .await;
        spent += retried.used_tokens;
        if !matches!(
            retried.status,
            ChildStatus::Ok | ChildStatus::ContractFailed
        ) {
            tracing::warn!(parent_node_id = %parent.id, attempt, retry_status = retried.status.as_str(), "Swarm child contract retry failed for an unrelated reason — keeping the original contract failure");
            *discarded += retried.used_tokens;
            break;
        }
        if prefer_earlier_attempt(&last, &retried) {
            tracing::info!(parent_node_id = %parent.id, attempt, "Swarm child contract retry did worse and changed nothing — keeping the earlier attempt");
            prior.push(note(&retried));
            *discarded += retried.used_tokens;
            break;
        }
        prior.push(note(&last));
        *discarded += last.used_tokens;
        last = retried;
    }

    last
}
