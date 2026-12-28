//! The pipeline manager's walker and its persistence
//! (`src/core/agent/pipeline-manager.ts`: `createAndRun`, `runGraphInner`,
//! `walk`, `runForeachNode`, `nextPlanItem`, `skipOverLimit`,
//! `runHumanNode`, `approveStepNode`, `escalateQaFailure`, `pause`, `stop`,
//! `resume`, `reconcileInterrupted`, `serializeWalk`/`hydrateWalk`) over the
//! graph library in [`crate::pipeline`].
//!
//! Every effect that is not walk bookkeeping goes through
//! [`PipelineEffects`]: running a stage worker, gating a QA verdict, asking a
//! person, building a handoff. The walker owns routing, checkpoints, node /
//! plan-item / pipeline status transitions and the retry / repair / loop
//! counters, written to the same tables Node writes.
//!
//! Known issue #57: live `pipeline_event`s ([`PipelineEffects::pipeline_event`]),
//! partial-output persistence ([`PipelineManager::save_partial`]), the
//! resume watchdog and the action-recovery replay review on resume
//! ([`Ask::Replay`]) live in `pipeline_walk/resume_guard.rs`; the post-merge
//! gates run the loop body's `verifyCommand`s through
//! [`PipelineEffects::verify_command`].

// Prompts are assembled the way Node concatenates them; `Option<Option<_>>`
// in the row updates is "leave / clear / set", as drizzle's partial `set`.
#![allow(
    clippy::format_push_string,
    clippy::too_many_lines,
    clippy::option_option
)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tracing::Instrument as _;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};
use tokio_util::sync::CancellationToken;

use crate::companion_stage::{self, StageReservation};
use crate::handoff::{
    HANDOFF_EMIT_INSTRUCTION, HandoffEnd, create_handoff_context, format_handoff_chain,
    handoff_confidence_by_stage, parse_structured_handoff, strip_handoff_block,
    strip_pipeline_control_blocks,
};
use crate::pipeline::{
    EdgeCondition, GraphNode, NodeKind, NodeOutcome, PipelineGraph, Stage,
    compile_template_to_graph, is_retry_exhausted, route_exhausted, select_edge, validate_graph,
};
use crate::pipeline_evidence::{
    EVIDENCE_REPAIR_LIMIT, EvidenceHookResult, EvidenceRun, evidence_ground_truth,
    evidence_repair_feedback, evidence_summary, pre_verify_detail, refused_reason,
};
use crate::pipeline_lanes::{GitLanes, LaneSpec, Parallel, wait_reason};
use crate::pipeline_stops::{
    StageCounters, WAITED_TOO_OFTEN, apply_item_edits, coordinator_criterion,
    coordinator_criterion_satisfied, decision_declined, js_round, pending_decision,
    pipeline_budget, provider_reset_at, quota_resume_at, quota_wake, read_work_plan_steps,
    recorded_decision, reply_answer, resumes_at, settle_shown_decision, stage_environment_reason,
    stage_policy_repair_reason,
};
use crate::qa_gate::{
    EvidenceRow, GateScope, QaAttempt, attempt_from_verdict, audit_scope_before,
    describe_best_attempt, gate_qa_verdict, incomplete_attempt_note, parse_qa_result,
    qa_verdict_correction_input, with_qa_verdict_contract,
};
use crate::text::{js_tail, js_trim};

mod control;
pub use control::{DecisionPrompt, LaneResume, open_decisions, recovery_records, resolve_recovery};
mod delivery;
mod stage_guard;
pub use stage_guard::ran_no_turn;
mod resilience;
mod resume_guard;
mod retained;
use resilience::merge_entry;
pub use resilience::{auth_remediation, classify_failure};
pub use resume_guard::RESUME_WATCHDOG;
use resume_guard::merge_into;
pub use retained::accept_retained_verdict;

/// `MAX_STEPS`: node visits before a run is declared not converging.
pub const MAX_STEPS: u32 = 500;
/// `VERDICT_REPAIR_LIMIT`.
pub const VERDICT_REPAIR_LIMIT: u32 = 2;
/// `CHECKPOINT_HISTORY`: checkpoints kept per pipeline.
pub const CHECKPOINT_HISTORY: i64 = 50;
/// How long a refused spawn waits before the stage is tried again.
const CAPACITY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);
const STOPPED_SUMMARY: &str = "Pipeline stopped; resume from the saved stage checkpoint.";

/// One template stage as the walker needs it (`StageTemplate` + the fields
/// `buildStagesFromTemplate` resolves).
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // the template's own flags
pub struct StageSpec {
    pub stage: Stage,
    pub role: String,
    pub prompt_template: String,
    pub requires_approval: bool,
    pub auto_approve_unattended: bool,
    pub produces_plan: bool,
    pub max_plan_items: Option<u32>,
    pub max_tokens: Option<i32>,
    pub tool_ids: Vec<String>,
    pub system_prompt: String,
    /// `humanFields`: the answer shape a `human_input` stage advertises.
    pub human_fields: Vec<HumanField>,
    /// The template's default `maxParallelItems` for the loop this stage
    /// starts, written to `pipelines.max_parallel_items` at creation.
    pub max_parallel_items: Option<u32>,
    /// `producesArtifacts`: the stage is in its auditors' coverage scope.
    pub produces_artifacts: bool,
    /// `verifyCommand`: a QA stage's ground-truth command, a prompt template
    /// run by the pipeline before the auditor's turn.
    pub verify_command: Option<String>,
    /// `readOnly`: the stage may not change files, so passing evidence still
    /// holds after it (while its snapshot could see the workspace).
    pub read_only: bool,
    /// `runsCommands`: the stage's purpose is to execute; its worker must
    /// hold the shell tool (`toolsetGaps`).
    pub runs_commands: bool,
    /// `skillIds`: skills the stage loads in full.
    pub skill_ids: Vec<String>,
}

/// One `StageTemplate.humanFields` entry. Advisory: the answer is text either
/// way; a client may draw a form from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HumanField {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

/// Who stopped a run explicitly (`stop(pipelineId, actor)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopActor {
    pub user_id: String,
    /// The event that asked for the stop, recorded as `interruption.event`.
    pub event: String,
}

impl StageSpec {
    fn is_qa(&self) -> bool {
        self.stage.stage_type.as_deref() == Some("qa_validation")
    }

    /// The stage judges work that other stages wrote: a QA stage, or one
    /// that runs as the reviewer.
    fn reviews(&self) -> bool {
        !self.produces_artifacts && (self.is_qa() || self.role == "review")
    }
}

/// `QAValidationResult` as the walker routes on it and checkpoints it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Verdict {
    pub passed: bool,
    pub issues: Vec<String>,
    pub feedback: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub audit_gate_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_gate_reason: Option<String>,
    /// Everything else the gate reported (confidence, criteria, …).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Verdict {
    /// `isVerdictRepair`.
    #[must_use]
    pub fn is_repair(&self) -> bool {
        self.audit_gate_failed
            && matches!(
                self.audit_gate_reason.as_deref(),
                Some("unparseable" | "report")
            )
    }
}

/// An interrupted attempt's progress (`StagePartial`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StagePartial {
    pub attempt_id: String,
    pub item_id: Option<String>,
    pub text: String,
    pub at: String,
}

/// The end-of-run evidence marker (`WalkState.finalEvidence`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalEvidence {
    pub node_key: String,
}

/// `WalkState`: one `pipeline_checkpoints.state`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalkState {
    /// `QaAttempt[]` per auditor node ([`crate::qa_gate::QaAttempt`]):
    /// every verdict the gate let stand, reset per item.
    pub qa_attempts: BTreeMap<String, Value>,
    pub contract_retries: BTreeMap<String, u32>,
    pub verdict_repairs: BTreeMap<String, u32>,
    pub evidence_repairs: BTreeMap<String, u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_evidence: Option<FinalEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_feedback: Option<String>,
    pub cursor: String,
    pub previous_output: String,
    /// `HandoffContext`s, built by [`PipelineEffects::handoff`].
    pub handoff_chain: Vec<Value>,
    pub pipeline_sources: Vec<String>,
    pub traversals: BTreeMap<String, u32>,
    pub loop_marks: BTreeMap<String, usize>,
    pub pending_feedback: BTreeMap<String, Verdict>,
    pub judged_context: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_rejection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_report: Option<String>,
    pub current_item_id: Option<String>,
    pub steps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<StagePartial>,
}

impl WalkState {
    fn fresh(cursor: &str) -> Self {
        Self {
            cursor: cursor.to_owned(),
            ..Self::default()
        }
    }

    /// `serializeWalk`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// `hydrateWalk`: lenient per field (a checkpoint is user-editable), but
    /// `None` without a cursor or with a malformed handoff entry.
    #[must_use]
    pub fn hydrate(raw: &Value) -> Option<Self> {
        let r = raw.as_object()?;
        let cursor = r.get("cursor")?.as_str().filter(|c| !c.is_empty())?;
        let mut handoff_chain = Vec::new();
        for h in r
            .get("handoffChain")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let ts = h.as_object()?.get("timestamp")?.as_str()?;
            chrono::DateTime::parse_from_rfc3339(ts).ok()?;
            handoff_chain.push(h.clone());
        }
        let str_of = |k: &str| r.get(k).and_then(Value::as_str).map(str::to_owned);
        let counts = |k: &str| -> BTreeMap<String, u32> {
            obj(r.get(k))
                .filter_map(|(k, v)| Some((k.clone(), u32::try_from(v.as_u64()?).ok()?)))
                .collect()
        };
        Some(Self {
            cursor: cursor.to_owned(),
            contract_retries: counts("contractRetries"),
            verdict_repairs: counts("verdictRepairs"),
            evidence_repairs: counts("evidenceRepairs"),
            final_evidence: r
                .get("finalEvidence")
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
            contract_feedback: str_of("contractFeedback"),
            previous_output: str_of("previousOutput").unwrap_or_default(),
            handoff_chain,
            pipeline_sources: r
                .get("pipelineSources")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            qa_attempts: obj(r.get("qaAttempts"))
                .filter(|(_, v)| v.is_array())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            traversals: counts("traversals"),
            loop_marks: obj(r.get("loopMarks"))
                .filter_map(|(k, v)| Some((k.clone(), usize::try_from(v.as_u64()?).ok()?)))
                .collect(),
            pending_feedback: obj(r.get("pendingFeedback"))
                .filter_map(|(k, v)| Some((k.clone(), serde_json::from_value(v.clone()).ok()?)))
                .collect(),
            judged_context: obj(r.get("judgedContext"))
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect(),
            pending_rejection: str_of("pendingRejection"),
            rejected_report: str_of("rejectedReport"),
            current_item_id: str_of("currentItemId"),
            steps: r
                .get("steps")
                .and_then(Value::as_u64)
                .and_then(|s| u32::try_from(s).ok())
                .unwrap_or(0),
            attempt_id: str_of("attemptId").filter(|a| !a.is_empty()),
            partial: r
                .get("partial")
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
        })
    }
}

/// A `jsonb` column read as `::text`.
fn json_col(r: &sqlx::postgres::PgRow, i: usize) -> Value {
    r.get::<Option<String>, _>(i)
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

fn obj(v: Option<&Value>) -> impl Iterator<Item = (&String, &Value)> {
    v.and_then(Value::as_object).into_iter().flatten()
}

/// One stage visit handed to [`PipelineEffects::run_stage`].
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // the visit's own flags
pub struct StageRun {
    pub pipeline_id: String,
    pub node_key: String,
    pub name: String,
    pub role: String,
    pub visit: i32,
    /// The worker's prompt, complete: template, item block, QA feedback,
    /// `HANDOFF_EMIT_INSTRUCTION`, the verdict contract or correction prompt
    /// of a QA stage, contract feedback and `incompleteAttemptNote`.
    pub input: String,
    /// `stageContext`: what the previous stage produced.
    pub stage_context: String,
    pub item: Option<(String, String)>,
    pub attempt_id: String,
    pub resumed: bool,
    /// What this attempt said before it was interrupted (already in `input`).
    pub partial: Option<StagePartial>,
    /// Whether the node has an outgoing edge (`HANDOFF_EMIT_INSTRUCTION`).
    pub emits_handoff: bool,
    pub qa: Option<QaPrompt>,
    pub max_tokens: Option<i32>,
    /// Cancelled when the pipeline is stopped.
    pub cancel: CancellationToken,
    /// The plan item's lane worktree; `None` outside parallel lanes.
    pub cwd: Option<String>,
    /// A lane stage's share of the run's heavy-gate semaphore
    /// (`metadata.heavyGateLimit`, shared with the post-merge gates): the
    /// effect holds a permit while it runs a heavy command such as a full
    /// workspace test run. `None` outside parallel lanes.
    pub heavy_gate: Option<Arc<tokio::sync::Semaphore>>,
    /// Agent slots the worker spawn must leave free, checked atomically
    /// with the spawn (refused as [`StageResult::AtCapacity`]): 1 in a lane,
    /// keeping a slot for interactive chat; 0 for the serial walker.
    pub keep_free_slots: usize,
    /// A recorded user decision unblocked this attempt: verification-only
    /// work is valid, so the effect judges it as declaring `runsCommands`
    /// and not `producesArtifacts`.
    pub verification_only: bool,
    /// The pipeline ran the stage's `verifyCommand` for this visit: the
    /// effect judges the stage as not declaring `runsCommands`, since the
    /// command it declares was executed for it.
    pub framework_verified: bool,
    /// The stage's template declaration: role tools, purpose, read-only.
    pub spec: StageSpec,
    /// Providers that must not run this attempt (known issue #12: they
    /// refused it). The effect moves to the next configured provider; when
    /// none is left the attempt fails with the refusal again.
    pub excluded_providers: Vec<String>,
}

/// One evidence-hook visit, for [`PipelineEffects::run_evidence_hooks`].
#[derive(Debug, Clone)]
pub struct EvidenceRequest {
    pub pipeline_id: String,
    pub node_key: String,
    /// The role whose command scope the hooks run in.
    pub role: String,
    /// `item:<id>:node:<key>`, `run:node:<key>` or `run:final`.
    pub check_scope: String,
}

/// The walk's evidence-hook state (`evidenceState`, `lastEvidence`,
/// `evidenceNote`): not checkpointed, so a resume starts stale.
#[derive(Debug, Default)]
struct Evidence {
    /// Hooks are configured (`agent.evidenceHooks` is not empty).
    hooks: bool,
    /// Some stage declares `producesArtifacts`: the hooks have work to judge.
    produces: bool,
    /// The work as it stands has passing results (`passed`, else `stale`).
    passed: bool,
    last: Vec<EvidenceHookResult>,
    note: Option<String>,
}

/// What `runStageEvidence` concluded.
enum EvidenceOutcome {
    Passed(Vec<EvidenceHookResult>),
    Failed(Vec<EvidenceHookResult>),
    Unmatched(String),
    Blocked(String),
    Stopped,
}

/// A stage's `verifyCommand`, resolved, for [`PipelineEffects::verify_command`].
#[derive(Debug, Clone)]
pub struct VerifyRun {
    pub pipeline_id: String,
    pub node_key: String,
    pub command: String,
    pub role: String,
    pub tool_ids: Vec<String>,
    /// Run in this tree instead of the stage's folder: the run branch after
    /// a lane merged (post-merge gates). `None` = the stage's own folder.
    pub cwd: Option<String>,
}

/// `runStageVerifyCommand`'s answer for a stage without the shell tool.
#[must_use]
pub fn verify_without_shell(command: &str) -> String {
    format!(
        "VERIFY COMMAND (from the pipeline, not the model): `{command}`\nENVIRONMENT BLOCKED: Not run — this stage does not hold the shell tool. Judge the work on what you can read."
    )
}

#[derive(Debug, Clone, Default)]
pub struct QaPrompt {
    pub rejection: Option<String>,
    pub correcting_report: Option<String>,
    pub acceptance: Vec<String>,
}

/// What a stage worker returned.
#[derive(Debug, Clone)]
pub enum StageResult {
    /// The reply, raw (with its control fences) and stripped
    /// (`stripPipelineControlBlocks`), and the tokens it cost.
    Reply {
        raw: String,
        output: String,
        tokens: i64,
        /// What the worker did (`onCounters`); the stop paths read it.
        counters: StageCounters,
    },
    /// The stage broke its declared contract (`StageContractError`): retried
    /// on the same node and item.
    ContractFailure { message: String, tokens: i64 },
    /// The worker failed: the pipeline fails here, unless `kind` names a
    /// failure that pauses instead.
    Failed {
        message: String,
        tokens: i64,
        kind: FailureKind,
    },
    /// The spawn was refused by the concurrency cap
    /// (`ConcurrencyLimitError`): wait for a slot and run the stage again.
    AtCapacity,
}

/// What kind of worker failure [`StageResult::Failed`] is: the error class
/// Node's `runStepNode` tells apart. The effect classifies it.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum FailureKind {
    /// Any other failure: the stage fails.
    #[default]
    Other,
    /// `UnknownRoleError`: the stage's role is gone. The run pauses; it is
    /// never run as another role.
    UnknownRole,
    /// `WorkerInterruptedError`, with its `interruption` record.
    Interrupted(Value),
    /// `classifyError(...).reason === QUOTA_EXHAUSTED`: the provider's quota
    /// is used up and configured alternatives did not complete the stage.
    Quota,
    /// `StageReadOnlyViolation`: a read-only stage changed files. `report`
    /// is the stage's raw reply, kept for the coordinator.
    ReadOnly { report: String },
    /// Known issue #12: the provider refused the content. Retried once on
    /// the next provider; then only the item pauses.
    Refusal { provider: String },
    /// Known issue #26: the provider's login or key failed. No backup is
    /// tried; the run pauses with `auth_required` and the remediation.
    Auth {
        provider: String,
        remediation: String,
    },
    /// Known issue #36: a resolver or connection error. The same provider is
    /// retried with backoff, then the stage waits for the network.
    Network,
}

/// A question for a person (`requestPipelineApproval`).
#[derive(Debug, Clone)]
pub enum Ask {
    /// Sign-off before a `requiresApproval` step: Approve / Skip / Stop Pipeline.
    Step { node: String, summary: String },
    /// The plan, once, before the loop: Approve / Stop Pipeline.
    Plan { node: String, items: Vec<String> },
    /// A `human` node's question; the answer is its output. `title` is the
    /// approval summary (`Pipeline "<title>" — <node>` plus one line per
    /// field), `options` the buttons (only when a single choice field is the
    /// answer), `fields` the form metadata Node puts on
    /// `human_input_required`.
    Human {
        node: String,
        title: String,
        question: String,
        options: Option<Vec<String>>,
        fields: Vec<HumanField>,
    },
    /// A stage is blocked on a user decision (`blockedOnDecision`): a
    /// `question` approval whose answer is recorded in `userDecisions`.
    Decision {
        node: String,
        title: String,
        question: String,
        options: Option<Vec<String>>,
    },
    /// The token pool's projection exceeds it at an item boundary: Approve /
    /// Pause.
    Budget {
        node: String,
        summary: String,
        question: String,
    },
    /// A resume would replay recorded tool actions or earlier stage visits
    /// (`reviewPipeline`): Approve / Deny, asked once per resume.
    Replay {
        node: String,
        summary: String,
        recovery_action_ids: Vec<String>,
    },
    /// The permission profile a run was created with: Approve / Deny, once.
    Profile {
        node: String,
        summary: String,
        question: String,
    },
    /// QA retries exhausted: Continue Anyway / Abort Pipeline.
    QaEscalation {
        node: String,
        attempts: u32,
        verdict: Verdict,
        /// `describeBestAttempt`: set when an earlier attempt beat the last.
        best_attempt: String,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub approved: bool,
    pub response: Option<String>,
    pub reason: Option<String>,
}

impl Answer {
    /// `unansweredApproval`.
    fn unanswered(&self) -> bool {
        self.response.as_deref().is_none_or(str::is_empty)
            && self.reason.as_deref().is_some_and(|r| {
                let r = r.to_lowercase();
                r.contains("timed out") || r.contains("expired")
            })
    }
}

/// A user notification (`getNotificationService().notify`).
#[derive(Debug, Clone)]
pub struct Notice {
    pub user_id: String,
    pub kind: &'static str,
    pub title: String,
    pub body: String,
    pub pipeline_id: String,
}

/// The walker's effects. Production wires these to the worker spawner, the
/// approval channel and the decision model; tests script them. The QA gate
/// and the handoffs are the walker's own ([`crate::qa_gate`], [`crate::handoff`]).
pub trait PipelineEffects: Send + Sync {
    fn run_stage(&self, run: StageRun) -> impl Future<Output = StageResult> + Send;
    fn ask(&self, pipeline_id: &str, ask: Ask) -> impl Future<Output = Answer> + Send;
    /// The decision model on a passing audit report (`applyDecisionQaVerdict`):
    /// the probability that the report approves the work, `None` when no
    /// decision model is bound.
    fn qa_decision(&self, _report: String) -> impl Future<Output = Option<f64>> + Send {
        async { None }
    }
    /// `workspaceHead`: the short HEAD (plus " plus uncommitted changes") the
    /// attempt ledger records; `cwd` is a lane's worktree, `None` the run's
    /// workspace. `None` outside git.
    fn workspace_head(&self, _cwd: Option<&str>) -> impl Future<Output = Option<String>> + Send {
        async { None }
    }
    /// [`Self::workspace_head`] for run `pipeline_id`, which may know the
    /// run's own repository when `cwd` is `None` (#32, #39).
    fn workspace_head_for(
        &self,
        _pipeline_id: &str,
        cwd: Option<&str>,
    ) -> impl Future<Output = Option<String>> + Send {
        self.workspace_head(cwd)
    }
    /// #50: lines changed in the workspace (`cwd`, `None` = the run's)
    /// since `since` (a [`Self::workspace_head`] taken before stage `stage`
    /// ran). `None` when unknown, which never replays a stage.
    fn changed_lines(
        &self,
        _stage: &str,
        _cwd: Option<&str>,
        _since: Option<&str>,
    ) -> impl Future<Output = Option<u64>> + Send {
        async { None }
    }
    /// The git worktrees plan-item lanes run in. Without them items run
    /// one at a time, whatever `maxParallelItems` says.
    fn lanes(&self) -> Option<GitLanes> {
        None
    }
    /// The worktrees of run `pipeline_id`: its own repository (#32). The
    /// default is [`Self::lanes`]. An error stops the run: it cannot tell
    /// whether items belong in their worktrees.
    fn lanes_for(
        &self,
        _pipeline_id: &str,
    ) -> impl Future<Output = std::result::Result<Option<GitLanes>, String>> + Send {
        let lanes = self.lanes();
        async move { Ok(lanes) }
    }
    /// `runStageVerifyCommand`: run a QA stage's `verifyCommand` and render
    /// the result as the auditor's ground truth. Never fails: a command that
    /// cannot run is an `ENVIRONMENT BLOCKED:` text, which pauses the run.
    /// The default holds no command runner.
    fn verify_command(&self, run: VerifyRun) -> impl Future<Output = String> + Send {
        async move {
            if run.tool_ids.iter().any(|t| t == "shell") {
                format!(
                    "VERIFY COMMAND (from the pipeline): `{}`\nENVIRONMENT BLOCKED: Could not be run: no command runner is bound.",
                    run.command
                )
            } else {
                verify_without_shell(&run.command)
            }
        }
    }
    /// Whether `agent.evidenceHooks` holds any entry (valid or not). The
    /// default configures none, and nothing below runs.
    fn evidence_hooks_configured(&self) -> impl Future<Output = bool> + Send {
        async { false }
    }
    /// `runStageEvidence` before the ledger: validate the configured hooks,
    /// place them against the stage's command folder (with the root pins
    /// taken when the walk started) and run the ones that apply.
    fn run_evidence_hooks(
        &self,
        _req: EvidenceRequest,
    ) -> impl Future<Output = EvidenceRun> + Send {
        async { EvidenceRun::default() }
    }
    /// `resolveStageModel` for the stage's role topic, as the
    /// `stageProviders` entry records it: `model`, `modelName` and
    /// `provider`, each left out when unknown. The default resolves nothing.
    fn stage_model(&self, _run: &StageRun) -> impl Future<Output = Map<String, Value>> + Send {
        async { Map::new() }
    }
    /// `hasPipelineAutonomy(caller) ? executionEnvironmentFor(caller) :
    /// undefined` for the run's owner, workspace and session `context`
    /// (`executionEnvironmentId`, `projectPath`), resolved on every call so a
    /// revoked or edited environment stops granting at once. `Err` is
    /// `executionEnvironmentFor`'s refusal (a removed, disabled or ambiguous
    /// environment), which fails the walk as Node's throw does. The default
    /// holds no environments.
    fn pipeline_autonomy(
        &self,
        _user_id: &str,
        _workspace_id: Option<&str>,
        _context: &Value,
    ) -> impl Future<Output = std::result::Result<Option<AutonomyEnvironment>, String>> + Send {
        async { Ok(None) }
    }
    /// Deliver a notification; failures are the effect's to log.
    fn notify(&self, _notice: Notice) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Known issue #36: whether the providers are reachable again. A stage
    /// waiting for the network reruns once this passes.
    fn network_probe(&self) -> impl Future<Output = bool> + Send {
        async { true }
    }
    /// The required gates on the run branch after a lane merged into it
    /// (`cwd` is the run checkout): `gates` are the loop body's
    /// `verifyCommand`s, each run by [`Self::verify_command`] in `cwd`
    /// (`pipeline-lanes.ts` `postMergeGates`). Runs under the heavy-gate
    /// semaphore; `Err` holds the first gate that did not exit 0.
    fn post_merge_gates(
        &self,
        _pipeline_id: &str,
        _cwd: &str,
        gates: Vec<VerifyRun>,
    ) -> impl Future<Output = std::result::Result<(), String>> + Send {
        async move {
            for gate in gates {
                let out = self.verify_command(gate).await;
                // ponytail: an ENVIRONMENT BLOCKED gate requeues like a red
                // one (Node pauses the lanes); the serial rerun pauses on it.
                if !out.contains("RESULT: exit 0") {
                    return Err(crate::text::js_slice(&out, 0, 4000).to_owned());
                }
            }
            Ok(())
        }
    }
    /// A live `pipeline_event` for the owner's session (`rootAgent.emit`):
    /// `data.event` names it. The default drops it.
    fn pipeline_event(&self, _user_id: &str, _session_id: &str, _data: Value) {}
}

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("{0}")]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Invalid(String),
}

type Result<T> = std::result::Result<T, PipelineError>;

impl From<crate::work_plan::SyncError> for PipelineError {
    fn from(e: crate::work_plan::SyncError) -> Self {
        match e {
            crate::work_plan::SyncError::Db(e) => Self::Db(e),
            crate::work_plan::SyncError::Invalid(m) => Self::Invalid(m),
        }
    }
}

fn invalid(m: impl Into<String>) -> PipelineError {
    PipelineError::Invalid(m.into())
}

/// A `pipeline_nodes` row, as far as the walker reads it.
#[derive(Debug, Clone)]
pub struct NodeRow {
    pub id: String,
    pub node_key: String,
    pub kind: String,
    pub name: String,
    pub role: String,
    pub requires_approval: bool,
    pub ordinal: i32,
    pub visits: i32,
    pub tokens_used: i64,
    pub max_tokens: Option<i32>,
}

/// A `plan_items` row, as far as the walker reads it.
#[derive(Debug, Clone)]
pub struct PlanItem {
    pub id: String,
    pub ordinal: i32,
    pub title: String,
    pub detail: Option<String>,
    pub acceptance: Vec<String>,
    pub status: String,
    pub completed: bool,
}

/// A `pipelines` row, as far as the walker reads it.
#[derive(Debug, Clone)]
pub struct PipelineRow {
    pub id: String,
    pub user_id: String,
    pub session_id: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub summary: Option<String>,
    pub current_node_key: Option<String>,
    pub metadata: Value,
}

/// How a run was started; the parts of `AgentContext` the walker reads.
#[derive(Debug, Clone)]
pub struct RunConfig {
    pub root_agent_id: String,
    pub session_id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub title: String,
    pub type_: String,
    pub description: String,
    /// Recipe params as template variables (`param.<key>`).
    pub params: Vec<(String, String)>,
    pub max_retries: Option<u32>,
    /// `context.attended`; `None` = unknown (Node's `undefined`).
    pub attended: Option<bool>,
    /// `agent.pipelineTokenBudget`.
    pub default_token_budget: i64,
    /// `context.trigger === 'remote'`: a remote caller never holds
    /// environment autonomy (`hasPipelineAutonomy`).
    pub remote: bool,
    /// `context.space` is set: a run in a shared space never holds
    /// environment autonomy (`executionEnvironmentFor` returns nothing for a
    /// space caller, whatever the owner's own environments say).
    pub space: bool,
}

/// What `createAndRunPipeline` takes besides the run config.
#[derive(Debug, Clone, Default)]
pub struct CreateOptions {
    /// `maxParallelItems`: the lane count the caller asked for (1..=32).
    pub max_parallel_items: Option<u8>,
    /// The parsed `permissionProfile`, to be approved once before any stage.
    pub permission_profile: Option<Value>,
}

/// `permissionProfileDisclosure`: what approving a profile covers.
#[must_use]
pub fn profile_disclosure(profile: &Value) -> &'static str {
    if profile["executionScope"] == "run" {
        "Approve shell work for this pipeline in the selected repositories and their subdirectories, across stages, retries and resumes. This includes new commands, scripts, remote deployment, cleanup, privileged commands when policy permits, and network use of credentials and private data, including data read later in the run. This is not a network destination allowlist. No per-command approval is needed within this scope. Existing DENY rules, filesystem boundaries and shared-workspace restrictions still apply. Approval ends when the pipeline ends or the profile is replaced."
    } else {
        "Approve the listed commands and command families for this pipeline. New operations outside this legacy scope still require approval; overnight mode denies and records them."
    }
}

/// Is the run `status` already (a stop that raced the approval)?
async fn update_status_is(db: &PgPool, id: &str, status: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT status::text = $2 FROM pipelines WHERE id = $1::uuid")
            .bind(id)
            .bind(status)
            .fetch_optional(db)
            .await?
            .unwrap_or(false),
    )
}

/// The execution environment whose `pipelineAutonomy` lets the walker sign
/// gates off for its owner (`hasPipelineAutonomy` then
/// `executionEnvironmentFor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomyEnvironment {
    pub id: String,
    pub name: String,
    pub revision: i64,
}

/// Who signs a gate off without asking (`autoApproveNode`), strongest first.
#[derive(Debug, Clone)]
enum AutoGrant {
    /// The owner's saved environment policy.
    Environment(AutonomyEnvironment),
    /// The run's approved permission profile (`autoApproveGates`), by its
    /// approver.
    Profile(String),
    /// The stage's own `autoApproveUnattended` with nobody watching.
    Unattended,
}

// ---------------------------------------------------------------- store

async fn get_pipeline(db: &PgPool, id: &str) -> Result<Option<PipelineRow>> {
    let row = sqlx::query(
        "SELECT id::text, user_id::text, session_id::text, title, COALESCE(description, '') AS description,
                status::text, summary, current_node_key, COALESCE(metadata, '{}'::jsonb)::text AS metadata
           FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| PipelineRow {
        id: r.get(0),
        user_id: r.get(1),
        session_id: r.get(2),
        title: r.get(3),
        description: r.get(4),
        status: r.get(5),
        summary: r.get(6),
        current_node_key: r.get(7),
        metadata: json_col(&r, 8),
    }))
}

/// `updatePipeline`. `metadata` is merged (`||`); `drop` keys are removed.
#[derive(Default)]
struct PipelineUpdate<'a> {
    status: Option<&'a str>,
    summary: Option<&'a str>,
    current_node_key: Option<&'a str>,
    merge: Option<Value>,
    drop: &'a [&'a str],
    completed: bool,
}

/// Run a transaction to its end in a task of its own. The walker runs its
/// lanes in one task: while it handles one, the others stand still, and one
/// that stood still in a transaction would keep its rows locked while the
/// walker waits for them, for good. A cancelled walker does not leave a
/// transaction open this way either.
pub(crate) async fn undisturbed<T: Send + 'static>(
    transaction: impl Future<Output = T> + Send + 'static,
) -> T {
    match tokio::spawn(transaction).await {
        Ok(done) => done,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // The runtime is shutting down, and this task with it.
            Err(_) => std::future::pending().await,
        },
    }
}

/// Like Node's repository, every update mirrors the plan into the session's
/// work plan in the same transaction (`syncWorkPlan`).
async fn update_pipeline(db: &PgPool, id: &str, u: PipelineUpdate<'_>) -> Result<()> {
    // Spawned: a cancelled walker future would otherwise drop the open
    // transaction, and sqlx only queues its ROLLBACK, so the pipeline and
    // session row locks stay held until the pooled connection is reused.
    let (db, id) = (db.clone(), id.to_owned());
    let status = u.status.map(str::to_owned);
    let summary = u.summary.map(str::to_owned);
    let node = u.current_node_key.map(str::to_owned);
    let drop: Vec<String> = u.drop.iter().map(|s| (*s).to_owned()).collect();
    let (merge, completed) = (u.merge, u.completed);
    tokio::spawn(async move {
        let drop: Vec<&str> = drop.iter().map(String::as_str).collect();
        let u = PipelineUpdate {
            status: status.as_deref(),
            summary: summary.as_deref(),
            current_node_key: node.as_deref(),
            merge,
            drop: &drop,
            completed,
        };
        update_pipeline_row(&db, &id, u).await
    })
    .await
    .map_err(|e| invalid(format!("pipeline update task failed: {e}")))?
}

async fn update_pipeline_row(db: &PgPool, id: &str, u: PipelineUpdate<'_>) -> Result<()> {
    let drop: Vec<String> = u.drop.iter().map(|s| (*s).to_owned()).collect();
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE pipelines SET
            status = COALESCE($2::pipeline_status, status),
            summary = COALESCE($3, summary),
            current_node_key = COALESCE($4, current_node_key),
            metadata = (COALESCE(metadata, '{}'::jsonb) || COALESCE($5::jsonb, '{}'::jsonb)) - $6::text[],
            completed_at = CASE WHEN $7 THEN now() ELSE completed_at END,
            updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(u.status)
    .bind(u.summary)
    .bind(u.current_node_key)
    .bind(u.merge.as_ref().map(Value::to_string))
    .bind(&drop)
    .bind(u.completed)
    .execute(&mut *tx)
    .await?;
    crate::work_plan::sync_work_plan(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

/// What a run's pending plan items wait on.
struct ItemsWait {
    /// One of them needs a person.
    person: bool,
    /// The first time one of them waits for a usage limit until.
    limit: Option<String>,
}

/// Read from the items' own blocks: `quota_paused` marks a limit with `until`,
/// and a lane's block is dropped when the lane is picked up again.
async fn items_wait(db: &PgPool, pipeline_id: &str) -> Result<ItemsWait> {
    let (person, limit): (bool, Option<String>) = sqlx::query_as(
        "SELECT COALESCE(bool_or(lane->'block'->>'kind' = ANY($2::text[])
                    OR (lane->'block'->>'kind' = 'paused' AND lane->'block'->>'until' IS NULL)), false),
                min(lane->'block'->>'until') FILTER (WHERE lane->'block'->>'kind' = 'paused')
           FROM plan_items WHERE pipeline_id = $1::uuid AND status = 'pending'",
    )
    .bind(pipeline_id)
    .bind(vec![
        crate::pipeline_sched::DECISION,
        crate::pipeline_sched::QA_PARKED,
    ])
    .fetch_one(db)
    .await?;
    Ok(ItemsWait { person, limit })
}

/// The `metadata.quotaApproved` key of one stage for one plan item.
fn approval_key(node: &NodeRow, item_id: Option<&str>) -> String {
    format!("{}/{}", node.node_key, item_id.unwrap_or_default())
}

/// `PipelineManager.pause` without a walker of this process: ask a running
/// run to pause at its next node boundary. `false` when it is not running.
///
/// # Errors
/// Database failures.
pub async fn request_pause(db: &PgPool, pipeline_id: &str) -> Result<bool> {
    let Some(p) = get_pipeline(db, pipeline_id).await? else {
        return Ok(false);
    };
    if p.status != "running" {
        return Ok(false);
    }
    update_pipeline(
        db,
        pipeline_id,
        PipelineUpdate {
            merge: Some(json!({ "pauseRequested": true })),
            ..PipelineUpdate::default()
        },
    )
    .await?;
    Ok(true)
}

/// `PipelineManager.stop`: mark the run stopped, call `cancel` (the walk's
/// abort, if this process walks it), then put interrupted nodes back to
/// `pending` so a resume re-runs them. `false` for a missing, completed or
/// failed run.
///
/// # Errors
/// Database failures.
pub async fn stop_pipeline(
    db: &PgPool,
    pipeline_id: &str,
    actor: Option<&StopActor>,
    cancel: impl FnOnce(),
) -> Result<bool> {
    let Some(p) = get_pipeline(db, pipeline_id).await? else {
        return Ok(false);
    };
    if matches!(p.status.as_str(), "completed" | "failed") {
        return Ok(false);
    }
    let interruption = json!({ "interruption": {
        "reason": if actor.is_some() { "explicit_user_stop" } else { "pipeline_stop" },
        "actor": actor.map_or("system_or_unknown", |a| a.user_id.as_str()),
        "event": actor.map_or("pipeline_stop", |a| a.event.as_str()),
        "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "checkpoint": { "nodeKey": p.current_node_key },
    }});
    update_pipeline(
        db,
        pipeline_id,
        PipelineUpdate {
            status: Some("stopped"),
            summary: Some(if actor.is_some() {
                "Pipeline stopped by user; resume from the saved stage checkpoint."
            } else {
                STOPPED_SUMMARY
            }),
            merge: Some(interruption),
            ..PipelineUpdate::default()
        },
    )
    .await?;
    cancel();
    sqlx::query("UPDATE pipeline_nodes SET status = 'pending' WHERE pipeline_id = $1::uuid AND status IN ('running', 'awaiting_approval')")
        .bind(pipeline_id)
        .execute(db)
        .await?;
    Ok(true)
}

/// `recordRunEvent`: fire and forget, a failure is
/// logged and never fails the walk.
async fn record_run_event(
    db: &PgPool,
    run_id: &str,
    subject: &str,
    subject_id: &str,
    event: &str,
    payload: Value,
) {
    if let Err(err) = sqlx::query(
        "INSERT INTO run_events (run_id, subject, subject_id, event, payload)
         VALUES ($1::uuid, $2::run_event_subject, $3, $4::run_event_type, $5::jsonb)",
    )
    .bind(run_id)
    .bind(subject)
    .bind(subject_id)
    .bind(event)
    .bind(payload.to_string())
    .execute(db)
    .await
    {
        tracing::error!(%err, run_id, "Could not record the run event");
    }
}

async fn set_status(db: &PgPool, id: &str, status: &str, summary: &str) -> Result<()> {
    update_pipeline(
        db,
        id,
        PipelineUpdate {
            status: Some(status),
            summary: Some(summary),
            ..PipelineUpdate::default()
        },
    )
    .await
}

async fn get_nodes(db: &PgPool, pipeline_id: &str) -> Result<Vec<NodeRow>> {
    let rows = sqlx::query(
        "SELECT id::text, node_key, kind::text, name, role, requires_approval, ordinal, visits,
                tokens_used::bigint, max_tokens
           FROM pipeline_nodes WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(pipeline_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| NodeRow {
            id: r.get(0),
            node_key: r.get(1),
            kind: r.get(2),
            name: r.get(3),
            role: r.get(4),
            requires_approval: r.get(5),
            ordinal: r.get(6),
            visits: r.get(7),
            tokens_used: r.get(8),
            max_tokens: r.get(9),
        })
        .collect())
}

/// `updateNode`. `None` leaves a column as it is; `Some(None)` clears it.
#[derive(Default)]
struct NodeUpdate<'a> {
    status: Option<&'a str>,
    input: Option<&'a str>,
    output: Option<Option<&'a str>>,
    error: Option<Option<&'a str>>,
    completed_at: Option<bool>,
    approved_at: bool,
    approved_by: Option<&'a str>,
    visits: Option<i32>,
    tokens_used: Option<i64>,
}

async fn update_node(db: &PgPool, id: &str, u: NodeUpdate<'_>) -> Result<()> {
    sqlx::query(
        "UPDATE pipeline_nodes SET
            status = COALESCE($2::stage_status, status),
            input = COALESCE($3, input),
            output = CASE WHEN $4 THEN $5 ELSE output END,
            error = CASE WHEN $6 THEN $7 ELSE error END,
            completed_at = CASE WHEN $8 IS NULL THEN completed_at WHEN $8 THEN now() ELSE NULL END,
            approved_at = CASE WHEN $9 THEN now() ELSE approved_at END,
            approved_by = COALESCE($10::uuid, approved_by),
            visits = COALESCE($11, visits),
            tokens_used = COALESCE($12::int, tokens_used)
          WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(u.status)
    .bind(u.input)
    .bind(u.output.is_some())
    .bind(u.output.flatten())
    .bind(u.error.is_some())
    .bind(u.error.flatten())
    .bind(u.completed_at)
    .bind(u.approved_at)
    .bind(u.approved_by)
    .bind(u.visits)
    .bind(u.tokens_used)
    .execute(db)
    .await?;
    Ok(())
}

async fn set_node_status(db: &PgPool, id: &str, status: &str) -> Result<()> {
    update_node(
        db,
        id,
        NodeUpdate {
            status: Some(status),
            ..NodeUpdate::default()
        },
    )
    .await
}

/// `isFinalPlanItem`: no later item is still open.
fn is_final_plan_item(items: &[PlanItem], current: &PlanItem) -> bool {
    !items
        .iter()
        .any(|i| i.ordinal > current.ordinal && i.status != "done" && i.status != "skipped")
}

/// `getPlanItems`.
///
/// # Errors
/// Database failures.
pub async fn get_plan_items(db: &PgPool, pipeline_id: &str) -> Result<Vec<PlanItem>> {
    let rows = sqlx::query(
        "SELECT id::text, ordinal, title, detail, COALESCE(acceptance, '[]'::jsonb)::text, status::text,
                completed_at IS NOT NULL
           FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal, created_at",
    )
    .bind(pipeline_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let acceptance = json_col(&r, 4);
            PlanItem {
                id: r.get(0),
                ordinal: r.get(1),
                title: r.get(2),
                detail: r.get(3),
                acceptance: acceptance
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default(),
                status: r.get(5),
                completed: r.get(6),
            }
        })
        .collect())
}

/// `updatePlanItem` (status, and optionally `result` / `error` / `completed_at`).
// ponytail: no `syncWorkPlan` projection here; octipus-tools' plan projection
// wraps these writes when the walker is wired to routes (item 74afb27c).
async fn update_item(
    db: &PgPool,
    id: &str,
    status: &str,
    result: Option<&str>,
    error: Option<&str>,
    completed: bool,
) -> Result<()> {
    sqlx::query(
        "UPDATE plan_items SET status = $2::plan_item_status,
            result = COALESCE($3, result), error = COALESCE($4, error),
            completed_at = CASE WHEN $5 THEN now() ELSE completed_at END, updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(status)
    .bind(result)
    .bind(error)
    .bind(completed)
    .execute(db)
    .await?;
    Ok(())
}

/// `saveCheckpoint` with the per-pipeline history prune; returns the seq.
async fn save_checkpoint(
    db: &mut PgConnection,
    pipeline_id: &str,
    node_key: &str,
    state: &Value,
) -> Result<i64> {
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO pipeline_checkpoints (pipeline_id, node_key, state) VALUES ($1::uuid, $2, $3::jsonb)
         RETURNING seq",
    )
    .bind(pipeline_id)
    .bind(node_key)
    .bind(state.to_string())
    .fetch_one(&mut *db)
    .await?;
    sqlx::query(
        "DELETE FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid AND seq < (
            SELECT MIN(seq) FROM (SELECT seq FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid
                                   ORDER BY seq DESC LIMIT $2) keep)",
    )
    .bind(pipeline_id)
    .bind(CHECKPOINT_HISTORY)
    .execute(db)
    .await?;
    Ok(seq)
}

async fn get_checkpoint(
    db: &PgPool,
    pipeline_id: &str,
    seq: Option<i64>,
) -> Result<Option<(i64, Value)>> {
    let row = sqlx::query(
        "SELECT seq, state::text FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid
            AND ($2::bigint IS NULL OR seq = $2) ORDER BY seq DESC LIMIT 1",
    )
    .bind(pipeline_id)
    .bind(seq)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| (r.get(0), json_col(&r, 1))))
}

// ---------------------------------------------------------------- helpers

/// `expandPromptTemplate`: `{{ key }}` (whitespace allowed) → value, one key
/// at a time in the given order.
#[must_use]
pub fn expand_prompt_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut result = template.to_owned();
    for (key, value) in vars {
        let mut out = String::with_capacity(result.len());
        let mut rest = result.as_str();
        while let Some(start) = rest.find("{{") {
            let after = &rest[start + 2..];
            let matched = after.find("}}").filter(|&end| after[..end].trim() == *key);
            out.push_str(&rest[..start]);
            if let Some(end) = matched {
                out.push_str(value);
                rest = &after[end + 2..];
            } else {
                out.push_str("{{");
                rest = after;
            }
        }
        out.push_str(rest);
        result = out;
    }
    result
}

/// `Number.prototype.toLocaleString('en-US')` for an integer.
fn grouped(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// `poolExhaustedSummary`.
#[must_use]
pub fn pool_exhausted_summary(pool: i64, spent: i64, next_node_name: &str) -> Option<String> {
    if pool <= 0 || spent < pool {
        return None;
    }
    Some(format!(
        "Pipeline exhausted its {}-token pool ({} spent) before \"{next_node_name}\". Raise tokenBudget on resume_pipeline to continue. This is this run's saved pool, separate from the daily cap. An admin can change the default agent.pipelineTokenBudget in Settings → System → Advanced configuration → Agent; changing the default does not replace a saved run budget.",
        grouped(pool),
        grouped(spent)
    ))
}

/// `appendSources`.
fn append_sources(content: String, sources: &[String]) -> String {
    if sources.is_empty() {
        content
    } else {
        format!("{content}\n\n_Sources: {}_", sources.join(", "))
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------- manager

/// The pipeline manager: one per process. Owns the one-walker-per-pipeline
/// lease and each walk's cancellation.
pub struct PipelineManager<E> {
    db: PgPool,
    effects: E,
    walking: Mutex<HashSet<String>>,
    resuming: Mutex<HashSet<String>>,
    controllers: Mutex<HashMap<String, CancellationToken>>,
    /// Live resume watchdogs (`resumeWatchdogs`), by run.
    watchdogs: Mutex<HashMap<String, CancellationToken>>,
    /// The resume watchdog's window and poll interval.
    resume_watchdog: (std::time::Duration, std::time::Duration),
}

/// `denialRecords`: the run's recorded denials.
fn denial_records(metadata: &Value) -> &[Value] {
    metadata["deniedRequests"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// A value as JavaScript's template literal prints it (`undefined` when
/// missing).
fn js_interpolate(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                v => js_interpolate(Some(v)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(v) => v.to_string(),
    }
}

/// `pipelineNewDenialSummary(pipeline, previousCount)`: the body, the new
/// and the total count, or `None` when nothing was added.
#[must_use]
pub fn new_denial_summary(
    metadata: &Value,
    status: &str,
    previous: usize,
) -> Option<(String, usize, usize)> {
    let records = denial_records(metadata);
    let added = records.get(previous..).filter(|a| !a.is_empty())?;
    let lines: Vec<String> = added[added.len().saturating_sub(50)..]
        .iter()
        .map(|row| {
            let at = row.get("at").filter(|v| !v.is_null()).map_or_else(
                || "time not recorded".to_owned(),
                |v| js_interpolate(Some(v)),
            );
            let what = match row.get("command").and_then(Value::as_str) {
                Some(c) => crate::text::js_slice(c, 0, 300).to_owned(),
                None => js_interpolate(row.get("reason").filter(|v| !v.is_null())),
            };
            format!(
                "- {at} — {}.{}: {what}",
                js_interpolate(row.get("toolId")),
                js_interpolate(row.get("action"))
            )
        })
        .collect();
    Some((
        format!(
            "This execution recorded {} new denied requests. Pipeline status: {status}. Historical total: {}.\nThese are past outcomes, not a fresh permission check; later repairs may have changed authorization.\n{}",
            added.len(),
            records.len(),
            lines.join("\n")
        ),
        added.len(),
        records.len(),
    ))
}

/// The compiled template a walk runs over.
/// A node visit's `pipeline.stage` span; Node's stage type defaults to
/// `standard`.
fn stage_span(run: &Run<'_>, key: &str, kind: NodeKind, spec: Option<&StageSpec>) -> tracing::Span {
    octipus_core::telemetry::pipeline_stage(
        &run.id,
        key,
        kind.as_str(),
        spec.and_then(|sp| sp.stage.stage_type.as_deref())
            .unwrap_or("standard"),
    )
}

fn stage_failed(stage: &tracing::Span) {
    octipus_core::telemetry::fail(stage, "StageError");
}

struct Run<'a> {
    id: String,
    cfg: &'a RunConfig,
    specs: Vec<StageSpec>,
    graph: PipelineGraph,
    cancel: CancellationToken,
    /// Resumed after an environment block on the resumed node
    /// (`environmentRecheck`): its attempt is checked afresh.
    recheck_environment: Option<Value>,
    /// Resumed after a policy repair the owner since approved run-wide
    /// (`policyRecheck`).
    recheck_policy: Option<Value>,
    /// `context.metadata.approvedRunGates`: the run's approved profile had
    /// `autoApproveGates` when this walk started (a fresh run has none; a
    /// resume reads it from the run's metadata).
    approved_run_gates: bool,
}

/// Whether a recheck record (`{nodeKey, itemId}`) names this node and item.
fn rechecks(record: Option<&Value>, node: &str, item: Option<&str>) -> bool {
    record.is_some_and(|r| r["nodeKey"].as_str() == Some(node) && r["itemId"].as_str() == item)
}

impl Run<'_> {
    fn spec(&self, n: &GraphNode) -> Option<&StageSpec> {
        usize::try_from(n.template_index)
            .ok()
            .and_then(|i| self.specs.get(i))
    }
    fn node(&self, key: &str) -> Option<&GraphNode> {
        self.graph.nodes.iter().find(|n| n.key == key)
    }
    fn body(&self, head: &str) -> Vec<&GraphNode> {
        self.graph
            .nodes
            .iter()
            .filter(|n| n.parent_key.as_deref() == Some(head))
            .collect()
    }
    fn body_keys(&self, head: Option<&str>) -> HashSet<String> {
        self.graph
            .nodes
            .iter()
            .filter(|n| n.parent_key.as_deref() == head)
            .map(|n| n.key.clone())
            .collect()
    }
}

/// Compile the template (with the run's `maxRetries` override) and refuse a
/// graph that cannot run.
fn compile(
    specs: &[StageSpec],
    max_retries: Option<u32>,
) -> Result<(Vec<StageSpec>, PipelineGraph)> {
    let mut specs = specs.to_vec();
    if let Some(m) = max_retries {
        for s in &mut specs {
            s.stage.max_retries = Some(m);
        }
    }
    let stages: Vec<Stage> = specs.iter().map(|s| s.stage.clone()).collect();
    let graph = compile_template_to_graph(&stages);
    let errors = validate_graph(&graph);
    if errors.is_empty() {
        Ok((specs, graph))
    } else {
        Err(invalid(errors.join("; ")))
    }
}

/// Why the walk left the loop without a route.
struct StoppedShort {
    node: String,
    outcome: &'static str,
    /// An `evidence_failed` stop: the hooks' summary, and the repairs spent
    /// (`None` at the end-of-run check, where none can be).
    evidence: Option<(String, Option<u32>)>,
}

impl<E: PipelineEffects> PipelineManager<E> {
    pub fn new(db: PgPool, effects: E) -> Self {
        Self {
            db,
            effects,
            walking: Mutex::new(HashSet::new()),
            resuming: Mutex::new(HashSet::new()),
            controllers: Mutex::new(HashMap::new()),
            watchdogs: Mutex::new(HashMap::new()),
            resume_watchdog: (resume_guard::RESUME_WINDOW, resume_guard::RESUME_POLL),
        }
    }

    /// The resume watchdog's `window` (Node: 2 minutes) and `poll` (5 s).
    #[must_use]
    pub fn with_resume_watchdog(
        mut self,
        window: std::time::Duration,
        poll: std::time::Duration,
    ) -> Self {
        self.resume_watchdog = (window, poll);
        self
    }

    #[must_use]
    pub fn effects(&self) -> &E {
        &self.effects
    }

    /// `createAndRun` without permission profiles, plan linking or recipe
    /// parameter validation: compile, refuse a bad graph, persist the run,
    /// its nodes, edges and entry checkpoint, then walk.
    /// `on_created` gets the id before any stage runs.
    ///
    /// # Errors
    /// An invalid graph or `maxRetries`, or a database failure.
    pub async fn create_and_run(
        &self,
        cfg: &RunConfig,
        specs: &[StageSpec],
        on_created: impl FnOnce(&str),
    ) -> Result<(String, String)> {
        self.create_and_run_with(cfg, specs, &CreateOptions::default(), on_created)
            .await
    }

    /// [`Self::create_and_run`] with the caller's lane count and the run's
    /// requested permission profile (`createAndRunPipeline`'s `options`).
    ///
    /// # Errors
    /// As [`Self::create_and_run`].
    #[allow(clippy::too_many_lines)] // one port of one Node method
    pub async fn create_and_run_with(
        &self,
        cfg: &RunConfig,
        specs: &[StageSpec],
        options: &CreateOptions,
        on_created: impl FnOnce(&str),
    ) -> Result<(String, String)> {
        if cfg.max_retries.is_some_and(|m| m > 10) {
            return Err(invalid("maxRetries must be an integer between 0 and 10"));
        }
        let (specs, graph) = compile(specs, cfg.max_retries).map_err(|e| {
            invalid(format!(
                "Pipeline template \"{}\" does not compile to a runnable graph: {e}",
                cfg.type_
            ))
        })?;
        let mut metadata = json!({ "params": cfg.params.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<Map<_, _>>() });
        if let Some(m) = cfg.max_retries {
            metadata["maxRetries"] = json!(m);
        }
        if let Some(profile) = &options.permission_profile {
            metadata["requestedPermissionProfile"] = profile.clone();
        }
        // Node `createPipeline`: the user's value, else the loop's template
        // default, else 1.
        let max_parallel = options.max_parallel_items.map_or_else(
            || {
                graph
                    .nodes
                    .iter()
                    .filter(|n| n.parent_key.is_some())
                    .find_map(|n| {
                        usize::try_from(n.template_index)
                            .ok()
                            .and_then(|i| specs.get(i))
                            .and_then(|sp| sp.max_parallel_items)
                    })
                    .map_or(1, |n| i32::try_from(n.clamp(1, 32)).unwrap_or(1))
            },
            i32::from,
        );
        // All of the run's rows or none: one that fails to start leaves nothing.
        let mut tx = self.db.begin().await?;
        let id: String = sqlx::query_scalar(
            "INSERT INTO pipelines (root_agent_id, session_id, user_id, workspace_id, title, type,
                 description, status, current_node_key, metadata, max_parallel_items)
             VALUES ($1, $2::uuid, $3::uuid, $4::uuid, $5, $6, $7, 'running', $8, $9::jsonb, $10)
             RETURNING id::text",
        )
        .bind(&cfg.root_agent_id)
        .bind(&cfg.session_id)
        .bind(&cfg.user_id)
        .bind(&cfg.workspace_id)
        .bind(&cfg.title)
        .bind(&cfg.type_)
        .bind(&cfg.description)
        .bind(&graph.entry_key)
        .bind(metadata.to_string())
        .bind(max_parallel)
        .fetch_one(&mut *tx)
        .await?;

        // A `foreach` head carries its first body node's approval and role;
        // the body node drops the flag (the plan is approved once).
        for n in &graph.nodes {
            let (kind, spec) = match n.kind {
                NodeKind::Foreach => {
                    let head = graph
                        .nodes
                        .iter()
                        .find(|b| b.parent_key.as_deref() == Some(&n.key));
                    (
                        "foreach",
                        head.and_then(|b| usize::try_from(b.template_index).ok())
                            .and_then(|i| specs.get(i)),
                    )
                }
                NodeKind::Human => (
                    "human",
                    usize::try_from(n.template_index)
                        .ok()
                        .and_then(|i| specs.get(i)),
                ),
                NodeKind::Step => (
                    "step",
                    usize::try_from(n.template_index)
                        .ok()
                        .and_then(|i| specs.get(i)),
                ),
            };
            let is_head = n.kind == NodeKind::Foreach;
            sqlx::query(
                "INSERT INTO pipeline_nodes (pipeline_id, node_key, kind, name, role, skill_ids,
                     system_prompt, input, requires_approval, ordinal, parent_node_key, max_tokens)
                 VALUES ($1::uuid, $2, $3::pipeline_node_kind, $4, $5, $6::jsonb, $7, '', $8, $9, $10, $11)",
            )
            .bind(&id)
            .bind(&n.key)
            .bind(kind)
            .bind(if is_head { n.name.clone() } else { spec.map(|s| s.stage.name.clone()).unwrap_or_default() })
            .bind(spec.map_or_else(|| "general".to_owned(), |s| s.role.clone()))
            .bind(json!(if is_head { Vec::new() } else { spec.map(|s| s.tool_ids.clone()).unwrap_or_default() }).to_string())
            .bind(if is_head { String::new() } else { spec.map(|s| s.system_prompt.clone()).unwrap_or_default() })
            .bind(spec.is_some_and(|s| s.requires_approval) && (is_head || n.parent_key.is_none()))
            .bind(i32::try_from(n.ordinal).unwrap_or(i32::MAX))
            .bind(&n.parent_key)
            .bind(if is_head { None } else { spec.and_then(|s| s.max_tokens) })
            .execute(&mut *tx)
            .await?;
        }
        for e in &graph.edges {
            sqlx::query(
                "INSERT INTO pipeline_edges (pipeline_id, from_node_key, to_node_key, condition,
                     max_traversals, ordinal)
                 VALUES ($1::uuid, $2, $3, $4::pipeline_edge_condition, $5, $6)",
            )
            .bind(&id)
            .bind(&e.from)
            .bind(&e.to)
            .bind(e.condition.as_str())
            .bind(
                e.max_traversals
                    .map(|m| i32::try_from(m).unwrap_or(i32::MAX)),
            )
            .bind(i32::try_from(e.ordinal).unwrap_or(i32::MAX))
            .execute(&mut *tx)
            .await?;
        }
        save_checkpoint(
            &mut tx,
            &id,
            &graph.entry_key,
            &WalkState::fresh(&graph.entry_key).to_json(),
        )
        .await?;
        tx.commit().await?;
        self.effects.pipeline_event(
            &cfg.user_id,
            &cfg.session_id,
            json!({ "event": "pipeline_created", "pipelineId": id, "title": cfg.title,
                    "type": cfg.type_, "stageCount": graph.nodes.len() }),
        );
        on_created(&id);
        // An environment with pipeline autonomy runs the walk unattended
        // from the start, and the grant is logged once for the run.
        let mut cfg = cfg.clone();
        if let Some(env) = self.autonomy(&cfg).await? {
            record_run_event(
                &self.db,
                &cfg.session_id,
                "pipeline",
                &id,
                "result",
                json!({ "source": "execution-environment", "environmentId": env.id,
                        "revision": env.revision, "approvedBy": cfg.user_id }),
            )
            .await;
            cfg.attended = Some(false);
        }
        let mut approved_run_gates = false;
        if let (Some(profile), None) = (&options.permission_profile, self.autonomy(&cfg).await?) {
            let node = graph
                .nodes
                .iter()
                .min_by_key(|n| n.ordinal)
                .map(|n| n.name.clone())
                .unwrap_or_default();
            let answer = self
                .effects
                .ask(
                    &id,
                    Ask::Profile {
                        node,
                        summary: format!(
                            "Approve this permission profile once for pipeline \"{}\":\n{}",
                            cfg.title,
                            serde_json::to_string_pretty(profile).unwrap_or_default()
                        ),
                        question: format!(
                            "{} allowCheckpointReplay permits repeating completed effects from a saved stage; uncertain outcomes still require inspection.",
                            profile_disclosure(profile)
                        ),
                    },
                )
                .await;
            if !answer.approved
                || crate::pipeline_stops::reply_answer(
                    answer.response.as_deref().unwrap_or_default(),
                ) != Some(true)
            {
                let stopped = update_status_is(&self.db, &id, "stopped").await?;
                if stopped {
                    return Ok((
                        id,
                        "Pipeline stopped before its permission profile was approved.".into(),
                    ));
                }
                update_pipeline(
                    &self.db,
                    &id,
                    PipelineUpdate {
                        status: Some("paused"),
                        summary: Some("Run permission profile was not approved; no stage has run."),
                        ..PipelineUpdate::default()
                    },
                )
                .await?;
                return Ok((id, "Permission profile not approved.".into()));
            }
            update_pipeline(
                &self.db,
                &id,
                PipelineUpdate {
                    status: Some("running"),
                    merge: Some(json!({ "permissionProfile": {
                        "profile": profile, "repoPath": profile["repoPath"],
                        "approvedBy": cfg.user_id,
                        "approvedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    }})),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
            if profile["overnight"] == true {
                cfg.attended = Some(false);
            }
            approved_run_gates = profile["autoApproveGates"] == true;
        }
        let run = Run {
            id: id.clone(),
            cfg: &cfg,
            specs,
            graph,
            cancel: CancellationToken::new(),
            recheck_environment: None,
            recheck_policy: None,
            approved_run_gates,
        };
        let result = self.run_graph(&run, None).await?;
        Ok((id, result))
    }

    /// `pause`: a request the walker honours at the next node boundary.
    ///
    /// # Errors
    /// Database failures.
    pub async fn pause(&self, pipeline_id: &str) -> Result<bool> {
        request_pause(&self.db, pipeline_id).await
    }

    /// `stop`: mark the run stopped, cancel its walk, and put interrupted
    /// nodes back to `pending` so a resume re-runs them.
    ///
    /// # Errors
    /// Database failures.
    pub async fn stop(&self, pipeline_id: &str, actor: Option<&StopActor>) -> Result<bool> {
        stop_pipeline(&self.db, pipeline_id, actor, || {
            if let Some(c) = lock(&self.controllers).get(pipeline_id) {
                c.cancel();
            }
        })
        .await
    }

    /// The live walk's cancellation (`signals.get(pipelineId)`), for an
    /// effect that waits on its behalf.
    #[must_use]
    pub fn cancellation(&self, pipeline_id: &str) -> Option<CancellationToken> {
        lock(&self.controllers).get(pipeline_id).cloned()
    }

    /// `reconcileInterrupted`: boot sweep turning runs a dead process left
    /// `running` / `awaiting_approval` into resumable `paused` ones.
    ///
    /// # Errors
    /// Database failures.
    pub async fn reconcile_interrupted(&self) -> Result<u64> {
        let ids: Vec<String> = sqlx::query_scalar(
            "UPDATE pipelines SET status = 'paused',
                summary = 'Interrupted by a restart — resume to continue from the last checkpoint.',
                metadata = COALESCE(metadata, '{}'::jsonb) || jsonb_build_object('interruption',
                    jsonb_build_object('reason', 'server_restart', 'actor', 'server', 'at', now())),
                updated_at = now()
              WHERE status IN ('running', 'awaiting_approval') RETURNING id::text",
        )
        .fetch_all(&self.db)
        .await?;
        if !ids.is_empty() {
            sqlx::query("UPDATE pipeline_nodes SET status = 'pending' WHERE pipeline_id = ANY($1::uuid[]) AND status IN ('running', 'awaiting_approval')")
                .bind(&ids)
                .execute(&self.db)
                .await?;
        }
        Ok(ids.len() as u64)
    }

    /// `resume`: continue from the newest checkpoint, or rewind to `from_seq`
    /// (dropping the later ones). `specs` is the run's template, re-read by
    /// the caller; it must still compile to the persisted nodes.
    ///
    /// # Errors
    /// The run is live, has no readable checkpoint, its template changed, or
    /// a database failure.
    pub async fn resume(
        &self,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        from_seq: Option<i64>,
        fresh_attempt: bool,
    ) -> Result<String> {
        if !lock(&self.resuming).insert(pipeline_id.to_owned()) {
            return Err(invalid(format!(
                "Pipeline {pipeline_id} is already awaiting resume or running."
            )));
        }
        let result = self
            .resume_inner(cfg, pipeline_id, specs, from_seq, fresh_attempt)
            .await;
        self.clear_resume_watchdog(pipeline_id);
        if let Err(e) = &result
            && let Ok(Some(p)) = get_pipeline(&self.db, pipeline_id).await
            && !matches!(
                p.status.as_str(),
                "running" | "paused" | "stopped" | "completed" | "failed"
            )
        {
            set_status(
                &self.db,
                pipeline_id,
                "failed",
                &format!("Resume failed: Error: {e}"),
            )
            .await?;
        }
        lock(&self.resuming).remove(pipeline_id);
        result
    }

    async fn resume_inner(
        &self,
        cfg: &RunConfig,
        pipeline_id: &str,
        specs: &[StageSpec],
        from_seq: Option<i64>,
        fresh_attempt: bool,
    ) -> Result<String> {
        let p = get_pipeline(&self.db, pipeline_id)
            .await?
            .ok_or_else(|| invalid(format!("Pipeline {pipeline_id} not found.")))?;
        if matches!(p.status.as_str(), "running" | "awaiting_approval") {
            return Err(invalid(format!(
                "Pipeline {pipeline_id} is already {}.",
                p.status
            )));
        }
        if lock(&self.walking).contains(pipeline_id) {
            return Err(invalid(format!(
                "Pipeline {pipeline_id} is already being walked in this process."
            )));
        }
        // #27: a recovery record the coordinator request names must be
        // resolved first.
        control::refuse_unresolved_recovery(&self.db, pipeline_id, &p.metadata).await?;
        let (seq, state) = get_checkpoint(&self.db, pipeline_id, from_seq)
            .await?
            .ok_or_else(|| {
                invalid(format!(
                    "Pipeline {pipeline_id} has no checkpoint to resume from."
                ))
            })?;
        let mut resume = WalkState::hydrate(&state).ok_or_else(|| {
            invalid(format!(
                "Checkpoint {seq} does not hold a readable walk state."
            ))
        })?;
        set_status(
            &self.db,
            pipeline_id,
            "planning",
            "Scheduling resume from the saved checkpoint.",
        )
        .await?;
        let cancel = CancellationToken::new();
        self.watch_resume(pipeline_id, &cancel);

        let max_retries = p
            .metadata
            .get("maxRetries")
            .and_then(Value::as_u64)
            .and_then(|m| u32::try_from(m).ok());
        let (specs, graph) = compile(specs, max_retries).map_err(|e| {
            invalid(format!(
                "Pipeline \"{}\" no longer compiles: {e}",
                cfg.type_
            ))
        })?;
        let persisted: HashSet<String> = get_nodes(&self.db, pipeline_id)
            .await?
            .into_iter()
            .map(|n| n.node_key)
            .collect();
        let missing: Vec<&str> = graph
            .nodes
            .iter()
            .filter(|n| !persisted.contains(&n.key))
            .map(|n| n.key.as_str())
            .collect();
        if !missing.is_empty() || persisted.len() != graph.nodes.len() {
            return Err(invalid(format!(
                "Recipe \"{}\" has changed since this run started ({}). Start a new run instead of resuming this one.",
                cfg.type_,
                if missing.is_empty() {
                    "node count differs".to_owned()
                } else {
                    format!("new nodes {}", missing.join(", "))
                }
            )));
        }
        // A resume of the end-of-run evidence check re-enters no stage, so
        // stage visits alone are no reason to review a replay.
        {
            let review_run = Run {
                id: pipeline_id.to_owned(),
                cfg,
                specs: Vec::new(),
                graph: PipelineGraph::default(),
                cancel: cancel.clone(),
                recheck_environment: None,
                recheck_policy: None,
                approved_run_gates: false,
            };
            let prior_visits = resume.final_evidence.is_none()
                && get_nodes(&self.db, pipeline_id)
                    .await?
                    .iter()
                    .any(|n| n.visits > 0);
            let after_limit =
                from_seq.is_none() && p.status == "paused" && p.metadata["quotaWait"] == true;
            self.review_replay(&review_run, &p, prior_visits, after_limit)
                .await?;
        }
        // #7 (deviation from Node, which refuses before `resumeAfter`): a
        // resume is the user's override and releases every item hold.
        crate::pipeline_sched::release_holds(&self.db, pipeline_id).await?;
        let mut settled = vec![
            "pauseRequested",
            "resumeAfter",
            "deferredItemId",
            "deferredReason",
            "deferredWakeError",
            "quotaWait",
        ];
        // A rewind runs stages again that were signed off for another try.
        if from_seq.is_some() {
            settled.extend(["quotaApproved", "quotaWaits"]);
        }
        update_pipeline(
            &self.db,
            pipeline_id,
            PipelineUpdate {
                drop: &settled,
                ..PipelineUpdate::default()
            },
        )
        .await?;
        if from_seq.is_some() {
            sqlx::query(
                "DELETE FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid AND seq > $2",
            )
            .bind(pipeline_id)
            .bind(seq)
            .execute(&self.db)
            .await?;
        }
        // A resume after an environment block or an approved policy repair
        // on the resumed node runs a fresh attempt that checks again.
        let current = resume.current_item_id.as_deref();
        let recheck_environment = p
            .metadata
            .get("environmentBlock")
            .filter(|b| from_seq.is_none() && rechecks(Some(b), &resume.cursor, current))
            .cloned();
        let profile = &p.metadata["permissionProfile"];
        let recheck_policy = p
            .metadata
            .get("coordinatorRequest")
            .filter(|c| {
                from_seq.is_none()
                    && rechecks(Some(c), &resume.cursor, current)
                    && c["reason"]
                        .as_str()
                        .is_some_and(|r| r.contains("Policy enforcement requires repair:"))
                    && profile["approvedBy"].as_str() == Some(p.user_id.as_str())
                    && profile["profile"]["executionScope"] == "run"
            })
            .cloned();
        if fresh_attempt || recheck_environment.is_some() || recheck_policy.is_some() {
            resume.attempt_id = None;
            resume.partial = None;
        }
        update_pipeline(
            &self.db,
            pipeline_id,
            PipelineUpdate {
                status: Some("running"),
                current_node_key: Some(&resume.cursor),
                summary: Some(&format!("Resumed from stage {}.", resume.cursor)),
                ..PipelineUpdate::default()
            },
        )
        .await?;
        let mut cfg = cfg.clone();
        cfg.title.clone_from(&p.title);
        cfg.description.clone_from(&p.description);
        let run = Run {
            id: pipeline_id.to_owned(),
            cfg: &cfg,
            specs,
            graph,
            cancel,
            recheck_environment,
            recheck_policy,
            approved_run_gates: p.metadata["permissionProfile"]["profile"]["autoApproveGates"]
                == json!(true),
        };
        Box::pin(self.run_graph(&run, Some(resume))).await
    }

    /// `runGraphInner`: the lease, the cancellation, and the terminal
    /// bookkeeping around [`Self::walk`].
    async fn run_graph(&self, run: &Run<'_>, resume: Option<WalkState>) -> Result<String> {
        if !lock(&self.walking).insert(run.id.clone()) {
            return Err(invalid(format!(
                "Pipeline {} is already being walked in this process.",
                run.id
            )));
        }
        lock(&self.controllers).insert(run.id.clone(), run.cancel.clone());
        // Lanes walk inside this run, so their denials count here too.
        let previous_denials = match get_pipeline(&self.db, &run.id).await {
            Ok(p) => p.map_or(0, |p| denial_records(&p.metadata).len()),
            Err(_) => 0,
        };
        let span = octipus_core::telemetry::pipeline_run(&run.id, &run.cfg.session_id);
        let outcome = match self.settle_auth(run).await {
            Ok(()) => {
                Box::pin(self.walk(run, resume))
                    .instrument(span.clone())
                    .await
            }
            Err(e) => Err(e),
        };
        if outcome.is_err() {
            octipus_core::telemetry::fail(&span, "PipelineError");
        }
        let result = self.settle(run, outcome).await;
        if let Err(err) = self.deliver_result(run).await {
            tracing::error!(%err, pipeline_id = run.id, "Could not deliver the pipeline result to its session");
        }
        if let Err(err) = self.publish_overnight_summary(run, previous_denials).await {
            tracing::error!(%err, pipeline_id = run.id, "Could not publish overnight denial summary");
        }
        lock(&self.walking).remove(&run.id);
        lock(&self.controllers).remove(&run.id);
        result
    }

    /// `runGraphInner`'s `finally`: an overnight run that recorded new
    /// denials while it walked posts them to its session as a system message
    /// and notifies the owner (`pipelineNewDenialSummary`).
    async fn publish_overnight_summary(&self, run: &Run<'_>, previous: usize) -> Result<()> {
        let Some(current) = get_pipeline(&self.db, &run.id).await? else {
            return Ok(());
        };
        let overnight = current.metadata["permissionProfile"]["profile"]["overnight"]
            .as_bool()
            .unwrap_or(false);
        let Some((body, new_count, total)) = (if overnight {
            new_denial_summary(&current.metadata, &current.status, previous)
        } else {
            None
        }) else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO messages (session_id, role, content, metadata) VALUES ($1::uuid, 'system', $2, $3::jsonb)",
        )
        .bind(&current.session_id)
        .bind(&body)
        .bind(
            json!({ "pipelineId": run.id, "pipelineEvent": "overnight_summary",
                    "newDenialCount": new_count, "totalDenialCount": total })
            .to_string(),
        )
        .execute(&self.db)
        .await?;
        self.effects
            .notify(Notice {
                user_id: current.user_id.clone(),
                kind: "pipeline_summary",
                title: "Overnight pipeline summary".to_owned(),
                body,
                pipeline_id: run.id.clone(),
            })
            .await;
        Ok(())
    }

    async fn settle(&self, run: &Run<'_>, outcome: Result<String>) -> Result<String> {
        let db = &self.db;
        let current = get_pipeline(db, &run.id).await?;
        let status = current.as_ref().map_or("", |p| p.status.as_str());
        let stopped = run.cancel.is_cancelled() && status != "failed";
        match outcome {
            Ok(_) if stopped => {
                set_status(db, &run.id, "stopped", STOPPED_SUMMARY).await?;
                Ok(STOPPED_SUMMARY.to_owned())
            }
            Ok(mut result) => {
                if status == "failed" {
                    let summary = current
                        .and_then(|p| p.summary)
                        .unwrap_or_else(|| result.clone());
                    let items = get_plan_items(db, &run.id).await?;
                    for i in items.iter().filter(|i| i.status == "running") {
                        update_item(db, &i.id, "failed", Some(&summary), None, false).await?;
                    }
                    if !result.contains("Remaining items:") {
                        let remaining: Vec<&str> = items
                            .iter()
                            .filter(|i| i.status != "done" && i.status != "skipped")
                            .map(|i| i.title.as_str())
                            .collect();
                        let list = if remaining.is_empty() {
                            "none".to_owned()
                        } else {
                            remaining.join("; ")
                        };
                        result.push_str(&format!(" Remaining items: {list}."));
                    }
                    update_pipeline(
                        db,
                        &run.id,
                        PipelineUpdate {
                            summary: Some(&result),
                            ..PipelineUpdate::default()
                        },
                    )
                    .await?;
                }
                Ok(result)
            }
            Err(e) => {
                if stopped {
                    set_status(db, &run.id, "stopped", STOPPED_SUMMARY).await?;
                } else if !matches!(status, "paused" | "stopped" | "failed") {
                    let items = get_plan_items(db, &run.id).await?;
                    let message = e.to_string();
                    for i in items.iter().filter(|i| i.status == "running") {
                        update_item(db, &i.id, "failed", Some(&message), None, false).await?;
                    }
                    let remaining: Vec<&str> = items
                        .iter()
                        .filter(|i| i.status != "done" && i.status != "skipped")
                        .map(|i| i.title.as_str())
                        .collect();
                    let list = if remaining.is_empty() {
                        "none".to_owned()
                    } else {
                        remaining.join("; ")
                    };
                    set_status(
                        db,
                        &run.id,
                        "failed",
                        &format!("Pipeline execution failed: {message}. Remaining items: {list}."),
                    )
                    .await?;
                }
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn walk(&self, run: &Run<'_>, resume: Option<WalkState>) -> Result<String> {
        let db = &self.db;
        let id = run.id.as_str();
        let cfg = run.cfg;
        let mut nodes: HashMap<String, NodeRow> = get_nodes(db, id)
            .await?
            .into_iter()
            .map(|n| (n.node_key.clone(), n))
            .collect();
        let mut s = WalkState::fresh(&run.graph.entry_key);
        let mut cursor: Option<String> = Some(run.graph.entry_key.clone());
        let mut previous_raw = String::new();
        let mut stopped_short: Option<StoppedShort> = None;
        let mut unescalated: Option<StoppedShort> = None;
        let mut current_item: Option<PlanItem> = None;
        let mut resumed_attempt: Option<String> = None;
        let mut resumed_partial: Option<StagePartial> = None;
        let mut ev = Evidence {
            hooks: self.effects.evidence_hooks_configured().await,
            produces: run
                .graph
                .nodes
                .iter()
                .filter_map(|n| run.spec(n))
                .any(|s| s.produces_artifacts),
            ..Evidence::default()
        };
        // The last node visited: the end-of-run evidence check records
        // itself there.
        let mut last_node: Option<NodeRow> = None;

        if let Some(r) = resume {
            resumed_attempt.clone_from(&r.attempt_id);
            resumed_partial.clone_from(&r.partial);
            cursor = Some(r.cursor.clone());
            let final_evidence = r.final_evidence.clone();
            current_item = self.restore(run, &mut s, r, false).await?;
            let loop_head = cursor
                .as_deref()
                .and_then(|c| run.node(c))
                .and_then(|n| n.parent_key.clone());
            if let (Some(item), Some(head)) = (&current_item, &loop_head)
                && item.status == "skipped"
            {
                let _ = item;
                cursor = Some(head.clone());
                current_item = None;
                resumed_attempt = None;
                resumed_partial = None;
            } else if let Some(item) = current_item.as_mut()
                && matches!(item.status.as_str(), "failed" | "pending")
            {
                update_item(db, &item.id, "running", None, None, false).await?;
                "running".clone_into(&mut item.status);
            }
            // #50: a scope rewritten while the run was stopped restarts the
            // item at the first stage of its body (Implementation).
            if let (Some(item), Some(head)) = (&current_item, &loop_head)
                && let Some(first) = self.scope_restart(run, head, &item.id).await?
            {
                cursor = Some(first);
                resumed_attempt = None;
                resumed_partial = None;
                s.pending_feedback.clear();
            }
            if let Some(f) = final_evidence {
                // Paused at the end-of-run evidence check: run only that check again.
                let Some(last) = nodes.get(&f.node_key) else {
                    return Err(invalid(format!(
                        "Checkpoint names an unknown node \"{}\" for the end-of-run evidence check.",
                        f.node_key
                    )));
                };
                last_node = Some(last.clone());
                cursor = None;
            }
        }

        while let Some(mut cur) = cursor.clone() {
            let mut persisted = get_pipeline(db, id).await?;
            if let Some(p) = &persisted
                && matches!(p.status.as_str(), "paused" | "stopped")
            {
                return Ok(p
                    .summary
                    .clone()
                    .unwrap_or_else(|| "Pipeline paused.".to_owned()));
            }
            if persisted
                .as_ref()
                .is_some_and(|p| truthy(p.metadata.get("pendingItemEdits").unwrap_or(&Value::Null)))
            {
                // Plan edits the user queued while the run walked: applied at
                // the node boundary; a skipped active item goes back to its head.
                apply_item_edits(db, id).await.map_err(invalid)?;
                persisted = get_pipeline(db, id).await?;
                if let Some(item) = &current_item {
                    current_item = get_plan_items(db, id)
                        .await?
                        .into_iter()
                        .find(|i| i.id == item.id);
                    let head = run.node(&cur).and_then(|n| n.parent_key.clone());
                    if let (Some(item), Some(head)) = (&current_item, head)
                        && item.status == "skipped"
                    {
                        cur = head;
                        current_item = None;
                        resumed_attempt = None;
                        resumed_partial = None;
                    }
                }
            }
            // #9: an item skipped directly (not through a queued edit), as
            // when a skip withdraws the decision it waits on, leaves here.
            if let Some(item) = &current_item
                && let Some(head) = run.node(&cur).and_then(|n| n.parent_key.clone())
                && item_status(db, &item.id).await? == "skipped"
            {
                cur = head;
                current_item = None;
                resumed_attempt = None;
                resumed_partial = None;
            }
            let is_resumed_attempt = resumed_attempt.is_some();
            let attempt_id = resumed_attempt
                .take()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let item_id = current_item.as_ref().map(|i| i.id.clone());
            let partial = resumed_partial
                .take()
                .filter(|p| p.attempt_id == attempt_id && p.item_id == item_id);
            s.cursor.clone_from(&cur);
            s.current_item_id.clone_from(&item_id);
            s.attempt_id = Some(attempt_id.clone());
            s.partial.clone_from(&partial);

            // A pending item ahead of the active one is a prerequisite: park
            // the active item's walk in `deferredItems` and go back to the head.
            // #3 #7 #43 #46: so is an active item that now waits itself (a
            // hold, a new dependency): it parks and the next item runs.
            if let Some(item) = &current_item {
                let plan = crate::pipeline_sched::Plan::load(db, id).await?;
                let now = chrono::Utc::now();
                let priority = plan.priority();
                let active = plan.items.iter().find(|i| i.id == item.id);
                let prerequisite = active.and_then(|a| {
                    plan.waits(&a.id, now).map(|_| a).or_else(|| {
                        // A finished item never parks: a released hold may
                        // outrank it, but its walk is over.
                        plan.pick(now).filter(|p| {
                            a.status != "done" && plan.rank(p, &priority) < plan.rank(a, &priority)
                        })
                    })
                });
                let gnode = run.node(&cur);
                let head = gnode.and_then(|n| n.parent_key.clone()).or_else(|| {
                    (gnode.map(|n| n.kind) == Some(NodeKind::Foreach)).then(|| cur.clone())
                });
                let auditor = head.as_deref().and_then(|h| {
                    run.body(h)
                        .into_iter()
                        .find(|n| run.spec(n).is_some_and(StageSpec::is_qa))
                        .map(|n| n.key.clone())
                });
                let resume_cursor = if gnode.and_then(|n| n.parent_key.as_ref()).is_some() {
                    Some(cur.clone())
                } else {
                    auditor
                };
                if let (Some(_), Some(head), Some(rc)) = (prerequisite, head, resume_cursor) {
                    let mut saved = s.clone();
                    saved.cursor.clone_from(&rc);
                    if gnode.map(|n| n.kind) == Some(NodeKind::Foreach) {
                        saved.previous_output = s
                            .judged_context
                            .get(&rc)
                            .cloned()
                            .unwrap_or_else(|| s.previous_output.clone());
                    }
                    let latest = get_pipeline(db, id).await?;
                    let existing = latest
                        .as_ref()
                        .and_then(|p| p.metadata.get("deferredItems"))
                        .and_then(|d| d.get(&item.id))
                        .cloned();
                    let entry = existing.unwrap_or_else(|| saved.to_json());
                    merge_entry(db, id, "deferredItems", &item.id, entry).await?;
                    update_item(db, &item.id, "pending", None, None, false).await?;
                    cursor = Some(head);
                    current_item = None;
                    continue;
                }
            }
            save_checkpoint(&mut *db.acquire().await?, id, &cur, &s.to_json()).await?;

            let node_name = run.node(&cur).map_or_else(
                || cur.clone(),
                |n| {
                    nodes
                        .get(&n.key)
                        .map_or_else(|| n.name.clone(), |r| r.name.clone())
                },
            );
            if self.pause_requested(id).await? {
                set_status(
                    db,
                    id,
                    "paused",
                    &format!("Paused at \"{node_name}\". Resume to continue from here."),
                )
                .await?;
                return Ok(format!("Pipeline paused before \"{node_name}\"."));
            }

            // Token pool, at the node boundary. The active item's body (and
            // its loop head) may finish; anything else pauses.
            let pool = persisted
                .as_ref()
                .and_then(|p| p.metadata.get("tokenBudget"))
                .and_then(Value::as_i64)
                .unwrap_or(cfg.default_token_budget);
            let spent: i64 = nodes.values().map(|n| n.tokens_used).sum();
            let budget_node = run.node(&cur);
            let finishing_item = current_item.is_some()
                && budget_node
                    .is_some_and(|n| n.parent_key.is_some() || n.kind == NodeKind::Foreach);
            // A supervising goal's spent budget pauses even a finishing item.
            let companion = companion_stage::exhausted(db, id).await?;
            let summary = if companion {
                Some(companion_stage::BUDGET_EXHAUSTED.to_owned())
            } else {
                pool_exhausted_summary(pool, spent, &node_name)
            };
            if let Some(summary) = summary
                && (companion || !finishing_item)
            {
                set_status(db, id, "paused", &summary).await?;
                record_run_event(
                    db,
                    &cfg.session_id,
                    "pipeline",
                    id,
                    "budget_exhausted",
                    json!({ "pool": pool, "spent": spent, "nodeKey": cur }),
                )
                .await;
                return Ok(summary);
            }
            // 80% of the pool: warn once (`budgetWarning`); the current item
            // finishes, the item boundary decides whether to go on.
            #[allow(clippy::cast_precision_loss)] // token counts stay below 2^53
            let warn = pool > 0 && spent as f64 >= pool as f64 * 0.8;
            if warn
                && !persisted.as_ref().is_some_and(|p| {
                    truthy(p.metadata.get("budgetWarning").unwrap_or(&Value::Null))
                })
            {
                let items = get_plan_items(db, id).await?;
                let all: Vec<NodeRow> = nodes.values().cloned().collect();
                let meta = persisted
                    .as_ref()
                    .map_or(Value::Null, |p| p.metadata.clone());
                let budget = pipeline_budget(&meta, &all, &items, pool);
                update_pipeline(
                    db,
                    id,
                    PipelineUpdate {
                        merge: Some(json!({ "budgetWarning": budget })),
                        ..PipelineUpdate::default()
                    },
                )
                .await?;
                let projected = match &budget["projectedRemainingTokens"] {
                    Value::Null => "not enough evidence".to_owned(),
                    v => v.to_string(),
                };
                self.effects
                    .notify(Notice {
                        user_id: cfg.user_id.clone(),
                        kind: "pipeline_budget",
                        title: "Pipeline token pool is at least 80% spent".to_owned(),
                        body: format!(
                            "{}% spent. Projected remaining: {projected} tokens. The current item will finish verification. A budget acknowledgement is required only if projected remaining work exceeds the pool.",
                            js_round(budget["percent"].as_f64())
                        ),
                        pipeline_id: id.to_owned(),
                    })
                    .await;
            }

            s.steps = s.steps.saturating_add(1);
            if s.steps > MAX_STEPS {
                set_status(
                    db,
                    id,
                    "failed",
                    &format!(
                        "Pipeline exceeded {MAX_STEPS} node visits — the graph is not converging."
                    ),
                )
                .await?;
                return Ok(format!(
                    "Pipeline stopped: exceeded {MAX_STEPS} node visits without finishing."
                ));
            }
            let (Some(gnode), Some(node)) = (run.node(&cur).cloned(), nodes.get_mut(&cur)) else {
                set_status(db, id, "failed", &format!("Unknown node '{cur}'.")).await?;
                return Ok(format!("Pipeline failed: unknown node '{cur}'."));
            };
            last_node = Some(node.clone());
            let running = format!(
                "Running \"{}\"{}.",
                node.name,
                current_item
                    .as_ref()
                    .map(|i| format!(" for \"{}\"", i.title))
                    .unwrap_or_default()
            );
            update_pipeline(
                db,
                id,
                PipelineUpdate {
                    current_node_key: Some(&cur),
                    status: Some("running"),
                    summary: Some(&running),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
            node.visits += 1;
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    visits: Some(node.visits),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            let node = node.clone();
            let spec = run.spec(&gnode).cloned();

            let outcome;
            if gnode.kind == NodeKind::Step
                && node.requires_approval
                && !s.previous_output.is_empty()
            {
                let auto = spec.as_ref().is_some_and(|sp| sp.auto_approve_unattended)
                    && cfg.attended == Some(false);
                match self.approve_step(run, &node, &s, auto, false).await? {
                    Approval::Stop | Approval::Wait => {
                        return Ok(format!("Pipeline stopped at \"{}\".", node.name));
                    }
                    Approval::Skip => {
                        set_node_status(db, &node.id, "skipped").await?;
                        let skipped = if spec.as_ref().is_some_and(StageSpec::is_qa) {
                            NodeOutcome::QaPass
                        } else {
                            NodeOutcome::Ok
                        };
                        let Some(edge) = select_edge(&run.graph, &cur, skipped, &trav(&s)).cloned()
                        else {
                            stopped_short = route_exhausted(&run.graph, &cur, skipped, &trav(&s))
                                .then(|| StoppedShort {
                                    node: node.name.clone(),
                                    outcome: outcome_str(skipped),
                                    evidence: None,
                                });
                            break;
                        };
                        *s.traversals.entry(edge.id()).or_insert(0) += 1;
                        cursor = Some(edge.to.clone());
                        continue;
                    }
                    Approval::Go => {}
                }
            }

            // `pipeline.stage`: this visit (the serial walker and the lanes alike).
            let stage = stage_span(run, &cur, gnode.kind, spec.as_ref());
            match gnode.kind {
                NodeKind::Human => {
                    let feedback = s.pending_feedback.remove(&cur);
                    let Some(answer) = self
                        .run_human(
                            run,
                            &node,
                            spec.as_ref(),
                            &s.previous_output,
                            feedback.as_ref(),
                            false,
                        )
                        .instrument(stage.clone())
                        .await
                        .inspect_err(|_| stage_failed(&stage))?
                    else {
                        return Ok(format!(
                            "Pipeline paused at \"{}\": no answer. Resume to ask again.",
                            node.name
                        ));
                    };
                    s.previous_output.clone_from(&answer);
                    previous_raw = answer;
                    s.pipeline_sources.push(format!(
                        "stage({}: {}/human)",
                        node.ordinal + 1,
                        node.name
                    ));
                    outcome = NodeOutcome::Ok;
                }
                NodeKind::Foreach => {
                    let body = run.body(&cur);
                    let max_items = body
                        .iter()
                        .find_map(|n| run.spec(n).and_then(|sp| sp.max_plan_items));
                    let first = body.first().and_then(|n| run.spec(n));
                    let auto = first.is_some_and(|sp| sp.auto_approve_unattended)
                        && cfg.attended == Some(false);
                    let step = self
                        .run_foreach(
                            run,
                            &node,
                            current_item.as_ref(),
                            &s.previous_output,
                            max_items,
                            auto,
                        )
                        .instrument(stage.clone())
                        .await
                        .inspect_err(|_| stage_failed(&stage))?;
                    if let Some(stopped) = step.stopped {
                        return Ok(stopped);
                    }
                    if step.outcome == NodeOutcome::LoopNext
                        && let Some(item) = &step.item
                        && let Some(git) = self.lane_mode(run, &cur).await?
                    {
                        // Lanes take the loop over (R2); the head runs again
                        // afterwards to close it or skip what the cap left.
                        update_item(db, &item.id, "pending", None, None, false).await?;
                        match self.run_lanes(run, &cur, &s, git).await? {
                            Lanes::Stopped(r) => return Ok(r),
                            Lanes::Drained(d) => {
                                if !d.failed.is_empty() {
                                    let summary = format!(
                                        "Plan items failed in their lanes: {}.",
                                        d.failed.join("; ")
                                    );
                                    set_status(db, id, "failed", &summary).await?;
                                    return Ok(summary);
                                }
                                if !d.output.is_empty() {
                                    s.previous_output.clone_from(&d.output);
                                    previous_raw = d.output;
                                }
                                s.pipeline_sources.extend(d.sources);
                                s.steps = s.steps.saturating_add(d.steps);
                                if unescalated.is_none() {
                                    unescalated = d.unescalated;
                                }
                                nodes = get_nodes(db, id)
                                    .await?
                                    .into_iter()
                                    .map(|n| (n.node_key.clone(), n))
                                    .collect();
                                current_item = None;
                                // The lanes changed the merged tree: the
                                // end-of-run hooks judge it.
                                ev.passed = false;
                                cursor = Some(cur);
                                continue;
                            }
                        }
                    }
                    current_item = step.item;
                    outcome = step.outcome;
                    if outcome == NodeOutcome::LoopNext
                        && let Some(item) = &current_item
                    {
                        let latest = get_pipeline(db, id).await?;
                        let saved = latest
                            .as_ref()
                            .and_then(|p| p.metadata.get("deferredItems"))
                            .and_then(|d| d.get(&item.id))
                            .and_then(WalkState::hydrate);
                        if let Some(saved) = saved {
                            let prerequisite_output = s.previous_output.clone();
                            let mut remaining = latest
                                .as_ref()
                                .and_then(|p| p.metadata.get("deferredItems"))
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default();
                            remaining.remove(&item.id);
                            resumed_attempt.clone_from(&saved.attempt_id);
                            resumed_partial.clone_from(&saved.partial);
                            let saved_cursor = saved.cursor.clone();
                            current_item = self.restore(run, &mut s, saved.clone(), true).await?;
                            s.previous_output.push_str(&format!(
                                "\n\nCompleted prerequisite evidence: {}",
                                tail(&prerequisite_output, 8000)
                            ));
                            let mut checkpoint = saved;
                            checkpoint.previous_output.clone_from(&s.previous_output);
                            checkpoint.steps = s.steps;
                            checkpoint.traversals.clone_from(&s.traversals);
                            checkpoint.pipeline_sources.clone_from(&s.pipeline_sources);
                            save_checkpoint(
                                &mut *db.acquire().await?,
                                id,
                                &saved_cursor,
                                &checkpoint.to_json(),
                            )
                            .await?;
                            update_pipeline(
                                db,
                                id,
                                PipelineUpdate {
                                    merge: Some(json!({ "deferredItems": remaining })),
                                    ..PipelineUpdate::default()
                                },
                            )
                            .await?;
                            cursor = Some(saved_cursor);
                            continue;
                        }
                    }
                    if outcome == NodeOutcome::LoopNext {
                        // Per item: the body's retry budget and the handoff chain.
                        let mark = *s
                            .loop_marks
                            .entry(cur.clone())
                            .or_insert(s.handoff_chain.len());
                        s.handoff_chain.truncate(mark);
                        let body_keys = run.body_keys(Some(&cur));
                        for e in run
                            .graph
                            .edges
                            .iter()
                            .filter(|e| body_keys.contains(&e.from))
                        {
                            s.traversals.remove(&e.id());
                        }
                        s.qa_attempts.retain(|k, _| !body_keys.contains(k));
                    }
                }
                NodeKind::Step => {
                    let Some(spec) = spec.as_ref() else {
                        return Err(invalid(format!("Node '{cur}' has no template stage.")));
                    };
                    let before = if current_item.is_some() {
                        self.effects.workspace_head(None).await
                    } else {
                        None
                    };
                    match Box::pin(
                        self.visit_step(
                            run,
                            &mut s,
                            &gnode,
                            &node,
                            spec,
                            current_item.as_ref(),
                            &attempt_id,
                            is_resumed_attempt,
                            partial,
                            &mut previous_raw,
                            &mut nodes,
                            None,
                            &mut ev,
                        )
                        .instrument(stage.clone()),
                    )
                    .await
                    .inspect_err(|_| stage_failed(&stage))?
                    {
                        StepVisit::Stopped(r) | StepVisit::Blocked(r)
                            if self.item_waits(id, current_item.as_ref()).await? =>
                        {
                            // #3 #7: only this item waits; the boundary above parks it.
                            let title = current_item.as_ref().map_or("", |i| i.title.as_str());
                            set_status(
                                db,
                                id,
                                "running",
                                &format!("\"{title}\" waits; the other items continue. {r}"),
                            )
                            .await?;
                            cursor = Some(cur);
                            continue;
                        }
                        StepVisit::Stopped(r) | StepVisit::Failed(r) | StepVisit::Blocked(r) => {
                            return Ok(r);
                        }
                        StepVisit::Again => {
                            cursor = Some(cur);
                            continue;
                        }
                        StepVisit::AtCapacity => {
                            // Wait for a free agent slot and keep the place (R2).
                            tokio::time::sleep(CAPACITY_BACKOFF).await;
                            cursor = Some(cur);
                            continue;
                        }
                        StepVisit::Exhausted(short) => {
                            stopped_short = Some(short);
                            break;
                        }
                        StepVisit::Goto(to) => {
                            cursor = Some(to);
                            continue;
                        }
                        StepVisit::Unescalated(o, short) => {
                            unescalated = Some(short);
                            outcome = o;
                        }
                        StepVisit::Done(o) => {
                            if let (Some(item), Some(head)) =
                                (&current_item, gnode.parent_key.as_deref())
                                && let Some(to) = self
                                    .late_replay(
                                        run,
                                        head,
                                        &node,
                                        spec,
                                        item,
                                        None,
                                        before.as_deref(),
                                    )
                                    .await?
                            {
                                cursor = Some(to);
                                continue;
                            }
                            outcome = o;
                        }
                    }
                }
            }

            let Some(edge) = select_edge(&run.graph, &cur, outcome, &trav(&s)).cloned() else {
                stopped_short = unescalated.take().or_else(|| {
                    route_exhausted(&run.graph, &cur, outcome, &trav(&s)).then(|| StoppedShort {
                        node: node.name.clone(),
                        outcome: outcome_str(outcome),
                        evidence: None,
                    })
                });
                break;
            };
            *s.traversals.entry(edge.id()).or_insert(0) += 1;
            sqlx::query(
                "UPDATE pipeline_edges SET traversals = traversals + 1 WHERE pipeline_id = $1::uuid
                    AND from_node_key = $2 AND to_node_key = $3 AND condition = $4::pipeline_edge_condition",
            )
            .bind(id).bind(&edge.from).bind(&edge.to).bind(edge.condition.as_str())
            .execute(db)
            .await?;
            // A handoff only moving forward; a loop head hands nothing off.
            if gnode.kind != NodeKind::Foreach
                && matches!(
                    edge.condition,
                    EdgeCondition::Always | EdgeCondition::QaPass
                )
                && let Some(target) = nodes.get(&edge.to)
            {
                s.handoff_chain.push(handoff_between(
                    &node,
                    target,
                    &cfg.description,
                    &previous_raw,
                    &s.previous_output,
                ));
            }
            cursor = Some(edge.to.clone());
        }

        // The backstop: every route to `completed` passes here. If hooks
        // apply and the work as it stands has no passing result, they run
        // now, and a failure blocks completion (no stage is left to repair).
        if stopped_short.is_none()
            && ev.hooks
            && ev.produces
            && !ev.passed
            && let Some(last) = &last_node
        {
            let producer = run
                .graph
                .nodes
                .iter()
                .rev()
                .filter_map(|n| run.spec(n))
                .find(|s| s.produces_artifacts);
            let role = producer.map_or(last.role.as_str(), |p| p.role.as_str());
            match Box::pin(self.stage_evidence(run, last, role, "run:final".into(), 0)).await {
                EvidenceOutcome::Stopped => {
                    return Ok("Pipeline stopped while its evidence hooks ran.".to_owned());
                }
                EvidenceOutcome::Blocked(reason) => {
                    // A checkpoint AFTER the walk: a resume runs this check
                    // again and replays no stage.
                    let at_end = WalkState {
                        cursor: last.node_key.clone(),
                        previous_output: s.previous_output.clone(),
                        handoff_chain: s.handoff_chain.clone(),
                        pipeline_sources: s.pipeline_sources.clone(),
                        traversals: s.traversals.clone(),
                        loop_marks: s.loop_marks.clone(),
                        steps: s.steps,
                        evidence_repairs: s.evidence_repairs.clone(),
                        final_evidence: Some(FinalEvidence {
                            node_key: last.node_key.clone(),
                        }),
                        ..WalkState::default()
                    };
                    save_checkpoint(
                        &mut *db.acquire().await?,
                        id,
                        &last.node_key,
                        &at_end.to_json(),
                    )
                    .await?;
                    let attempt = uuid::Uuid::new_v4().to_string();
                    return Ok(
                        match Box::pin(self.pause_for(
                            run,
                            last,
                            Pause::Environment,
                            &format!("End-of-run evidence check: {reason}"),
                            &attempt,
                            None,
                            false,
                        ))
                        .await?
                        {
                            StepVisit::Blocked(summary) => summary,
                            _ => String::new(),
                        },
                    );
                }
                EvidenceOutcome::Unmatched(unmatched) => ev.note = Some(unmatched),
                EvidenceOutcome::Failed(results) => {
                    stopped_short = Some(StoppedShort {
                        node: last.name.clone(),
                        outcome: "evidence_failed",
                        evidence: Some((evidence_summary(&results), None)),
                    });
                }
                EvidenceOutcome::Passed(_) => {}
            }
        } else if stopped_short.is_none() && !ev.produces && ev.hooks {
            ev.note = Some("Evidence hooks are configured, but this run declares no artifact-producing stage, so none ran.".to_owned());
        }

        let summary = match &stopped_short {
            Some(StoppedShort {
                node,
                evidence: Some((detail, repairs)),
                ..
            }) => format!(
                "Pipeline \"{}\" FAILED at \"{node}\": {}so the deliverable was not accepted.\n\n{detail}\n\nLast output:\n\n{}",
                cfg.title,
                repairs.map_or_else(
                    || "the project's evidence hooks failed when the run was about to complete, with no stage left to repair the work, ".to_owned(),
                    |n| format!("the project's evidence hooks still fail after {n} repair attempt(s) (limit {EVIDENCE_REPAIR_LIMIT}), "),
                ),
                s.previous_output
            ),
            Some(short) => format!(
                "Pipeline \"{}\" STOPPED at \"{}\" ({}) — no route out of that stage was left to take, so the remaining stages never ran. Last output:\n\n{}",
                cfg.title, short.node, short.outcome, s.previous_output
            ),
            None => format!(
                "Pipeline \"{}\" completed successfully. Final output:\n\n{}",
                cfg.title, s.previous_output
            ),
        };
        let summary = match ev.note.as_deref().filter(|_| stopped_short.is_none()) {
            Some(note) => format!("{summary}\n\n_{note}_"),
            None => summary,
        };
        let summary = append_sources(summary, &s.pipeline_sources);
        update_pipeline(
            db,
            id,
            PipelineUpdate {
                status: Some(if stopped_short.is_some() {
                    "failed"
                } else {
                    "completed"
                }),
                summary: Some(&summary),
                completed: stopped_short.is_none(),
                ..PipelineUpdate::default()
            },
        )
        .await?;
        let mut data = json!({ "event": if stopped_short.is_some() { "pipeline_failed" } else { "pipeline_completed" },
                               "pipelineId": id, "title": cfg.title });
        if let Some(short) = &stopped_short {
            data["stoppedAt"] = json!(short.node);
            data["outcome"] = json!(short.outcome);
        }
        self.emit(run, data);
        Ok(summary)
    }

    /// `restoreWalk`. `deferred` keeps the prerequisite's counters outside
    /// the restored item's loop body.
    async fn restore(
        &self,
        run: &Run<'_>,
        s: &mut WalkState,
        r: WalkState,
        deferred: bool,
    ) -> Result<Option<PlanItem>> {
        let mut sources = r.pipeline_sources.clone();
        for src in &s.pipeline_sources {
            if !sources.contains(src) {
                sources.push(src.clone());
            }
        }
        let mut dedup = Vec::new();
        for src in sources {
            if !dedup.contains(&src) {
                dedup.push(src);
            }
        }
        let body_head = run.node(&r.cursor).and_then(|n| n.parent_key.clone());
        let body_keys = run.body_keys(body_head.as_deref());
        let mut traversals = if deferred {
            s.traversals.clone()
        } else {
            BTreeMap::new()
        };
        if deferred {
            for e in run
                .graph
                .edges
                .iter()
                .filter(|e| body_keys.contains(&e.from))
            {
                traversals.remove(&e.id());
            }
        }
        for (k, v) in &r.traversals {
            if !deferred
                || run
                    .graph
                    .edges
                    .iter()
                    .any(|e| &e.id() == k && body_keys.contains(&e.from))
            {
                traversals.insert(k.clone(), *v);
            }
        }
        let mut loop_marks = s.loop_marks.clone();
        loop_marks.extend(r.loop_marks.clone());
        let steps = s.steps.max(r.steps);
        let item_id = r.current_item_id.clone();
        *s = WalkState {
            traversals,
            loop_marks,
            pipeline_sources: dedup,
            steps,
            ..r
        };
        Ok(match item_id {
            Some(item) => get_plan_items(&self.db, &run.id)
                .await?
                .into_iter()
                .find(|i| i.id == item),
            None => None,
        })
    }

    /// `pauseRequested`: true once, then cleared. A person's pause also cancels
    /// a timed wake, so that it lasts.
    async fn pause_requested(&self, id: &str) -> Result<bool> {
        let requested = get_pipeline(&self.db, id)
            .await?
            .is_some_and(|p| p.metadata.get("pauseRequested").is_some_and(truthy));
        if requested {
            update_pipeline(
                &self.db,
                id,
                PipelineUpdate {
                    drop: &["pauseRequested", "resumeAfter", "quotaWait"],
                    ..PipelineUpdate::default()
                },
            )
            .await?;
        }
        Ok(requested)
    }

    async fn pause_for_exhausted_goal(&self, run: &Run<'_>, node_key: &str) -> Result<()> {
        let db = &self.db;
        let id = run.id.as_str();
        set_status(db, id, "paused", companion_stage::BUDGET_EXHAUSTED).await?;
        let pool = get_pipeline(db, id)
            .await?
            .and_then(|p| p.metadata.get("tokenBudget").and_then(Value::as_i64))
            .unwrap_or(run.cfg.default_token_budget);
        let spent: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(tokens_used), 0)::bigint FROM pipeline_nodes WHERE pipeline_id = $1::uuid",
        )
        .bind(id)
        .fetch_one(db)
        .await?;
        record_run_event(
            db,
            &run.cfg.session_id,
            "pipeline",
            id,
            "budget_exhausted",
            json!({ "pool": pool, "spent": spent, "nodeKey": node_key }),
        )
        .await;
        Ok(())
    }

    /// One visit of a `step` node: compose the prompt, run the stage, gate a
    /// QA verdict and decide the outcome.
    ///
    /// A stage under a supervising companion goal with an explicit budget
    /// runs on a reserved slice of it (`reserveCompanionStage`), released
    /// when the visit ends however it ends; nothing left pauses the run with
    /// the checkpoint kept.
    #[allow(clippy::too_many_arguments)]
    async fn visit_step(
        &self,
        run: &Run<'_>,
        s: &mut WalkState,
        gnode: &GraphNode,
        node: &NodeRow,
        spec: &StageSpec,
        item: Option<&PlanItem>,
        attempt_id: &str,
        resumed: bool,
        partial: Option<StagePartial>,
        previous_raw: &mut String,
        nodes: &mut HashMap<String, NodeRow>,
        lane_env: Option<(&str, &Arc<tokio::sync::Semaphore>)>,
        ev: &mut Evidence,
    ) -> Result<StepVisit> {
        let requested = node.max_tokens.map(i64::from);
        let cap = match companion_stage::reserve(&self.db, &run.id, requested).await? {
            StageReservation::Exhausted => {
                set_node_status(&self.db, &node.id, "pending").await?;
                self.pause_for_exhausted_goal(run, &gnode.key).await?;
                return Ok(StepVisit::Stopped(
                    companion_stage::BUDGET_EXHAUSTED.to_owned(),
                ));
            }
            StageReservation::Wait => {
                set_node_status(&self.db, &node.id, "pending").await?;
                set_status(&self.db, &run.id, "paused", companion_stage::BUDGET_WAIT).await?;
                return Ok(StepVisit::Stopped(companion_stage::BUDGET_WAIT.to_owned()));
            }
            StageReservation::Cap(cap) => Some(i32::try_from(cap).unwrap_or(i32::MAX)),
            StageReservation::None => None,
        };
        let visit = Box::pin(self.visit_step_inner(
            run,
            s,
            gnode,
            node,
            spec,
            item,
            attempt_id,
            resumed,
            partial,
            previous_raw,
            nodes,
            lane_env,
            ev,
            cap,
        ))
        .await;
        if cap.is_some()
            && let Err(err) = companion_stage::release(&self.db, &run.id).await
        {
            tracing::error!(%err, pipeline_id = run.id, "Could not release the companion stage reservation");
        }
        visit
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn visit_step_inner(
        &self,
        run: &Run<'_>,
        s: &mut WalkState,
        gnode: &GraphNode,
        node: &NodeRow,
        spec: &StageSpec,
        item: Option<&PlanItem>,
        attempt_id: &str,
        resumed: bool,
        partial: Option<StagePartial>,
        previous_raw: &mut String,
        nodes: &mut HashMap<String, NodeRow>,
        lane_env: Option<(&str, &Arc<tokio::sync::Semaphore>)>,
        ev: &mut Evidence,
        companion_cap: Option<i32>,
    ) -> Result<StepVisit> {
        let db = &self.db;
        let lane = lane_env.is_some();
        let cur = gnode.key.as_str();
        let is_qa = spec.is_qa();
        let in_loop = item.filter(|_| gnode.parent_key.is_some());
        // Criteria about the visible work plan are the coordinator's to meet
        // (`coordinatorCriterion`); the stage is judged on the rest.
        let (coordinator, acceptance): (Vec<String>, Vec<String>) = in_loop
            .map(|i| i.acceptance.clone())
            .unwrap_or_default()
            .into_iter()
            .partition(|c| coordinator_criterion(c));
        let mut coordinator_evidence = String::new();
        if !coordinator.is_empty() {
            let (revision, steps) = read_work_plan_steps(db, &run.cfg.session_id, &run.cfg.user_id)
                .await
                .map_err(invalid)?;
            if let Some(unmet) = coordinator
                .iter()
                .find(|c| !coordinator_criterion_satisfied(c, &steps))
            {
                return self
                    .pause_for(
                        run,
                        node,
                        Pause::Coordinator(COORDINATOR_ACTION),
                        &format!("Coordinator-owned criterion is unmet: {unmet}"),
                        attempt_id,
                        in_loop.map(|i| i.id.as_str()),
                        lane,
                    )
                    .await;
            }
            coordinator_evidence = format!(
                "Coordinator verified these visible-plan checks at revision {revision}: {}. Do not invoke coordinator-only plan tools; verify the product acceptance below.",
                coordinator.join("; ")
            );
        }
        if is_qa
            && s.pending_rejection.is_some()
            && let Some(judged) = s.judged_context.get(cur)
        {
            s.previous_output.clone_from(judged);
        }
        let handoff_text = if s.handoff_chain.is_empty() {
            String::new()
        } else {
            format_handoff_chain(&s.handoff_chain)
        };
        let context = if handoff_text.is_empty() {
            s.previous_output.clone()
        } else {
            handoff_text.clone()
        };
        let mut vars: Vec<(&str, &str)> = vec![
            ("description", &run.cfg.description),
            ("previousOutput", &context),
        ];
        vars.extend(run.cfg.params.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut input = expand_prompt_template(&spec.prompt_template, &vars);
        if spec.produces_plan {
            let existing = get_plan_items(db, &run.id).await?;
            if !existing.is_empty() {
                input.push_str("\n\nThe pipeline already contains the linked work plan. Call plan__list_items and refine it with plan__update_item. Preserve completed items and all remaining scope; do not append duplicates. Append only newly discovered work.\n");
                input.push_str(
                    &existing
                        .iter()
                        .map(|i| format!("- {}: [{}] {}", i.id, i.status, i.title))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
        }
        if let Some(i) = in_loop {
            input.push_str(&format!(
                "\n\n---\nCURRENT PLAN ITEM (#{}): {}",
                i.ordinal + 1,
                i.title
            ));
            if let Some(d) = i.detail.as_deref().filter(|d| !d.is_empty()) {
                input.push_str(&format!("\n{d}"));
            }
            if !acceptance.is_empty() {
                input.push_str(&format!(
                    "\n\nAcceptance criteria (QA will check each one):\n{}",
                    acceptance
                        .iter()
                        .map(|c| format!("- {c}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ));
            }
            input.push_str("\n\nWork ONLY on this item. Anything else you discover: add it to the plan with `plan__add_items` instead of doing it here.");
        }
        // Known issue #17: the user's run-level decisions reach every brief.
        let run_meta = get_pipeline(db, &run.id)
            .await?
            .map_or(Value::Null, |p| p.metadata);
        input.push_str(&run_decisions_brief(
            &run_meta,
            &node.name,
            &node.role,
            item.map(|i| i.id.as_str()),
        ));
        if let Some(i) = item {
            input.push_str(&item_edits_brief(&run_meta, &i.id));
        }
        let feedback = s.pending_feedback.remove(cur);
        if let Some(f) = &feedback {
            input = format!(
                "Previous attempt had issues:\n{}\n\nPlease fix these issues:\n{}\n\nOriginal task:\n{input}",
                f.feedback,
                f.issues.join("\n")
            );
        }
        if !coordinator_evidence.is_empty() {
            input = format!("{coordinator_evidence}\n\n{input}");
        }
        let emits_handoff = run.graph.edges.iter().any(|e| e.from == cur);
        if emits_handoff {
            input.push_str(HANDOFF_EMIT_INSTRUCTION);
        }
        let correcting = is_qa && s.pending_rejection.is_some() && s.rejected_report.is_some();
        // A project-wide check (hooks, `verifyCommand`) runs on the LAST plan
        // item only: item 1 of N legitimately fails it for the items nobody
        // has written yet. Never in a lane: its worktree lacks the siblings
        // merged meanwhile; the run's end judges the merged tree.
        let hooks_declared = is_qa && !lane && ev.hooks;
        let has_verify = spec
            .verify_command
            .as_deref()
            .is_some_and(|c| !c.is_empty());
        let last_item = !lane
            && match in_loop {
                Some(i) if is_qa && ((!correcting && has_verify) || hooks_declared) => {
                    is_final_plan_item(&get_plan_items(db, &run.id).await?, i)
                }
                _ => true,
            };
        // Evidence hooks, before anything is asked of the auditor, while the
        // work as it stands has no passing result.
        let evidence_key = format!("{}:{cur}", item.map_or("run", |i| i.id.as_str()));
        if hooks_declared && !ev.passed && ev.produces && last_item {
            let scope = match in_loop {
                Some(i) => format!("item:{}:node:{cur}", i.id),
                None => format!("run:node:{cur}"),
            };
            let used = s.evidence_repairs.get(&evidence_key).copied().unwrap_or(0);
            match self
                .stage_evidence(run, node, &spec.role, scope, used)
                .await
            {
                EvidenceOutcome::Stopped => {
                    return Ok(StepVisit::Stopped(
                        "Pipeline stopped while its evidence hooks ran.".to_owned(),
                    ));
                }
                EvidenceOutcome::Blocked(reason) => {
                    return self
                        .pause_for(
                            run,
                            node,
                            Pause::Environment,
                            &reason,
                            attempt_id,
                            item.map(|i| i.id.as_str()),
                            lane,
                        )
                        .await;
                }
                EvidenceOutcome::Unmatched(unmatched) => ev.note = Some(unmatched),
                EvidenceOutcome::Failed(results) => {
                    // Not accepted, whatever an auditor would say: the failure
                    // goes back to the auditor's `qa_fail` target on its own
                    // budget; an exhausted budget stops the run.
                    let detail = evidence_summary(&results);
                    let error = head(&format!("Evidence hooks failed:\n{detail}"), 8000);
                    update_node(
                        db,
                        &node.id,
                        NodeUpdate {
                            status: Some("failed"),
                            error: Some(Some(&error)),
                            ..NodeUpdate::default()
                        },
                    )
                    .await?;
                    let retry = run
                        .graph
                        .edges
                        .iter()
                        .find(|e| e.from == cur && e.condition == EdgeCondition::QaFail);
                    let Some(retry) = retry.filter(|_| used < EVIDENCE_REPAIR_LIMIT) else {
                        tracing::warn!(pipeline_id = %run.id, stage = %node.name, repairs = used,
                            "Evidence hooks still fail and no repair is left — stopping the pipeline");
                        return Ok(StepVisit::Exhausted(StoppedShort {
                            node: node.name.clone(),
                            outcome: "evidence_failed",
                            evidence: Some((detail, Some(used))),
                        }));
                    };
                    s.evidence_repairs.insert(evidence_key.clone(), used + 1);
                    s.pending_rejection = None;
                    s.rejected_report = None;
                    s.verdict_repairs.remove(&evidence_key);
                    s.pending_feedback.insert(
                        retry.to.clone(),
                        evidence_repair_feedback(&results, used + 1),
                    );
                    return Ok(StepVisit::Goto(retry.to.clone()));
                }
                EvidenceOutcome::Passed(results) => {
                    if !results.is_empty() {
                        ev.passed = true;
                        ev.last = results;
                    }
                }
            }
        }
        // Passing hooks for the work as it stands are the auditor's ground
        // truth, on a re-audit or contract retry of the same work too.
        if is_qa && ev.passed && !correcting {
            input = format!("{}\n\n---\n\n{input}", evidence_ground_truth(&ev.last));
        }
        // The command that DEFINES success, run once before the auditor's
        // turn, on the last plan item only, never in a lane and not on a
        // verdict correction. An unresolved `{{…}}` is no command at all.
        // The hooks executed what the auditor would have: it is judged as
        // not running commands, as with a `verifyCommand`.
        let mut framework_verified = is_qa && ev.passed;
        if is_qa
            && !correcting
            && let Some(template) = spec.verify_command.as_deref().filter(|c| !c.is_empty())
        {
            let command = js_trim(&expand_prompt_template(template, &vars)).to_owned();
            let unresolved = command.contains("{{");
            if unresolved {
                tracing::warn!(pipeline_id = %run.id, stage = %node.name, %command,
                    "Stage verifyCommand still holds an unresolved template reference — not running it");
            }
            if !command.is_empty() && !unresolved && last_item {
                let evidence = self
                    .effects
                    .verify_command(VerifyRun {
                        pipeline_id: run.id.clone(),
                        node_key: cur.to_owned(),
                        command,
                        role: spec.role.clone(),
                        tool_ids: spec.tool_ids.clone(),
                        cwd: None,
                    })
                    .await;
                if evidence.starts_with("ENVIRONMENT BLOCKED:")
                    || evidence.contains("\nENVIRONMENT BLOCKED:")
                {
                    return self
                        .pause_for(
                            run,
                            node,
                            Pause::Environment,
                            &evidence,
                            attempt_id,
                            item.map(|i| i.id.as_str()),
                            lane,
                        )
                        .await;
                }
                input = format!("{evidence}\n\n---\n\n{input}");
                framework_verified = true;
            }
        }
        let report_under_correction = if correcting {
            s.rejected_report.clone()
        } else {
            None
        };
        if is_qa {
            input = match &report_under_correction {
                Some(report) => qa_verdict_correction_input(
                    report,
                    s.pending_rejection.as_deref().unwrap_or_default(),
                    emits_handoff,
                    &acceptance,
                ),
                None => {
                    with_qa_verdict_contract(&input, s.pending_rejection.as_deref(), &acceptance)
                }
            };
            s.judged_context.insert(cur.to_owned(), context.clone());
        }
        let retry_key = format!("{}:{cur}", item.map_or("run", |i| i.id.as_str()));
        if correcting && s.verdict_repairs.get(&retry_key).copied().unwrap_or(0) == 0 {
            s.verdict_repairs.insert(retry_key.clone(), 1);
        }
        let retry_count = s.contract_retries.get(&retry_key).copied().unwrap_or(0);
        let retry_limit = spec.stage.max_retries.unwrap_or(3);
        if let Some(cf) = &s.contract_feedback {
            input.push_str(&format!("\n\nPrevious attempt failed its stage contract: {cf}\nCorrect this failure and provide evidence of the required work. If a real pending user decision blocks work, report blockedOnDecision with its plan item id and question. Do not fabricate edits, weaken assertions, or repeat a noisy benchmark to satisfy a file count."));
        }
        // Answers recorded for this item's earlier decisions (`userDecisions`).
        let decisions: Vec<Value> = match item {
            Some(i) => get_pipeline(db, &run.id)
                .await?
                .and_then(|p| {
                    p.metadata
                        .get("userDecisions")
                        .and_then(Value::as_array)
                        .cloned()
                })
                .unwrap_or_default()
                .into_iter()
                .filter(|d| {
                    let is = |k: &str| d.get(k).and_then(Value::as_str) == Some(i.id.as_str());
                    (is("blockedItemId") || is("itemId"))
                        && d.get("question").is_some_and(Value::is_string)
                        && d.get("response")
                            .and_then(Value::as_str)
                            .is_some_and(|r| !js_trim(r).is_empty())
                })
                .collect(),
            None => Vec::new(),
        };
        if !decisions.is_empty() {
            input.push_str(&format!("\n\nRECORDED USER DECISIONS: {}\nFollow these recorded answers for this item's required work; do not re-ask settled questions or invent a different rule.", octipus_models::js::stringify(&Value::Array(decisions.clone()))));
        }
        let verification_only = spec.produces_artifacts
            && decisions.iter().any(|d| {
                let is = |k: &str, v: &str| d.get(k).and_then(Value::as_str) == Some(v);
                item.is_some_and(|i| is("blockedItemId", &i.id))
                    && is("nodeKey", cur)
                    && is("attemptId", attempt_id)
            });
        if let Some(p) = &partial {
            input = format!("{}\n\n{input}", incomplete_attempt_note(&p.text));
        }
        let item_id = item.map(|i| i.id.as_str());
        if let Some(policy) = run
            .recheck_policy
            .as_ref()
            .filter(|r| rechecks(Some(r), cur, item_id))
        {
            input = format!(
                "PERMISSION RECHECK: The owner has approved run-wide shell work, including network/credential use, with no command list. Read the current get_cli_run_context. The previous refusal is historical, not a current permission decision. Perform the required verification using the current scope and report its actual result. Do not stop solely because an earlier command was refused or a legacy command list is empty. Honor any new refusal; do not repeat denied calls or redo completed implementation.\nPrevious policy report (historical): {}\n\n{input}",
                crate::text::js_string(&policy["reason"])
            );
        }
        let rechecking = rechecks(run.recheck_environment.as_ref(), cur, item_id);
        if let Some(block) = run.recheck_environment.as_ref().filter(|_| rechecking) {
            input = format!(
                "ENVIRONMENT RECHECK: The user resumed after a recorded environment failure. This is a fresh stage attempt. The prior failure is historical, not evidence of the current runtime. Run the previously blocked required command now using the current sandbox, and use its new exit code/output. Do not re-pause by quoting the old report. If it still fails, report the fresh command, cwd, error and time. A workstation run cannot substitute for this stage's sandbox execution. Do not redo completed implementation or unrelated stages.\nPrevious environment report (historical): {}\n\n{input}",
                crate::text::js_string(&block["reason"])
            );
            let p = get_pipeline(db, &run.id).await?;
            let mut stored = p
                .as_ref()
                .and_then(|p| p.metadata["environmentBlock"].as_object().cloned())
                .unwrap_or_default();
            for (k, v) in [
                ("nodeKey", json!(cur)),
                ("itemId", json!(item_id)),
                ("attemptId", json!(attempt_id)),
                (
                    "recheckingAt",
                    json!(
                        chrono::Utc::now()
                            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                            .to_string()
                    ),
                ),
            ] {
                stored.insert(k.to_owned(), v);
            }
            update_pipeline(
                db,
                &run.id,
                PipelineUpdate {
                    merge: Some(json!({ "environmentBlock": stored })),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
        }
        if spec.read_only {
            input = format!(
                "READ-ONLY STAGE: Do not edit product files, the contract/plan document, or the visible work plan. Put all evidence and proposed plan updates in your report/handoff for the coordinator to record. A brief asking to update the plan does not authorize this stage to write it.\n\n{input}"
            );
        }

        self.clear_resume_watchdog(&run.id);
        update_node(
            db,
            &node.id,
            NodeUpdate {
                input: Some(&input),
                status: Some("running"),
                error: Some(None),
                completed_at: Some(false),
                output: Some(None),
                ..NodeUpdate::default()
            },
        )
        .await?;
        let identity = json!({ "attemptId": attempt_id, "itemId": item_id,
            "itemTitle": item.map(|i| i.title.as_str()), "attempt": node.visits });
        let mut started = json!({ "event": "stage_started", "pipelineId": run.id, "stageId": node.id,
            "name": node.name, "role": node.role, "index": node.ordinal });
        merge_into(&mut started, &identity);
        self.emit(run, started);
        let mut stage = StageRun {
            pipeline_id: run.id.clone(),
            node_key: cur.to_owned(),
            name: node.name.clone(),
            role: node.role.clone(),
            visit: node.visits,
            input,
            stage_context: if correcting { String::new() } else { context },
            item: item.map(|i| (i.id.clone(), i.title.clone())),
            attempt_id: attempt_id.to_owned(),
            resumed,
            partial,
            emits_handoff,
            qa: is_qa.then(|| QaPrompt {
                rejection: s.pending_rejection.clone(),
                correcting_report: report_under_correction.clone(),
                acceptance: acceptance.clone(),
            }),
            max_tokens: companion_cap.or(node.max_tokens),
            cancel: run.cancel.clone(),
            cwd: lane_env.map(|(cwd, _)| cwd.to_owned()),
            heavy_gate: lane_env.map(|(_, heavy)| Arc::clone(heavy)),
            keep_free_slots: usize::from(lane),
            verification_only,
            framework_verified,
            spec: spec.clone(),
            excluded_providers: Vec::new(),
        };
        let mut recheck_corrected = false;
        let mut redispatched = false;
        // One attempt may run the worker more than once: after a recorded
        // user decision and after one environment-report correction
        // (`runStepNode` calling itself).
        // A stage that may change files makes passing evidence stale; a
        // read-only one keeps it while its snapshot could see the workspace
        // (`evidenceAfterStage`, below on its reply).
        if !spec.read_only {
            ev.passed = false;
        }
        let (raw, output) = loop {
            // What runs this attempt, recorded before it starts; its quota is
            // unknown until it completes or runs out.
            let mut provider = self.effects.stage_model(&stage).await;
            provider.insert("quota".into(), json!("unknown"));
            provider.insert(
                "updatedAt".into(),
                json!(
                    chrono::Utc::now()
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string()
                ),
            );
            // In SQL: parallel lanes write their own nodes' entries.
            sqlx::query(
                "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{stageProviders}',
                    COALESCE(metadata->'stageProviders', '{}'::jsonb) || jsonb_build_object($2::text, $3::jsonb)),
                    updated_at = now()
                  WHERE id = $1::uuid",
            )
            .bind(&run.id)
            .bind(cur)
            .bind(Value::Object(provider).to_string())
            .execute(db)
            .await?;
            if spec.reviews() {
                self.warn_same_model(run, node).await;
            }
            let result = match self.take_retained(&run.id, cur, item_id).await? {
                Some(retained) => retained,
                None => self.effects.run_stage(stage.clone()).await,
            };
            let tokens = match &result {
                StageResult::Reply { tokens, .. }
                | StageResult::ContractFailure { tokens, .. }
                | StageResult::Failed { tokens, .. } => *tokens,
                StageResult::AtCapacity => 0,
            };
            // Increments in SQL: parallel lanes add to the same node and pipeline.
            if tokens > 0
                && let Some(n) = nodes.get_mut(cur)
            {
                n.tokens_used = sqlx::query_scalar(
                    "UPDATE pipeline_nodes SET tokens_used = tokens_used + $2::bigint WHERE id = $1::uuid
                     RETURNING tokens_used::bigint",
                )
                .bind(&n.id)
                .bind(tokens)
                .fetch_one(db)
                .await?;
                if let Some(i) = item {
                    sqlx::query(
                        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{tokensByItem}',
                            COALESCE(metadata->'tokensByItem', '{}'::jsonb) || jsonb_build_object($2::text,
                              COALESCE((metadata->'tokensByItem'->>$2)::bigint, 0) + $3::bigint)),
                            updated_at = now()
                          WHERE id = $1::uuid",
                    )
                    .bind(&run.id)
                    .bind(&i.id)
                    .bind(tokens)
                    .execute(db)
                    .await?;
                }
            }
            // Known issue #19: usage by token class and cost, per item and run.
            if let StageResult::Reply { counters, .. } = &result
                && let Some(u) = &counters.usage
            {
                crate::pipeline_budget::add_usage(db, &run.id, item.map(|i| i.id.as_str()), u)
                    .await?;
            }
            let status_now = get_pipeline(db, &run.id)
                .await?
                .map(|p| p.status)
                .unwrap_or_default();
            let halted = || async {
                if run.cancel.is_cancelled() && status_now != "failed" {
                    set_status(db, &run.id, "stopped", STOPPED_SUMMARY).await?;
                }
                let status = get_pipeline(db, &run.id)
                    .await?
                    .map(|p| p.status)
                    .unwrap_or_default();
                Ok::<_, PipelineError>(matches!(status.as_str(), "paused" | "stopped"))
            };
            let after = match result {
                StageResult::Reply { raw, .. } if raw.trim().is_empty() => {
                    let message = format!(
                        "Stage \"{}\" returned an empty result. The worker ended without producing any output (commonly a truncated turn or an exhausted budget), so there is nothing to hand to the next stage.",
                        node.name
                    );
                    return self
                        .fail_stage(run, node, &message, &halted().await?, lane)
                        .await;
                }
                StageResult::AtCapacity => {
                    set_node_status(db, &node.id, "pending").await?;
                    return Ok(if halted().await? {
                        StepVisit::Stopped(STOPPED_SUMMARY.to_owned())
                    } else {
                        StepVisit::AtCapacity
                    });
                }
                StageResult::Reply {
                    raw,
                    output,
                    counters,
                    ..
                } => {
                    if !counters.workspace_observed {
                        ev.passed = false;
                    }
                    if matches!(status_now.as_str(), "paused" | "stopped")
                        || run.cancel.is_cancelled()
                    {
                        set_node_status(db, &node.id, "pending").await?;
                        if run.cancel.is_cancelled() && status_now != "failed" {
                            set_status(db, &run.id, "stopped", STOPPED_SUMMARY).await?;
                        }
                        return Ok(StepVisit::Stopped(STOPPED_SUMMARY.to_owned()));
                    }
                    if let Some(after) = Box::pin(self.work_guard(
                        run,
                        s,
                        node,
                        spec,
                        item_id,
                        &raw,
                        tokens,
                        &counters,
                        &mut redispatched,
                        lane,
                    ))
                    .await?
                    {
                        after
                    } else {
                        match Box::pin(self.after_reply(
                            run, node, spec, item_id, attempt_id, &raw, &counters, lane,
                        ))
                        .await?
                        {
                            After::Environment(_)
                                if rechecking
                                    && counters.commands_run == 0
                                    && !recheck_corrected =>
                            {
                                // The recheck ran nothing: one more try, then the
                                // coordinator checks the stage's execution tool.
                                recheck_corrected = true;
                                After::Rerun("\n\nThe environment recheck produced no new command execution. Do not reuse the historical failure. Run the required gate now and report its new result; do not change product files to satisfy this check.".to_owned(), false)
                            }
                            After::Environment(_) if rechecking && counters.commands_run == 0 => {
                                let p = get_pipeline(db, &run.id).await?;
                                let previous = p.as_ref().map_or(Value::Null, |p| {
                                    p.metadata["environmentBlock"].clone()
                                });
                                update_pipeline(
                                    db,
                                    &run.id,
                                    PipelineUpdate {
                                        merge: Some(json!({ "lastEnvironmentBlock": previous })),
                                        drop: &["environmentBlock"],
                                        ..PipelineUpdate::default()
                                    },
                                )
                                .await?;
                                After::Visit(
                                self.pause_for(run, node, Pause::Coordinator("Check this stage's available execution tool. Resume for a fresh required-gate execution; do not classify the old log as a new environment failure."),
                                    "The environment recheck did not execute the required command. The old error is historical; current environment status is unverified.", attempt_id, item_id, lane)
                                    .await?,
                            )
                            }
                            After::Complete => break (raw, output),
                            other => other,
                        }
                    }
                }
                StageResult::ContractFailure { message, .. } => {
                    if halted().await? {
                        set_node_status(db, &node.id, "pending").await?;
                        return Ok(StepVisit::Stopped(STOPPED_SUMMARY.to_owned()));
                    }
                    After::Contract(message)
                }
                StageResult::Failed { message, kind, .. } => {
                    let message = strip_worker_prefix(&message);
                    let halted = halted().await?;
                    if halted {
                        return self.fail_stage(run, node, &message, &halted, lane).await;
                    }
                    if let FailureKind::ReadOnly { report } = &kind {
                        let summary = format!(
                            "Read-only write flagged at \"{}\". Its report/verdict was retained for coordinator inspection; the item was not failed. {message}",
                            node.name
                        );
                        let verdict = parse_qa_result(report).map_or(Value::Null, |v| {
                            serde_json::to_value(v).unwrap_or(Value::Null)
                        });
                        update_node(
                            db,
                            &node.id,
                            NodeUpdate {
                                status: Some("pending"),
                                output: Some(Some(&strip_pipeline_control_blocks(report))),
                                error: Some(Some(&message)),
                                ..NodeUpdate::default()
                            },
                        )
                        .await?;
                        update_pipeline(db, &run.id, PipelineUpdate {
                            status: (!lane).then_some("paused"),
                            summary: (!lane).then_some(summary.as_str()),
                            merge: Some(json!({ "readOnlyViolation": { "nodeKey": node.node_key, "attemptId": attempt_id,
                                "itemId": item_id, "reason": message, "report": report, "verdict": verdict } })),
                            ..PipelineUpdate::default()
                        }).await?;
                        return Ok(StepVisit::Blocked("Read-only write flagged; verdict retained. Coordinator must inspect the write before resuming verification.".to_owned()));
                    }
                    if let Some(after) = Box::pin(
                        self.resilient(run, node, &mut stage, &kind, &message, item_id, lane),
                    )
                    .await?
                    {
                        after
                    } else if tool_unavailable(&message) {
                        After::Visit(
                            self.pause_for(
                                run,
                                node,
                                Pause::Coordinator(COORDINATOR_ACTION),
                                &message,
                                attempt_id,
                                item_id,
                                lane,
                            )
                            .await?,
                        )
                    } else if stage_environment_reason(&message).is_some() {
                        After::Environment(message)
                    } else if kind == FailureKind::Quota {
                        After::Visit(
                            Box::pin(
                                self.quota_paused(run, node, &message, attempt_id, item_id, lane),
                            )
                            .await?,
                        )
                    } else if kind == FailureKind::Other {
                        return self.fail_stage(run, node, &message, &false, lane).await;
                    } else {
                        // The role is gone, or the worker was interrupted:
                        // paused, never failed and never run as another role.
                        let (summary, merge) = match kind {
                            FailureKind::Interrupted(record) => {
                                let mut record = record.as_object().cloned().unwrap_or_default();
                                record.insert(
                                    "checkpoint".into(),
                                    json!({ "nodeKey": node.node_key,
                                    "attemptId": attempt_id, "itemId": item_id }),
                                );
                                (message.clone(), Some(json!({ "interruption": record })))
                            }
                            _ => (format!("Paused at \"{}\": {message}", node.name), None),
                        };
                        update_node(
                            db,
                            &node.id,
                            NodeUpdate {
                                status: Some("pending"),
                                error: Some(Some(&message)),
                                ..NodeUpdate::default()
                            },
                        )
                        .await?;
                        update_pipeline(
                            db,
                            &run.id,
                            PipelineUpdate {
                                status: (!lane).then_some("paused"),
                                summary: (!lane).then_some(summary.as_str()),
                                merge,
                                ..PipelineUpdate::default()
                            },
                        )
                        .await?;
                        After::Visit(StepVisit::Blocked(message))
                    }
                }
            };
            match after {
                After::Complete => unreachable!("handled above"),
                After::Visit(v) => return Ok(v),
                After::Rerun(suffix, verification_only) => {
                    stage.input.push_str(&suffix);
                    stage.partial = None;
                    stage.verification_only |= verification_only;
                }
                After::Environment(reason) => {
                    // One correction of the report per attempt, then a pause.
                    let p = get_pipeline(db, &run.id).await?;
                    let corrected = p
                        .as_ref()
                        .and_then(|p| p.metadata.get("environmentCorrections"))
                        .and_then(|c| c.get(attempt_id))
                        .is_some_and(truthy);
                    if corrected {
                        return self
                            .pause_for(
                                run,
                                node,
                                Pause::Environment,
                                &reason,
                                attempt_id,
                                item_id,
                                lane,
                            )
                            .await;
                    }
                    merge_entry(db, &run.id, "environmentCorrections", attempt_id, json!(1))
                        .await?;
                    stage.input.push_str(&format!("\n\nENVIRONMENT REPORT NEEDS CORRECTION (one retry of this stage, not the item): {reason}\nA failed ad-hoc probe is not an environment blocker. Check the correct workspace package cwd and use its installed dependencies (zod may only resolve in packages/shared; tsx may be absent). Use available tools; coordinator-only plan tools are not yours. Run the required contract gates. Report environmentBlocked only if a required gate or a declared toolchain/service is still unavailable; include the exact required command and error. Do not fabricate file changes. Respect run invariants: do not rerun a benchmark without a relevant change or newly recorded rule; report blockedOnDecision when a real user choice is pending."));
                    stage.partial = None;
                }
                After::Contract(message) => {
                    if retry_count < retry_limit {
                        update_node(
                            db,
                            &node.id,
                            NodeUpdate {
                                status: Some("pending"),
                                error: Some(Some(&message)),
                                ..NodeUpdate::default()
                            },
                        )
                        .await?;
                        s.contract_retries.insert(retry_key, retry_count + 1);
                        s.contract_feedback = Some(message);
                        return Ok(StepVisit::Again);
                    }
                    return self.fail_stage(run, node, &message, &false, lane).await;
                }
            }
            // A rerun is `runStepNode` calling itself, which starts by
            // persisting the node as running with its new input.
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    input: Some(&stage.input),
                    status: Some("running"),
                    error: Some(None),
                    completed_at: Some(false),
                    output: Some(None),
                    ..NodeUpdate::default()
                },
            )
            .await?;
        };
        self.settle_blocks(run, node, item_id, attempt_id).await?;
        // Known issue #20: the item's latest commit, for the live plan view.
        if let Some(i) = item_id
            && let Some(head) = self
                .effects
                .workspace_head(lane_env.map(|(cwd, _)| cwd))
                .await
        {
            sqlx::query(
                "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{itemCommits}',
                    COALESCE(metadata->'itemCommits', '{}'::jsonb) || jsonb_build_object($2::text, $3::text))
                  WHERE id = $1::uuid",
            )
            .bind(&run.id)
            .bind(i)
            .bind(head)
            .execute(db)
            .await?;
        }
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("completed"),
                output: Some(Some(&output)),
                completed_at: Some(true),
                ..NodeUpdate::default()
            },
        )
        .await?;
        // Finished: the attempt's progress is superseded by its output.
        self.save_partial(&run.id, attempt_id, item_id, None).await;
        s.partial = None;
        let summary: String = if output.chars().count() > 300 {
            format!(
                "{}...",
                js_trim(&crate::text::js_slice(&output, 0, 300).replace('\n', " "))
            )
        } else {
            js_trim(&output.replace('\n', " ")).to_owned()
        };
        let mut completed = json!({ "event": "stage_completed", "pipelineId": run.id, "stageId": node.id,
            "name": node.name, "role": node.role, "summary": crate::text::js_slice(&summary, 0, 200) });
        merge_into(&mut completed, &identity);
        self.emit(run, completed);
        s.contract_feedback = None;

        // The gate reads the reply alone; a correction's report is re-joined
        // for the record. Only a reply with a handoff block is handed on raw.
        let verdict_text = strip_handoff_block(&raw);
        *previous_raw = if parse_structured_handoff(&raw).is_some() {
            raw
        } else {
            String::new()
        };
        s.previous_output = match &report_under_correction {
            Some(report) => strip_pipeline_control_blocks(&format!("{report}\n\n{output}")),
            None => output,
        };
        if report_under_correction.is_some() {
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    output: Some(Some(&s.previous_output)),
                    ..NodeUpdate::default()
                },
            )
            .await?;
        }
        s.pipeline_sources.push(format!(
            "stage({}: {}/{})",
            node.ordinal + 1,
            node.name,
            node.role
        ));
        s.pending_rejection = None;
        s.rejected_report = None;
        if !is_qa {
            return Ok(StepVisit::Done(NodeOutcome::Ok));
        }

        let names: Vec<String> = run.graph.nodes.iter().map(|n| n.name.clone()).collect();
        let produces: Vec<bool> = run
            .graph
            .nodes
            .iter()
            .map(|n| run.spec(n).is_some_and(|sp| sp.produces_artifacts))
            .collect();
        let scope = audit_scope_before(
            usize::try_from(node.ordinal).unwrap_or(0),
            &names,
            &produces,
            &handoff_confidence_by_stage(&s.handoff_chain),
        );
        let at = GateScope {
            check_scope: Some(format!(
                "{}:node:{cur}",
                in_loop.map_or_else(|| "run".to_owned(), |i| format!("item:{}", i.id))
            )),
            repair_attempt: correcting
                .then(|| s.verdict_repairs.get(&retry_key).copied().unwrap_or(0)),
        };
        let gated = gate_qa_verdict(&verdict_text, &scope, &acceptance, &at, |report| {
            self.effects.qa_decision(report)
        })
        .await;
        record_evidence(
            db,
            &run.cfg.session_id,
            &run.id,
            &node.name,
            &gated.evidence,
        )
        .await;
        let qa = gated.verdict;
        // A rejected REPORT says nothing about the work: only a verdict the
        // gate let stand goes on the attempt ledger.
        if qa.audit_gate_failed != Some(true) {
            let mut ledger = qa_ledger(s, cur);
            let head = self
                .effects
                .workspace_head_for(&run.id, lane_env.map(|(cwd, _)| cwd))
                .await;
            let n = u32::try_from(ledger.len() + 1).unwrap_or(u32::MAX);
            ledger.push(attempt_from_verdict(&qa, &acceptance, n, head));
            s.qa_attempts.insert(
                cur.to_owned(),
                serde_json::to_value(ledger).unwrap_or(Value::Null),
            );
        }
        let verdict = Verdict::from(&qa);
        if verdict.is_repair() {
            let used = s.verdict_repairs.get(&retry_key).copied().unwrap_or(0);
            if used < VERDICT_REPAIR_LIMIT {
                s.verdict_repairs.insert(retry_key, used + 1);
                s.pending_rejection = Some(verdict.feedback.clone());
                s.rejected_report = Some(report_under_correction.unwrap_or(verdict_text));
                return Ok(StepVisit::Again);
            }
            s.verdict_repairs.remove(&retry_key);
            return Ok(StepVisit::Exhausted(StoppedShort {
                node: node.name.clone(),
                outcome: "audit_gate_failed",
                evidence: None,
            }));
        }
        s.verdict_repairs.remove(&retry_key);
        let outcome = if verdict.passed {
            NodeOutcome::QaPass
        } else if verdict.audit_gate_failed {
            s.pending_rejection = Some(verdict.feedback.clone());
            s.rejected_report = None;
            NodeOutcome::AuditGateFailed
        } else {
            NodeOutcome::QaFail
        };
        // #46: the same unmet verdict again and again with no new commit is
        // a loop, not progress: the item parks and its lane is freed.
        if outcome == NodeOutcome::QaFail
            && let Some(item) = in_loop
        {
            let head = self
                .effects
                .workspace_head(lane_env.map(|(cwd, _)| cwd))
                .await;
            let mut fingerprint = verdict.issues.clone();
            fingerprint.sort();
            if let Some(reason) = crate::pipeline_sched::qa_repeat(
                db,
                &run.id,
                &item.id,
                &fingerprint.join("\n"),
                head.as_deref(),
            )
            .await?
            {
                update_node(
                    db,
                    &node.id,
                    NodeUpdate {
                        status: Some("pending"),
                        ..NodeUpdate::default()
                    },
                )
                .await?;
                return Ok(StepVisit::Blocked(reason));
            }
        }
        if outcome != NodeOutcome::QaPass {
            // #39: the owner decision the failures conflict with. A failure
            // that only concerns criteria the owner deferred, or one on the
            // same clean tree and criteria as the last, escalates now:
            // another implementation loop would judge the same work again.
            let conflict = match in_loop {
                Some(item) if outcome == NodeOutcome::QaFail => {
                    crate::pipeline_scope::scope_conflict(
                        db,
                        &run.id,
                        &item.id,
                        &verdict.issues,
                        qa.criteria.as_deref(),
                    )
                    .await?
                }
                _ => None,
            };
            let repeat = outcome == NodeOutcome::QaFail
                && (conflict.as_ref().is_some_and(|(_, only)| *only)
                    || crate::pipeline_scope::unchanged_failure(&qa_ledger(s, cur)));
            if let Some(next) = select_edge(&run.graph, cur, outcome, &trav(s)).filter(|_| !repeat)
            {
                s.pending_feedback.insert(next.to.clone(), verdict);
            } else if outcome == NodeOutcome::QaFail
                && (repeat || is_retry_exhausted(&run.graph, cur, &trav(s)))
            {
                // #39: name the owner decision the failures conflict with.
                let mut verdict = verdict;
                if let Some((note, _)) = conflict {
                    verdict.feedback = format!("{}\n\n{note}", verdict.feedback);
                }
                let retry = run
                    .graph
                    .edges
                    .iter()
                    .find(|e| e.from == cur && e.condition == EdgeCondition::QaFail);
                let attempts = retry
                    .and_then(|e| s.traversals.get(&e.id()).copied())
                    .unwrap_or(0);
                let best = describe_best_attempt(&qa_ledger(s, cur));
                match self
                    .escalate(&run.id, node, verdict.clone(), attempts, &best, lane)
                    .await?
                {
                    // A lane's abort fails its item only (R5); the run then
                    // ends failed once its other lanes are done.
                    Escalated::Stop(stopped) => {
                        return Ok(if lane {
                            StepVisit::Failed(stopped)
                        } else {
                            StepVisit::Stopped(stopped)
                        });
                    }
                    // Known issue #84: rework sends the findings back along
                    // the QA-fail edge with exactly one more attempt.
                    Escalated::Rework => {
                        if let Some(t) = retry.and_then(|e| s.traversals.get_mut(&e.id())) {
                            *t = t.saturating_sub(1);
                        }
                        if let Some(next) = select_edge(&run.graph, cur, outcome, &trav(s)) {
                            s.pending_feedback.insert(next.to.clone(), verdict);
                        }
                        return Ok(StepVisit::Done(outcome));
                    }
                    Escalated::Continue => {}
                }
                return Ok(StepVisit::Unescalated(
                    NodeOutcome::QaPass,
                    StoppedShort {
                        node: node.name.clone(),
                        outcome: "qa_fail",
                        evidence: None,
                    },
                ));
            }
        }
        Ok(StepVisit::Done(outcome))
    }

    /// The failure exit of `runStepNode`: a stopped run keeps the node
    /// pending; anything else fails the node and the pipeline.
    async fn fail_stage(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        message: &str,
        halted: &bool,
        lane: bool,
    ) -> Result<StepVisit> {
        let db = &self.db;
        if *halted {
            set_node_status(db, &node.id, "pending").await?;
            return Ok(StepVisit::Stopped(STOPPED_SUMMARY.to_owned()));
        }
        if lane {
            // A failed lane fails its item only (R5).
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    status: Some("failed"),
                    error: Some(Some(message)),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            return Ok(StepVisit::Failed(format!(
                "Failed at stage: {} — {message}",
                node.name
            )));
        }
        let remaining: Vec<String> = get_plan_items(db, &run.id)
            .await?
            .into_iter()
            .filter(|i| i.status != "done" && i.status != "skipped")
            .map(|i| i.title)
            .collect();
        let remaining_note = if remaining.is_empty() {
            String::new()
        } else {
            format!(" Remaining items: {}.", remaining.join("; "))
        };
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("failed"),
                error: Some(Some(message)),
                ..NodeUpdate::default()
            },
        )
        .await?;
        set_status(
            db,
            &run.id,
            "failed",
            &format!("Failed at stage: {} — {message}{remaining_note}", node.name),
        )
        .await?;
        Ok(StepVisit::Stopped(format!(
            "Pipeline failed at \"{}\": {message}{remaining_note}",
            node.name
        )))
    }

    /// What a stage reply says before the stage may complete (`runStepNode`,
    /// in Node's order): uncertain actions, a policy repair, a deferral, a
    /// user decision, a policy refusal behind a stop, an environment block
    /// and a self-reported stop.
    #[allow(clippy::too_many_arguments)]
    async fn after_reply(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        spec: &StageSpec,
        item_id: Option<&str>,
        attempt_id: &str,
        raw: &str,
        counters: &StageCounters,
        lane: bool,
    ) -> Result<After> {
        let db = &self.db;
        let coordinator = |reason: String, action: &'static str| async move {
            self.pause_for(
                run,
                node,
                Pause::Coordinator(action),
                &reason,
                attempt_id,
                item_id,
                lane,
            )
            .await
            .map(After::Visit)
        };
        if !counters.uncertain_action_ids.is_empty() {
            let reason = format!(
                "Stage ran commands/actions whose outcomes are uncertain. Inspect and resolve recovery records before retrying: {}. Stage report: {}",
                counters.uncertain_action_ids.join(", "),
                js_tail(raw, 2000)
            );
            // #27: the named records gate the resume, scoped to this run;
            // written with the request, so no reader sees it ungated.
            return self
                .pause_for(
                    run,
                    node,
                    Pause::Recovery(
                        "Inspect uncertain actions and their external effects, resolve the named records through resolve_tool_action, then resume the saved stage.",
                        &counters.uncertain_action_ids,
                    ),
                    &reason,
                    attempt_id,
                    item_id,
                    lane,
                )
                .await
                .map(After::Visit);
        }
        let handoff = parse_structured_handoff(raw);
        let stripped = strip_pipeline_control_blocks(raw);
        if let Some(repair) = stage_policy_repair_reason(handoff.as_ref(), counters) {
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    output: Some(Some(&stripped)),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            return coordinator(
                format!("Policy enforcement requires repair: {repair}"),
                "Inspect the refused command and its effective permission or flow-consent binding. Apply an existing concrete approval when available; if consent is missing, request approval for the actual tool call and persist its scope. Do not redispatch unchanged work or ask the same generic user-decision question. Resume only after the required command is authorized.",
            )
            .await;
        }
        if let Some(h) = &handoff
            && let Some(until) = &h.deferred_until
            && chrono::DateTime::parse_from_rfc3339(until).is_ok_and(|t| t > chrono::Utc::now())
        {
            let reason = h.deferred_reason.clone().unwrap_or_default();
            let summary = format!(
                "Item {} deferred until {until}: {reason}",
                item_id.unwrap_or("(stage)")
            );
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    status: Some("pending"),
                    output: Some(Some(&stripped)),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            // #7: an item's deferral is the item's own state; the run goes on
            // and pauses (with `resumeAfter`) only once nothing else can start.
            if let Some(item) = item_id {
                crate::pipeline_sched::set_hold(
                    db,
                    item,
                    crate::pipeline_sched::DEFERRED,
                    &summary,
                    Some(until),
                )
                .await?;
            } else {
                update_pipeline(db, &run.id, PipelineUpdate {
                    status: (!lane).then_some("paused"),
                    summary: (!lane).then_some(summary.as_str()),
                    merge: Some(json!({ "resumeAfter": until, "deferredItemId": item_id, "deferredReason": reason })),
                    ..PipelineUpdate::default()
                })
                .await?;
            }
            return Ok(After::Visit(StepVisit::Blocked(summary)));
        }
        // #43: "wait for another plan item" is a dependency, not a clock: the
        // item parks (worktree and walk kept) until that item has merged.
        if let (Some(h), Some(item)) = (&handoff, item_id)
            && !h.waiting_on_items.is_empty()
        {
            let added =
                crate::pipeline_sched::add_dependencies(db, &run.id, item, &h.waiting_on_items)
                    .await?;
            if !added.is_empty() {
                update_node(
                    db,
                    &node.id,
                    NodeUpdate {
                        status: Some("pending"),
                        output: Some(Some(&stripped)),
                        ..NodeUpdate::default()
                    },
                )
                .await?;
                return Ok(After::Visit(StepVisit::Blocked(format!(
                    "Item {item} waiting on item {}",
                    added.join(", ")
                ))));
            }
        }
        let verdict = spec.is_qa().then(|| parse_qa_result(raw)).flatten();
        let items = if handoff.is_some() {
            get_plan_items(db, &run.id).await?
        } else {
            Vec::new()
        };
        if let Some(pending) = pending_decision(handoff.as_ref()) {
            return self
                .ask_decision(
                    run, node, spec, item_id, attempt_id, raw, &stripped, &items, pending, lane,
                )
                .await;
        }
        let stopped = handoff.as_ref().is_some_and(|h| h.stopped);
        let environment_blocked = handoff.as_ref().and_then(|h| h.environment_blocked.clone());
        if (stopped || environment_blocked.is_some()) && !counters.policy_refusals.is_empty() {
            return Ok(After::Contract(format!(
                "Stage \"{}\" stopped: blocked by Octipus policy: {}. The refused command was not executed. Choose a permitted way to complete the required checks; never bypass the policy.",
                node.name,
                counters.policy_refusals.join("; ")
            )));
        }
        let environment = environment_blocked.or_else(|| {
            (stopped || verdict.as_ref().is_some_and(|v| !v.passed))
                .then(|| match &verdict {
                    Some(v) => {
                        let mut parts = v.issues.clone();
                        parts.push(v.feedback.clone());
                        stage_environment_reason(&parts.join("\n"))
                    }
                    None => stage_environment_reason(raw),
                })
                .flatten()
        });
        if let Some(reason) = environment {
            // ponytail: the resume-time environment recheck (`environmentRecheck`)
            // is not ported; every environment report takes the correction path.
            return Ok(After::Environment(reason));
        }
        if stopped {
            return Ok(After::Contract(format!(
                "Stage \"{}\" reported that it stopped before finishing its work. A failed probe of your own (a guessed path, a missing helper binary, an exploratory command's exit code) is not a reason to stop: find the real path, use an available alternative, and finish the stage.",
                node.name
            )));
        }
        // #91: the stage finished without asking its question again.
        let (key, item) = (node.node_key.clone(), item_id.map(str::to_owned));
        control::drop_open_decisions(db, &run.id, move |d| {
            d["nodeKey"] == key.as_str() && d["blockedItemId"].as_str() == item.as_deref()
        })
        .await?;
        Ok(After::Complete)
    }

    /// The `pendingDecision` branch of `runStepNode`: ask, record the answer
    /// (`settleUserDecision`) and run the attempt again with it, or pause.
    #[allow(clippy::too_many_arguments)]
    async fn ask_decision(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        spec: &StageSpec,
        item_id: Option<&str>,
        attempt_id: &str,
        raw: &str,
        stripped: &str,
        items: &[PlanItem],
        pending: crate::pipeline_stops::PendingDecision,
        lane: bool,
    ) -> Result<After> {
        let db = &self.db;
        // Known issue #2: a decision the user already answered is resolved
        // from the stored answer, never asked again. A stage that raises it
        // again after being given the answer goes to the coordinator.
        let p = get_pipeline(db, &run.id).await?;
        let meta = p.as_ref().map_or(Value::Null, |p| p.metadata.clone());
        if let Some(stored) = recorded_decision(&meta, &pending.item_id) {
            let reused = meta
                .get("decisionReuse")
                .and_then(|r| r.get(attempt_id))
                .and_then(Value::as_str)
                == Some(pending.item_id.as_str());
            if reused {
                let reason = format!(
                    "Stage raised decision {} again although the user already answered it: {}",
                    pending.item_id,
                    stored
                        .get("response")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                );
                return self
                    .pause_for(
                        run,
                        node,
                        Pause::Coordinator(COORDINATOR_ACTION),
                        &reason,
                        attempt_id,
                        item_id,
                        lane,
                    )
                    .await
                    .map(After::Visit);
            }
            merge_entry(
                db,
                &run.id,
                "decisionReuse",
                attempt_id,
                json!(pending.item_id),
            )
            .await?;
            return Ok(After::Rerun(
                format!(
                    "\n\nRECORDED USER DECISION: {}\nThe user already answered this decision; use the recorded answer and do not ask it again.",
                    octipus_models::js::stringify(stored)
                ),
                spec.produces_artifacts,
            ));
        }
        let matches: Vec<&PlanItem> = items
            .iter()
            .filter(|i| i.id == pending.item_id || i.id.starts_with(&pending.item_id))
            .collect();
        let Some(target) = matches
            .first()
            .filter(|i| matches.len() == 1 && i.status != "done" && i.status != "skipped")
        else {
            let reason = format!(
                "Decision reference is unavailable or already settled: {}. Inspect the existing decision instead of retrying implementation.",
                pending.item_id
            );
            return self
                .pause_for(
                    run,
                    node,
                    Pause::Coordinator(COORDINATOR_ACTION),
                    &reason,
                    attempt_id,
                    item_id,
                    lane,
                )
                .await
                .map(After::Visit);
        };
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("pending"),
                output: Some(Some(stripped)),
                ..NodeUpdate::default()
            },
        )
        .await?;
        let mut record = json!({ "itemId": pending.item_id, "question": pending.question });
        if let Some(o) = &pending.options {
            record["options"] = json!(o);
        }
        for (k, v) in [
            ("itemId", json!(target.id)),
            ("blockedItemId", json!(item_id)),
            ("nodeKey", json!(node.node_key)),
            ("attemptId", json!(attempt_id)),
            ("report", json!(raw)),
        ] {
            record[k] = v;
        }
        // Capture the item's text before publishing the decision. An edit
        // triggered by the event must be visible to the withdrawal check.
        let (asked, shown) =
            control::record_open_decision(db, &run.id, &target.id, &record).await?;
        self.post_event(
            run,
            "awaiting_decision",
            &format!(
                "Pipeline \"{}\" is waiting for your decision on \"{}\": {}",
                run.cfg.title, target.title, pending.question
            ),
            json!({ "itemId": target.id, "options": pending.options }),
        )
        .await?;
        let asking = self.effects.ask(
            &run.id,
            Ask::Decision {
                node: node.name.clone(),
                title: format!(
                    "User decision required before this item can proceed: {}",
                    target.title
                ),
                question: pending.question.clone(),
                options: pending.options.clone(),
            },
        );
        // #9: editing or skipping the item behind the question withdraws
        // the prompt and releases the wait at once.
        let answer = tokio::select! {
            answer = asking => answer,
            withdrawn = control::decision_withdrawn(db, &run.id, &target.id, item_id, &asked) => {
                return control::withdraw_decision(db, &run.id, &target.id, withdrawn?, spec)
                    .await;
            }
        };
        let has_options = pending.options.as_ref().is_some_and(|o| !o.is_empty());
        if decision_declined(answer.approved, answer.response.as_deref(), has_options) {
            let summary = format!(
                "Blocked on user decision {}: {}",
                target.id, pending.question
            );
            // #3: the decision holds only the item that asked it.
            if let Some(blocked) = item_id {
                crate::pipeline_sched::set_hold(
                    db,
                    blocked,
                    crate::pipeline_sched::DECISION,
                    &summary,
                    None,
                )
                .await?;
            }
            if lane {
                return Ok(After::Visit(StepVisit::Blocked(summary)));
            }
            set_status(db, &run.id, "paused", &summary).await?;
            return Ok(After::Visit(StepVisit::Stopped(
                "Pipeline paused for a real user decision; no file-change contract or item retry was consumed.".to_owned(),
            )));
        }
        let decision = json!({
            "itemId": target.id,
            "blockedItemId": item_id,
            "nodeKey": node.node_key,
            "attemptId": attempt_id,
            "question": pending.question,
            "response": answer.response,
            "decidedBy": run.cfg.user_id,
            "decidedAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        });
        if !settle_shown_decision(db, &run.id, &decision, Some(&shown)).await? {
            // #9: refused because the item changed or the prompt was
            // replaced since it was shown.
            if let Some(why) =
                control::withdrawal_now(db, &run.id, &target.id, item_id, &asked).await?
            {
                return control::withdraw_decision(db, &run.id, &target.id, why, spec).await;
            }
            return Ok(After::Visit(StepVisit::Stopped(
                "Decision was not applied: the pipeline was paused/stopped or the pending decision changed. Inspect status before resuming.".to_owned(),
            )));
        }
        // #11: the answer is kept on the decision item too.
        control::store_answer(db, &target.id, &decision).await?;
        Ok(After::Rerun(
            format!(
                "\n\nRECORDED USER DECISION: {}\nUse this decision for the required work. Verification-only work is valid for this approved decision: do not manufacture file changes. Run the previously blocked required gate once and report evidence; do not relax acceptance criteria.",
                octipus_models::js::stringify(&decision)
            ),
            spec.produces_artifacts,
        ))
    }

    /// `pauseForCoordinator` / `pauseForEnvironment`: the node goes back to
    /// pending with the reason, the run pauses (a lane only blocks itself,
    /// R5) and the request is recorded for whoever repairs it.
    /// `runStageEvidence`: run the hooks for one visit and record each
    /// result in the ledger (`pre_verify`). The ledger is the record, not
    /// the decision: a failed write does not change the outcome.
    async fn stage_evidence(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        role: &str,
        check_scope: String,
        repair: u32,
    ) -> EvidenceOutcome {
        let EvidenceRun {
            results,
            unmatched,
            blocked,
        } = self
            .effects
            .run_evidence_hooks(EvidenceRequest {
                pipeline_id: run.id.clone(),
                node_key: node.node_key.clone(),
                role: role.to_owned(),
                check_scope: check_scope.clone(),
            })
            .await;
        if let Some(blocked) = blocked {
            return EvidenceOutcome::Blocked(blocked);
        }
        if let Some(unmatched) = unmatched {
            return EvidenceOutcome::Unmatched(unmatched);
        }
        if run.cancel.is_cancelled() {
            return EvidenceOutcome::Stopped;
        }
        let rows: Vec<EvidenceRow> = results
            .iter()
            .map(|r| EvidenceRow {
                kind: "pre_verify",
                passed: r.passed,
                confidence: None,
                detail: pre_verify_detail(r, &check_scope, repair),
            })
            .collect();
        record_evidence(&self.db, &run.cfg.session_id, &run.id, &node.name, &rows).await;
        if let Some(reason) = refused_reason(&results) {
            return EvidenceOutcome::Blocked(reason);
        }
        if results.iter().any(|r| !r.passed) {
            EvidenceOutcome::Failed(results)
        } else {
            EvidenceOutcome::Passed(results)
        }
    }

    /// The provider-quota pause: the node waits with the error and the run
    /// pauses until the limit should have reset, when the deferred-wake
    /// worker resumes it ([`quota_wake`]). Nobody is asked: a person can
    /// still resume it at once, or stop it. In a lane only the item is
    /// blocked, and the drain decides for the run once nothing else moves.
    async fn quota_paused(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        message: &str,
        attempt_id: &str,
        item_id: Option<&str>,
        lane: bool,
    ) -> Result<StepVisit> {
        let db = &self.db;
        let resets_at = provider_reset_at(message);
        let current = get_pipeline(db, &run.id).await?;
        let metadata = current.as_ref().map_or(&Value::Null, |p| &p.metadata);
        let mut provider = metadata["stageProviders"][&node.node_key]
            .as_object()
            .cloned()
            .unwrap_or_default();
        provider.insert("quota".into(), json!("exhausted"));
        provider.insert("resetsAt".into(), json!(resets_at));
        provider.insert("error".into(), json!(message));
        let until = quota_resume_at(resets_at.as_deref(), chrono::Utc::now());
        // A person's pause, asked for while the stage ran, outlasts the limit.
        let held = !lane && metadata.get("pauseRequested").is_some_and(truthy);
        // Nor does it wake a run in which another item waits for one.
        let needed = !lane && items_wait(db, &run.id).await?.person;
        let wake = (!lane && !held && !needed)
            .then(|| quota_wake(metadata, &until))
            .flatten();
        let next = match &wake {
            _ if lane => String::new(),
            Some(_) => format!("{} ", resumes_at(&until)),
            None if held => "You paused it: resume it when the limit is over. ".to_owned(),
            None if needed => "Another plan item waits for you: resume it to go on. ".to_owned(),
            None => format!("{WAITED_TOO_OFTEN} "),
        };
        let summary = format!(
            "Provider quota unavailable at \"{}\". {next}To go on sooner, configure its topic Backup model and resume. {message}",
            node.name
        );
        // The sign-off this stage already had stands for its next try.
        if node.requires_approval {
            merge_entry(
                db,
                &run.id,
                "quotaApproved",
                &approval_key(node, item_id),
                Value::Bool(true),
            )
            .await?;
        }
        if let Some(item) = item_id.filter(|_| lane) {
            // `until` marks the lane as waiting for a limit, nothing else.
            sqlx::query(
                "UPDATE plan_items SET lane = COALESCE(lane, '{}'::jsonb) || jsonb_build_object('block',
                        jsonb_build_object('kind', 'paused', 'reason', $2::text, 'at', $3::text, 'until', $4::text)),
                        updated_at = now()
                  WHERE id = $1::uuid AND COALESCE(lane->'block'->>'kind', 'paused') = 'paused'",
            )
            .bind(item)
            .bind(&summary)
            .bind(now_iso())
            .bind(&until)
            .execute(db)
            .await?;
        }
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("pending"),
                error: Some(Some(message)),
                ..NodeUpdate::default()
            },
        )
        .await?;
        merge_entry(
            db,
            &run.id,
            "stageProviders",
            &node.node_key,
            Value::Object(provider),
        )
        .await?;
        let mut merge = json!({
            "providerBlock": { "nodeKey": node.node_key, "attemptId": attempt_id, "resetsAt": resets_at, "error": message },
        });
        if let Some(wake) = wake {
            merge_into(&mut merge, &wake);
        }
        update_pipeline(
            db,
            &run.id,
            PipelineUpdate {
                status: (!lane).then_some("paused"),
                summary: (!lane).then_some(summary.as_str()),
                merge: Some(merge),
                drop: &["deferredWakeError"],
                ..PipelineUpdate::default()
            },
        )
        .await?;
        let why = format!(
            "Pipeline paused on provider quota; prior stage outputs and this attempt checkpoint are preserved. {next}"
        );
        Ok(StepVisit::Blocked(why.trim_end().to_owned()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn pause_for(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        kind: Pause<'_>,
        reason: &str,
        attempt_id: &str,
        item_id: Option<&str>,
        lane: bool,
    ) -> Result<StepVisit> {
        let db = &self.db;
        // #27: lanes share one coordinatorRequest, so a sibling lane's pause
        // replaces it. Each lane's records are also filed under its item,
        // atomically and before the request, so they keep gating it.
        if let (Pause::Recovery(_, ids), true, Some(item)) = (&kind, lane, item_id) {
            control::file_lane_recovery(db, &run.id, item, ids).await?;
        }
        let (summary, merge) = match kind {
            Pause::Coordinator(action) => (
                format!("Coordinator action required at \"{}\": {reason}", node.name),
                json!({ "coordinatorRequest": { "nodeKey": node.node_key, "attemptId": attempt_id,
                    "itemId": item_id, "reason": reason, "action": action } }),
            ),
            Pause::Recovery(action, ids) => (
                format!("Coordinator action required at \"{}\": {reason}", node.name),
                json!({ "coordinatorRequest": { "nodeKey": node.node_key, "attemptId": attempt_id,
                    "itemId": item_id, "reason": reason, "action": action, "recoveryRequired": ids } }),
            ),
            Pause::Environment => (
                format!(
                    "Environment blocked at \"{}\". Repair the required toolchain/service, then resume the saved attempt. {reason}",
                    node.name
                ),
                json!({ "environmentBlock": { "nodeKey": node.node_key, "attemptId": attempt_id, "itemId": item_id,
                    "reason": reason, "at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string() } }),
            ),
        };
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("pending"),
                error: Some(Some(reason)),
                ..NodeUpdate::default()
            },
        )
        .await?;
        update_pipeline(
            db,
            &run.id,
            PipelineUpdate {
                status: (!lane).then_some("paused"),
                summary: (!lane).then_some(summary.as_str()),
                merge: Some(merge),
                ..PipelineUpdate::default()
            },
        )
        .await?;
        Ok(StepVisit::Blocked(summary))
    }

    /// A completed attempt settles the environment block and coordinator
    /// request it was paused on, and marks its provider available.
    async fn settle_blocks(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        item_id: Option<&str>,
        attempt_id: &str,
    ) -> Result<()> {
        let p = get_pipeline(&self.db, &run.id).await?;
        let meta = p.as_ref().map_or(&Value::Null, |p| &p.metadata);
        let mut drop = Vec::new();
        let block = &meta["environmentBlock"];
        if block["nodeKey"].as_str() == Some(&node.node_key)
            && block["itemId"].as_str() == item_id
            && block["attemptId"].as_str() == Some(attempt_id)
        {
            drop.push("environmentBlock");
        }
        // Stage nodes are shared by every item: a sibling lane finishing the
        // same stage must not clear another item's request, or its recovery
        // gate (#27). Node checks the node key only.
        let request = &meta["coordinatorRequest"];
        if request["nodeKey"].as_str() == Some(&node.node_key)
            && request["itemId"]
                .as_str()
                .is_none_or(|i| Some(i) == item_id)
        {
            drop.push("coordinatorRequest");
        }
        let mut provider = meta["stageProviders"][&node.node_key]
            .as_object()
            .cloned()
            .unwrap_or_default();
        provider.insert("quota".to_owned(), json!("available"));
        // The limit is over: the next one counts its waits anew, and this
        // stage's next visit is signed off anew.
        drop.push("quotaWaits");
        sqlx::query(
            "UPDATE pipelines SET metadata = metadata #- ARRAY['quotaApproved', $2::text]
              WHERE id = $1::uuid AND metadata->'quotaApproved' ? $2::text",
        )
        .bind(&run.id)
        .bind(approval_key(node, item_id))
        .execute(&self.db)
        .await?;
        merge_entry(
            &self.db,
            &run.id,
            "stageProviders",
            &node.node_key,
            Value::Object(provider),
        )
        .await?;
        update_pipeline(
            &self.db,
            &run.id,
            PipelineUpdate {
                drop: &drop,
                ..PipelineUpdate::default()
            },
        )
        .await
    }

    /// `approveStepNode`: an environment with pipeline autonomy, the run's
    /// approved profile or the stage's own `autoApproveUnattended` (nobody
    /// watching) signs off without asking; otherwise the user is asked. In a
    /// `lane` an unanswered approval is `Wait` (only that lane waits) and a
    /// grant leaves the run status alone.
    async fn approve_step(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        s: &WalkState,
        independent: bool,
        lane: bool,
    ) -> Result<Approval> {
        let db = &self.db;
        let id = run.id.as_str();
        let user_id = run.cfg.user_id.as_str();
        // Signed off before a usage limit cut the stage off: not asked again.
        let signed = get_pipeline(db, id).await?.is_some_and(|p| {
            p.metadata["quotaApproved"][approval_key(node, s.current_item_id.as_deref())] == true
        });
        if signed {
            return Ok(Approval::Go);
        }
        if let Some(grant) = self.auto_grant(run, independent).await? {
            self.auto_approve(run, node, &format!("\"{}\"", node.name), grant)
                .await?;
            return Ok(Approval::Go);
        }
        set_node_status(db, &node.id, "awaiting_approval").await?;
        let summary = match s
            .handoff_chain
            .last()
            .and_then(|h| h.get("completedWork"))
            .and_then(Value::as_str)
        {
            Some(work) => format!(
                "Previous stage completed.\n\n**Work done:** {}",
                head(work, 1500)
            ),
            None => format!(
                "Previous stage completed.\n\nResult:\n{}",
                head(&s.previous_output, 2000)
            ),
        };
        self.emit(
            run,
            json!({ "event": "approval_required", "pipelineId": id, "stageId": node.id, "name": node.name }),
        );
        let answer = self
            .effects
            .ask(
                id,
                Ask::Step {
                    node: node.name.clone(),
                    summary,
                },
            )
            .await;
        if !answer.approved || answer.response.as_deref() == Some("Stop Pipeline") {
            set_node_status(db, &node.id, "skipped").await?;
            if lane && answer.unanswered() {
                return Ok(Approval::Wait);
            }
            let summary = if answer.unanswered() {
                format!(
                    "Nobody answered the approval for \"{}\" in time. Resume the pipeline to be asked again.",
                    node.name
                )
            } else {
                format!("Stopped by user at stage: {}", node.name)
            };
            set_status(db, id, "paused", &summary).await?;
            return Ok(Approval::Stop);
        }
        if answer.response.as_deref() == Some("Skip") {
            return Ok(Approval::Skip);
        }
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("approved"),
                approved_at: true,
                approved_by: Some(user_id),
                ..NodeUpdate::default()
            },
        )
        .await?;
        if !lane {
            set_status(
                db,
                id,
                "running",
                &format!("Approval granted for \"{}\".", node.name),
            )
            .await?;
        }
        Ok(Approval::Go)
    }

    /// `hasPipelineAutonomy` for the run's owner, read from its session's
    /// current context (a remote trigger or a shared-space run never has it).
    async fn autonomy(&self, cfg: &RunConfig) -> Result<Option<AutonomyEnvironment>> {
        if cfg.remote || cfg.space {
            return Ok(None);
        }
        let context: Option<String> = sqlx::query_scalar(
            "SELECT COALESCE(context, '{}'::jsonb)::text FROM sessions WHERE id = $1::uuid",
        )
        .bind(&cfg.session_id)
        .fetch_optional(&self.db)
        .await?;
        let context = context
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_else(|| json!({}));
        self.effects
            .pipeline_autonomy(&cfg.user_id, cfg.workspace_id.as_deref(), &context)
            .await
            .map_err(invalid)
    }

    /// `approvesUnattended` and `autoApproveNode`'s grant, re-read on every
    /// gate: the environment first, then the run's profile approved by its
    /// owner with `autoApproveGates` (only when the walk started under it),
    /// then the stage's `independent` grant.
    async fn auto_grant(&self, run: &Run<'_>, independent: bool) -> Result<Option<AutoGrant>> {
        if let Some(env) = self.autonomy(run.cfg).await? {
            return Ok(Some(AutoGrant::Environment(env)));
        }
        if !run.approved_run_gates {
            return Ok(independent.then_some(AutoGrant::Unattended));
        }
        let profile = get_pipeline(&self.db, &run.id)
            .await?
            .map_or(Value::Null, |p| p.metadata["permissionProfile"].clone());
        if profile["approvedBy"].as_str() == Some(run.cfg.user_id.as_str())
            && profile["profile"]["autoApproveGates"] == json!(true)
        {
            return Ok(Some(AutoGrant::Profile(run.cfg.user_id.clone())));
        }
        Ok(independent.then_some(AutoGrant::Unattended))
    }

    /// `autoApproveNode`: sign the gate off, recorded as automatic in the
    /// run log, the node, the run summary and the chat, so it never reads as
    /// a person's yes. Gate commands are not approved with it.
    async fn auto_approve(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        what: &str,
        grant: AutoGrant,
    ) -> Result<()> {
        let id = run.id.as_str();
        let at = chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let mut payload = json!({ "pipelineId": id, "kind": "gate_approval", "response": null,
            "decidedBy": null, "decidedAt": at, "decision": "auto_approved" });
        let (approved_by, summary, content) = match &grant {
            AutoGrant::Environment(env) => {
                payload["environmentId"] = json!(env.id);
                payload["environmentRevision"] = json!(env.revision);
                payload["approvedBy"] = json!(run.cfg.user_id);
                let source = format!(
                    "environment {} ({}, revision {})",
                    env.name, env.id, env.revision
                );
                (
                    Some(run.cfg.user_id.as_str()),
                    format!("Approved under {source}: {what}."),
                    format!(
                        "Approved {what} automatically under the owner’s saved {source} policy. Tool execution still checks the current environment and explicit denials."
                    ),
                )
            }
            AutoGrant::Profile(by) => (
                Some(by.as_str()),
                format!("Approved under this run’s permission profile: {what}."),
                format!(
                    "Approved {what} under the permission profile approved by {by}. Commands remain limited to that profile."
                ),
            ),
            AutoGrant::Unattended => (
                None,
                format!("Approved automatically: {what} (no one was watching this run)."),
                format!(
                    "Approved {what} automatically: no one was watching this run, and the step is set to approve itself then. Gate commands still ask for their own permission."
                ),
            ),
        };
        record_run_event(
            &self.db,
            &run.cfg.session_id,
            "pipeline_node",
            &node.node_key,
            "result",
            payload,
        )
        .await;
        update_node(
            &self.db,
            &node.id,
            NodeUpdate {
                status: Some("approved"),
                approved_at: true,
                approved_by,
                ..NodeUpdate::default()
            },
        )
        .await?;
        set_status(&self.db, id, "running", &summary).await?;
        if let Err(err) = sqlx::query(
            "INSERT INTO messages (session_id, role, content, metadata) VALUES ($1::uuid, 'system', $2, $3::jsonb)",
        )
        .bind(&run.cfg.session_id)
        .bind(&content)
        .bind(json!({ "pipelineId": id, "stageId": node.id, "pipelineEvent": "auto_approved" }).to_string())
        .execute(&self.db)
        .await
        {
            tracing::error!(%err, pipeline_id = id, "Could not post the auto-approval message");
        }
        self.emit(
            run,
            json!({ "event": "auto_approved", "pipelineId": id, "stageId": node.id, "name": node.name }),
        );
        Ok(())
    }

    /// `runForeachNode` (budget acknowledgement and queued edits are not
    /// ported): close the item just finished, then claim the next one.
    async fn run_foreach(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        current: Option<&PlanItem>,
        last_output: &str,
        max_items: Option<u32>,
        auto: bool,
    ) -> Result<ForeachStep> {
        let db = &self.db;
        let id = run.id.as_str();
        if let Some(c) = current {
            let still = get_plan_items(db, id)
                .await?
                .into_iter()
                .find(|i| i.id == c.id)
                .is_some_and(|i| i.status != "skipped");
            if still {
                update_item(
                    db,
                    &c.id,
                    "done",
                    Some(&head(last_output, 4000)),
                    None,
                    true,
                )
                .await?;
            }
        }
        if get_pipeline(db, id)
            .await?
            .is_some_and(|p| truthy(p.metadata.get("pendingItemEdits").unwrap_or(&Value::Null)))
        {
            apply_item_edits(db, id).await.map_err(invalid)?;
        }
        let items = get_plan_items(db, id).await?;
        control::drop_settled_decisions(db, id, &items, &[]).await?;
        let pending: Vec<&PlanItem> = items.iter().filter(|i| i.status == "pending").collect();
        if !pending.is_empty()
            && let Some(stopped) = self.budget_gate(run, node, &items).await?
        {
            return Ok(ForeachStep {
                outcome: NodeOutcome::LoopDone,
                item: None,
                stopped: Some(stopped),
            });
        }
        if items.is_empty() && node.visits == 1 {
            let summary = format!(
                "Pipeline \"{}\" reached its plan loop with an empty plan. A step before the loop must declare producesPlan and call `plan__add_items`.",
                run.cfg.title
            );
            set_node_status(db, &node.id, "failed").await?;
            set_status(db, id, "failed", &summary).await?;
            return Ok(ForeachStep {
                outcome: NodeOutcome::LoopDone,
                item: None,
                stopped: Some(summary),
            });
        }
        // Known issue #30 (fixed in Node by #611): gate on the recorded
        // sign-off, not the head's visit count, so a resume after an
        // unanswered or rejected plan asks again instead of running unsigned.
        let signed_off = node.requires_approval
            && sqlx::query_scalar::<_, bool>(
                "SELECT approved_at IS NOT NULL FROM pipeline_nodes WHERE id = $1::uuid",
            )
            .bind(&node.id)
            .fetch_one(db)
            .await?;
        if node.requires_approval && !signed_off {
            if let Some(grant) = self.auto_grant(run, auto).await? {
                self.auto_approve(
                    run,
                    node,
                    &format!("the plan ({})", plural(items.len(), "item", "items")),
                    grant,
                )
                .await?;
                return self.next_item(id, node).await;
            }
            set_node_status(db, &node.id, "awaiting_approval").await?;
            self.emit(
                run,
                json!({ "event": "plan_approval_required", "pipelineId": id, "stageId": node.id,
                        "items": items.len() }),
            );
            let answer = self
                .effects
                .ask(
                    id,
                    Ask::Plan {
                        node: node.name.clone(),
                        items: items.iter().map(|i| i.title.clone()).collect(),
                    },
                )
                .await;
            if !answer.approved || answer.response.as_deref() == Some("Stop Pipeline") {
                set_node_status(db, &node.id, "skipped").await?;
                let summary = if answer.unanswered() {
                    "Nobody answered the plan approval in time. Resume the pipeline to be asked again."
                } else {
                    "Plan rejected by user."
                };
                set_status(db, id, "paused", summary).await?;
                return Ok(ForeachStep {
                    outcome: NodeOutcome::LoopDone,
                    item: None,
                    stopped: Some("Pipeline stopped: plan not approved.".to_owned()),
                });
            }
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    status: Some("approved"),
                    approved_at: true,
                    approved_by: Some(&run.cfg.user_id),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            set_status(
                db,
                id,
                "running",
                &format!("Approval granted for \"{}\".", node.name),
            )
            .await?;
            return self.next_item(id, node).await;
        }
        if pending.is_empty() {
            update_node(
                db,
                &node.id,
                NodeUpdate {
                    status: Some("completed"),
                    completed_at: Some(true),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            return Ok(ForeachStep {
                outcome: NodeOutcome::LoopDone,
                item: None,
                stopped: None,
            });
        }
        if let Some(max) = max_items {
            let ran = items
                .iter()
                .filter(|i| i.status == "done" && i.completed)
                .count();
            if ran >= max as usize {
                let reason = format!(
                    "Not run: the plan loop is limited to {} per run.",
                    plural(max as usize, "item", "items")
                );
                let titles: Vec<String> =
                    pending.iter().map(|i| format!("\"{}\"", i.title)).collect();
                let skipped = titles.len();
                let content = format!(
                    "Plan loop limit reached ({}). {skipped} remaining item{} skipped: {}. Raise the limit on the pipeline template, or run them in a follow-up pipeline.",
                    plural(max as usize, "item", "items"),
                    if skipped == 1 { " was" } else { "s were" },
                    titles.join(", ")
                );
                if let Err(err) = self
                    .post_event(
                        run,
                        "plan_limit_reached",
                        &content,
                        json!({ "stageId": node.id }),
                    )
                    .await
                {
                    tracing::error!(%err, pipeline_id = id, "Could not post the plan limit message");
                }
                self.emit(
                    run,
                    json!({ "event": "plan_limit_reached", "pipelineId": id, "stageId": node.id,
                            "maxItems": max, "skipped": skipped }),
                );
                for i in pending {
                    update_item(db, &i.id, "skipped", None, Some(&reason), false).await?;
                }
                update_node(
                    db,
                    &node.id,
                    NodeUpdate {
                        status: Some("completed"),
                        completed_at: Some(true),
                        ..NodeUpdate::default()
                    },
                )
                .await?;
                return Ok(ForeachStep {
                    outcome: NodeOutcome::LoopDone,
                    item: None,
                    stopped: None,
                });
            }
        }
        self.next_item(id, node).await
    }

    /// The token pool at an item boundary (`runForeachNode`): an exhausted
    /// pool pauses; a projection beyond it asks once per pool (Approve /
    /// Pause; nobody watching = Pause).
    async fn budget_gate(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        items: &[PlanItem],
    ) -> Result<Option<String>> {
        let db = &self.db;
        let id = run.id.as_str();
        let current = get_pipeline(db, id).await?;
        let meta = current.as_ref().map_or(Value::Null, |p| p.metadata.clone());
        // Known issue #19: an explicit "no limit", and a money cap.
        if crate::pipeline_budget::budget_mode(&meta) == "none" {
            return Ok(None);
        }
        if let Some(summary) = crate::pipeline_budget::money_exhausted(&meta) {
            set_status(db, id, "paused", &summary).await?;
            return Ok(Some(summary));
        }
        let budget = pipeline_budget(
            &meta,
            &get_nodes(db, id).await?,
            items,
            run.cfg.default_token_budget,
        );
        if budget["exhausted"] == json!(true) {
            let summary = format!(
                "Pipeline token pool exhausted ({}/{}) after finishing the current item. Raise tokenBudget on resume_pipeline to continue with the remaining items. This is the saved pipeline run pool, separate from your daily cap. An admin can change the default agent.pipelineTokenBudget in Settings → System → Advanced configuration → Agent; changing a default does not replace this run's saved budget.",
                budget["spent"], budget["pool"]
            );
            update_pipeline(
                db,
                id,
                PipelineUpdate {
                    status: Some("paused"),
                    summary: Some(&summary),
                    merge: Some(json!({ "budgetWarning": budget })),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
            return Ok(Some(summary));
        }
        if budget["projectionExceedsPool"] != json!(true)
            || meta.get("budgetAcknowledgedPool") == Some(&budget["pool"])
        {
            return Ok(None);
        }
        let approved = if run.cfg.attended == Some(false) {
            false
        } else {
            let projected = match &budget["projectedRemainingTokens"] {
                Value::Null => "unknown".to_owned(),
                v => v.to_string(),
            };
            let answer = self
                .effects
                .ask(id, Ask::Budget {
                    node: node.name.clone(),
                    summary: format!(
                        "Token pool {}/{} ({}%). Projected remaining cost: {projected} tokens ({}).",
                        budget["spent"],
                        budget["pool"],
                        js_round(budget["percent"].as_f64()),
                        budget["projectionBasis"].as_str().unwrap_or_default()
                    ),
                    question: format!(
                        "Continue with the next item? Its implementation, review and QA may exceed the pool. The run will stop before starting another item; resume_pipeline can raise tokenBudget. {}",
                        crate::pipeline_budget::prompt_disclosure(
                            &meta,
                            budget["projectionBasis"].as_str().unwrap_or_default()
                        )
                    ),
                })
                .await;
            answer.approved
                && reply_answer(answer.response.as_deref().unwrap_or_default()) == Some(true)
        };
        if !approved {
            set_status(db, id, "paused", "Token pool warning: paused at item boundary; raise tokenBudget on resume_pipeline.").await?;
            return Ok(Some(
                "Budget warning requires acknowledgement before the next item.".to_owned(),
            ));
        }
        update_pipeline(
            db,
            id,
            PipelineUpdate {
                status: Some("running"),
                merge: Some(json!({ "budgetAcknowledgedPool": budget["pool"] })),
                ..PipelineUpdate::default()
            },
        )
        .await?;
        Ok(None)
    }

    /// #50: the first stage of `head`'s body when the item's detail or
    /// acceptance changed since it started (`metadata.resumeAtSavedStage`
    /// keeps the saved stage instead).
    async fn scope_restart(&self, run: &Run<'_>, head: &str, item: &str) -> Result<Option<String>> {
        let keep = get_pipeline(&self.db, &run.id)
            .await?
            .is_some_and(|p| p.metadata.get("resumeAtSavedStage") == Some(&Value::Bool(true)));
        if keep || !crate::pipeline_sched::scope_changed(&self.db, &run.id, item).await? {
            return Ok(None);
        }
        Ok(
            select_edge(&run.graph, head, NodeOutcome::LoopNext, &HashMap::new())
                .map(|e| e.to.clone()),
        )
    }

    /// #50: a stage after the body's second and third (Testing, Code
    /// Review), other than QA, that changed more than
    /// `metadata.lateChangeThreshold` lines (default 200) sends the item
    /// back through them once before QA. Returns the stage to go to.
    #[allow(clippy::too_many_arguments)]
    async fn late_replay(
        &self,
        run: &Run<'_>,
        head: &str,
        node: &NodeRow,
        spec: &StageSpec,
        item: &PlanItem,
        cwd: Option<&str>,
        before: Option<&str>,
    ) -> Result<Option<String>> {
        let body = run.body(head);
        let Some(pos) = body.iter().position(|n| n.key == node.node_key) else {
            return Ok(None);
        };
        if spec.is_qa() || pos < 3 || body.len() < 5 {
            return Ok(None);
        }
        let Some(lines) = self.effects.changed_lines(&node.name, cwd, before).await else {
            return Ok(None);
        };
        let meta = get_pipeline(&self.db, &run.id)
            .await?
            .map(|p| p.metadata)
            .unwrap_or_default();
        let threshold = meta
            .get("lateChangeThreshold")
            .and_then(Value::as_u64)
            .unwrap_or(LATE_CHANGE_THRESHOLD);
        if lines <= threshold || meta.pointer(&format!("/lateReplays/{}", item.id)).is_some() {
            return Ok(None);
        }
        // Once per item, kept off `plan_items.lane` (that marks lane state).
        sqlx::query(
            "UPDATE pipelines SET metadata = jsonb_set(metadata, '{lateReplays}',
                    COALESCE(metadata->'lateReplays', '{}'::jsonb) || jsonb_build_object($2::text, $3::jsonb))
              WHERE id = $1::uuid",
        )
        .bind(&run.id)
        .bind(&item.id)
        .bind(json!({ "stage": node.name, "lines": lines, "at": now_iso() }).to_string())
        .execute(&self.db)
        .await?;
        Ok(Some(body[1].key.clone()))
    }

    /// Whether the serial walker's active item waits on its own (a hold or
    /// an open prerequisite) rather than the whole run.
    async fn item_waits(&self, id: &str, item: Option<&PlanItem>) -> Result<bool> {
        let Some(item) = item else {
            return Ok(false);
        };
        let plan = crate::pipeline_sched::Plan::load(&self.db, id).await?;
        Ok(plan.waits(&item.id, chrono::Utc::now()).is_some())
    }

    /// `nextPlanItem`.
    async fn next_item(&self, id: &str, node: &NodeRow) -> Result<ForeachStep> {
        // #3 #7 #43 #46: a held item or one whose prerequisites are open
        // waits; the next eligible item runs, awaited ones first.
        let plan = crate::pipeline_sched::Plan::load(&self.db, id).await?;
        let now = chrono::Utc::now();
        let next = plan.pick(now).cloned();
        if next.is_none() && plan.items.iter().any(|i| i.status == "pending") {
            let (summary, wake) = plan.stalled(now);
            let merge =
                wake.map(|(until, item)| json!({ "resumeAfter": until, "deferredItemId": item }));
            update_pipeline(
                &self.db,
                id,
                PipelineUpdate {
                    status: Some("paused"),
                    summary: Some(&summary),
                    merge,
                    ..PipelineUpdate::default()
                },
            )
            .await?;
            return Ok(ForeachStep {
                outcome: NodeOutcome::LoopDone,
                item: None,
                stopped: Some(summary),
            });
        }
        let Some(next) = next else {
            update_node(
                &self.db,
                &node.id,
                NodeUpdate {
                    status: Some("completed"),
                    completed_at: Some(true),
                    ..NodeUpdate::default()
                },
            )
            .await?;
            return Ok(ForeachStep {
                outcome: NodeOutcome::LoopDone,
                item: None,
                stopped: None,
            });
        };
        update_item(&self.db, &next.id, "running", None, None, false).await?;
        crate::pipeline_sched::clear_hold(&self.db, &next.id).await?;
        crate::pipeline_sched::record_scope(&self.db, id, &next.id).await?;
        if let Some(p) = get_pipeline(&self.db, id).await? {
            let remaining = plan.items.iter().filter(|i| i.status == "pending").count();
            self.effects.pipeline_event(
                &p.user_id,
                &p.session_id,
                json!({ "event": "plan_item_started", "pipelineId": id, "itemId": next.id,
                        "title": next.title, "remaining": remaining.saturating_sub(1) }),
            );
        }
        Ok(ForeachStep {
            outcome: NodeOutcome::LoopNext,
            item: Some(PlanItem {
                status: "running".to_owned(),
                ..next
            }),
            stopped: None,
        })
    }

    // ------------------------------------------------------------ lanes

    /// The lanes' worktrees when this loop runs its items in parallel: the
    /// effect provides worktrees, the limit is above 1 and some open item
    /// declares `touches` (R8: otherwise the serial loop runs unchanged).
    async fn lane_mode(&self, run: &Run<'_>, head: &str) -> Result<Option<GitLanes>> {
        let lanes = self.effects.lanes_for(&run.id).await.map_err(invalid)?;
        let Some(git) = lanes else {
            return Ok(None);
        };
        if run.body(head).iter().any(|n| n.kind == NodeKind::Foreach) {
            return Ok(None);
        }
        let items = get_plan_items(&self.db, &run.id).await?;
        let open = || {
            items
                .iter()
                .filter(|i| matches!(i.status.as_str(), "pending" | "running"))
        };
        // Saved lane state outlives a lowered limit (Node's `laneStateLeft`):
        // those items go on as lanes, even at 1, so they resume in their
        // worktrees. Serial bookkeeping (holds, the #50 scope) has no state.
        let left: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM plan_items WHERE pipeline_id = $1::uuid
                AND status IN ('pending', 'running') AND lane ? 'state'
                AND lane->>'state' <> 'done')",
        )
        .bind(&run.id)
        .fetch_one(&self.db)
        .await?;
        if !left && lane_limit(&self.db, &run.id).await? <= 1 {
            return Ok(None);
        }
        let lanes = Box::pin(load_item_lanes(&self.db, &run.id)).await?;
        let declared = open().any(|i| lanes.get(&i.id).is_some_and(|l| l.touches.is_some()));
        Ok((left || declared).then_some(git))
    }

    /// The foreach head with lanes (R2–R7): start eligible items up to the
    /// limit, each in its own worktree, merge finished ones one at a time
    /// and requeue a conflicting or red merge serially. A lane's error,
    /// decision or failure stays in its lane (R5). Returns once no item is
    /// left to start, or with the summary of a halted run.
    #[allow(clippy::too_many_lines)]
    async fn run_lanes(
        &self,
        run: &Run<'_>,
        head: &str,
        s: &WalkState,
        git: GitLanes,
    ) -> Result<Lanes> {
        let db = &self.db;
        let id = run.id.as_str();
        let first_body = select_edge(&run.graph, head, NodeOutcome::LoopNext, &HashMap::new())
            .map(|e| e.to.clone())
            .ok_or_else(|| invalid(format!("Loop '{head}' has no body.")))?;
        // Every lane starts like the serial loop's next item.
        let mut base = s.clone();
        let mark = *base
            .loop_marks
            .entry(head.to_owned())
            .or_insert(base.handoff_chain.len());
        base.handoff_chain.truncate(mark);
        let body_keys = run.body_keys(Some(head));
        for e in run
            .graph
            .edges
            .iter()
            .filter(|e| body_keys.contains(&e.from))
        {
            base.traversals.remove(&e.id());
        }
        base.qa_attempts.retain(|k, _| !body_keys.contains(k));
        base.steps = 0;
        base.pipeline_sources.clear();
        let meta = get_pipeline(db, id)
            .await?
            .map(|p| p.metadata)
            .unwrap_or_default();
        let heavy = meta
            .get("heavyGateLimit")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .unwrap_or(1);
        // No merge is in flight yet, so the tip is green.
        // ponytail: a crash between a merge and its gates leaves that merge
        // on the tip; persist the green commit if crash recovery is needed.
        let tip = git.clone();
        let green = blocking(move || tip.head()).await?.map_err(invalid)?;
        let ctx = LaneCtx {
            run,
            head,
            first_body,
            base,
            git: git.clone(),
            merge: tokio::sync::Mutex::new(()),
            heavy: Arc::new(tokio::sync::Semaphore::new(heavy)),
            green: Mutex::new(green),
            halt: AtomicBool::new(false),
        };
        // Items an interrupted run left in a lane go back to the queue; a
        // lane checkpoint lets them continue from their saved stage, so the
        // orphan sweep keeps their worktrees.
        for i in get_plan_items(db, id).await? {
            if i.status == "running" {
                update_item(db, &i.id, "pending", None, None, false).await?;
            }
        }
        let keep: Vec<String> = lane_walks(db, id).await?.into_keys().collect();
        let sweep = git.clone();
        blocking(move || sweep.reap(&keep)).await?;
        reap_lane_leftovers(db).await;

        let mut running = FuturesUnordered::new();
        let mut in_lane: Vec<(String, LaneSpec)> = Vec::new();
        // Items waiting on an unanswered decision; asked again on resume.
        // #27: a lane whose filed recovery records are unresolved stays
        // blocked when the run resumes; `resume_lanes` lifts it once resolved.
        let mut blocked: HashMap<String, String> = control::lane_recovery_blocks(db, id).await?;
        for (item, why) in &blocked {
            // A resume released its hold (`release_holds`); it still waits.
            save_lane(
                db,
                item,
                json!({ "state": "blocked",
                "block": { "kind": "paused", "reason": why, "at": now_iso() } }),
            )
            .await?;
        }
        let mut evidence: HashMap<String, String> = HashMap::new();
        let mut reasons: HashMap<String, String> = HashMap::new();
        // #40: when each waiting exclusive item started waiting, and the
        // items its reservation held back at the last save.
        let mut exclusive_since: HashMap<String, chrono::DateTime<chrono::Utc>> = HashMap::new();
        let mut exclusive_shown: HashMap<String, Vec<String>> = HashMap::new();
        // #45: the run-branch tip each requeued lane's merge was rechecked at.
        let mut rechecked: HashMap<String, String> = HashMap::new();
        let mut out = Drained::default();
        let mut last_budget = Value::Null;
        let started = std::time::Instant::now();
        let spent_at_start = spent_tokens(db, id).await?;
        let max_items = run
            .body(head)
            .iter()
            .find_map(|n| run.spec(n).and_then(|sp| sp.max_plan_items));
        let result = async {
            loop {
                let p = get_pipeline(db, id).await?;
                let status = p.as_ref().map_or("", |p| p.status.as_str());
                if run.cancel.is_cancelled() || matches!(status, "paused" | "stopped" | "failed")
                {
                    ctx.halt.store(true, Ordering::Relaxed);
                }
                if !ctx.halt.load(Ordering::Relaxed) && self.pause_requested(id).await? {
                    ctx.halt.store(true, Ordering::Relaxed);
                    set_status(
                        db,
                        id,
                        "paused",
                        "Paused: running plan-item lanes stop at their next stage boundary. Resume to continue.",
                    )
                    .await?;
                }
                let halting = ctx.halt.load(Ordering::Relaxed);
                let mut meta = p.map(|p| p.metadata).unwrap_or_default();
                // Plan edits queued while lanes run are applied before the
                // next dispatch, as each Node lane walk does at its boundary.
                if truthy(meta.get("pendingItemEdits").unwrap_or(&Value::Null)) {
                    Box::pin(apply_item_edits(db, id)).await.map_err(invalid)?;
                    meta = get_pipeline(db, id)
                        .await?
                        .map(|p| p.metadata)
                        .unwrap_or_default();
                }
                // `resumeLanes` (#35, #49): a blocked lane asked to go on is
                // dispatched again, from its saved lane checkpoint.
                // A requested resume also lifts the item's own hold (#3):
                // the answer that asked for it settles the decision.
                for requested in control::resume_requests(db, id).await? {
                    crate::pipeline_sched::clear_hold(db, &requested).await?;
                    blocked.remove(&requested);
                }
                let items = get_plan_items(db, id).await?;
                if !open_decisions(&meta).is_empty() {
                    let live: Vec<&str> = in_lane.iter().map(|(i, _)| i.as_str()).collect();
                    control::drop_settled_decisions(db, id, &items, &live).await?;
                }
                let lanes = Box::pin(load_item_lanes(db, id)).await?;
                let plan = crate::pipeline_sched::Plan::load(db, id).await?;
                let now = chrono::Utc::now();
                let settled: HashSet<String> = items
                    .iter()
                    .filter(|i| matches!(i.status.as_str(), "done" | "skipped"))
                    .map(|i| i.id.clone())
                    .collect();
                let limit = lane_limit(db, id).await?;
                // R6: reserve each running item's forecast before starting another.
                let pool = meta
                    .get("tokenBudget")
                    .and_then(Value::as_i64)
                    .unwrap_or(run.cfg.default_token_budget);
                let spent = spent_tokens(db, id).await?;
                let by_item = |iid: &str| {
                    meta.get("tokensByItem")
                        .and_then(|t| t.get(iid))
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                };
                let done: Vec<&PlanItem> = items.iter().filter(|i| i.status == "done").collect();
                let forecast = if done.is_empty() {
                    0
                } else {
                    done.iter().map(|i| by_item(&i.id)).sum::<i64>()
                        / i64::try_from(done.len()).unwrap_or(1)
                };
                let mut reserved: i64 = in_lane
                    .iter()
                    .map(|(iid, _)| (forecast - by_item(iid)).max(0))
                    .sum();
                let ran = items
                    .iter()
                    .filter(|i| i.status == "done" && i.completed)
                    .count();
                let mut waiting: Vec<String> = Vec::new();
                let mut budget_blocked = false;
                let mut cap_reached = false;
                // #40: the oldest waiting exclusive item holds the next
                // opening, across rounds, so no item (earlier or later)
                // starts ahead of it once it waits.
                exclusive_since.retain(|k, _| {
                    plan.items.iter().any(|i| &i.id == k && i.status == "pending")
                        && !blocked.contains_key(k)
                        && plan.waits(k, now).is_none()
                });
                let mut reserved_for: Option<(&str, &str)> = exclusive_since
                    .iter()
                    .min_by_key(|(_, t)| **t)
                    .and_then(|(k, _)| plan.items.iter().find(|i| &i.id == k))
                    .map(|i| (i.id.as_str(), i.title.as_str()));
                let mut held_back: Vec<String> = Vec::new();
                // Agent slots are not checked here: each stage spawn takes its
                // slot atomically and a refused one waits in its lane (R2).
                // #43: what a parked lane waits on goes first, then parked
                // lanes; neither waits for a reserved opening.
                let priority = plan.priority();
                // #45: an override (`parallel: auto`) also applies to a lane
                // that is already running.
                for (iid, spec) in &mut in_lane {
                    if let Some(fresh) = lanes.get(iid.as_str()) {
                        spec.clone_from(fresh);
                    }
                }
                for item in plan
                    .pending_in_order()
                    .into_iter()
                    .filter(|i| !blocked.contains_key(&i.id))
                {
                    if halting {
                        break;
                    }
                    let mut spec = lanes.get(&item.id).cloned().unwrap_or_default();
                    // #46: named prerequisites count as dependencies.
                    if let Some(d) = plan.deps.get(&item.id) {
                        spec.depends_on.clone_from(d);
                    }
                    let first_class = plan.rank(item, &priority).0 < 2;
                    // #45: a lane requeued to run alone after a conflict is
                    // rechecked against the current tip; a clean merge clears it.
                    let requeued = plan.lanes.get(&item.id).is_some_and(|l| l["serial"] == json!(true));
                    let tip = lock(&ctx.green).clone();
                    if requeued && !halting && rechecked.get(&item.id) != Some(&tip) {
                        rechecked.insert(item.id.clone(), tip);
                        let (git, iid) = (ctx.git.clone(), item.id.clone());
                        if blocking(move || git.merges_cleanly(&iid)).await? == Some(true) {
                            save_lane(db, &item.id, json!({ "serial": null, "holding": null, "mergeState": "none" })).await?;
                            lane_event(db, id, "merge_recheck_clean", item, Some("its branch merges cleanly into the current run branch")).await?;
                            spec.parallel = if sqlx::query_scalar::<_, String>("SELECT parallel FROM plan_items WHERE id = $1::uuid")
                                .bind(&item.id).fetch_one(db).await? == "serial" { Parallel::Serial } else { Parallel::Auto };
                        }
                    }
                    let running_refs: Vec<(&str, &LaneSpec)> =
                        in_lane.iter().map(|(a, b)| (a.as_str(), b)).collect();
                    let reason = if let Some(h) = plan.hold(&item.id, now) {
                        // #3 #7: a held item waits alone; a deferral releases itself.
                        Some(h)
                    } else if max_items.is_some_and(|m| ran + in_lane.len() >= m as usize) {
                        cap_reached = true;
                        Some("the loop's item cap is reached".to_owned())
                    } else if let Some(r) = wait_reason(&spec, &running_refs, &settled) {
                        if spec.exclusive() && spec.depends_on.iter().all(|d| settled.contains(d)) {
                            exclusive_since.entry(item.id.clone()).or_insert(now);
                            if reserved_for.is_none() {
                                reserved_for = Some((item.id.as_str(), item.title.as_str()));
                            }
                        }
                        Some(r)
                    } else if let Some((_, x)) =
                        reserved_for.filter(|(rid, _)| !first_class && *rid != item.id)
                    {
                        held_back.push(item.title.clone());
                        Some(format!(
                            "waiting: the next opening is reserved for serial item \"{x}\""
                        ))
                    } else if in_lane.len() >= limit {
                        Some(format!("waiting for a lane (maxParallelItems {limit})"))
                    } else if pool > 0 && spent + reserved + forecast > pool {
                        budget_blocked = true;
                        Some(format!(
                            "waiting for budget ({spent} spent + {reserved} reserved + {forecast} forecast > {pool} pool)"
                        ))
                    } else {
                        None
                    };
                    let reason = reason.map(|r| {
                        if requeued && spec.parallel == Parallel::Serial && r.starts_with("waiting to run alone") {
                            format!("{r}. {REQUEUE_REMEDY}")
                        } else {
                            r
                        }
                    });
                    if let Some(r) = reason {
                        if reasons.get(&item.id) != Some(&r) {
                            reasons.insert(item.id.clone(), r.clone());
                            save_lane(
                                db,
                                &item.id,
                                json!({ "state": "queued", "queueReason": r }),
                            )
                            .await?;
                            lane_event(db, id, "queued", item, Some(&r)).await?;
                        }
                        waiting.push(format!("\"{}\" {r}", item.title));
                        continue;
                    }
                    reasons.remove(&item.id);
                    if let Some(since) = exclusive_since.remove(&item.id) {
                        let waited = (now - since).num_seconds();
                        let mut blocking = exclusive_shown.remove(&item.id).unwrap_or_default();
                        for t in &held_back {
                            if !blocking.contains(t) {
                                blocking.push(t.clone());
                            }
                        }
                        save_lane(db, &item.id, json!({ "exclusiveWait": { "since": since.to_rfc3339(),
                            "waitedSeconds": waited, "blocking": blocking } })).await?;
                    }
                    update_item(db, &item.id, "running", None, None, false).await?;
                    crate::pipeline_sched::record_scope(db, id, &item.id).await?;
                    lane_event(db, id, "started", item, None).await?;
                    reserved += forecast;
                    in_lane.push((item.id.clone(), spec));
                    let saved = lane_walks(db, id).await?.remove(&item.id);
                    running.push(self.run_lane(
                        &ctx,
                        item.clone(),
                        evidence.remove(&item.id),
                        saved,
                    ));
                }
                // #40: the status names how long the reserved item has waited
                // (`since`) and which items its reservation holds back.
                let exclusive_wait = match reserved_for.and_then(|(rid, t)| exclusive_since.get(rid).map(|s| (rid, t, s))) {
                    Some((rid, title, since)) => {
                        if !held_back.is_empty() && exclusive_shown.get(rid) != Some(&held_back) {
                            save_lane(db, rid, json!({ "exclusiveWait": { "since": since.to_rfc3339(), "blocking": held_back } })).await?;
                            exclusive_shown.insert(rid.to_owned(), held_back.clone());
                        }
                        json!({ "item": title, "itemId": rid, "since": since.to_rfc3339(), "blocking": held_back })
                    }
                    None => Value::Null,
                };
                let per_lane: Map<String, Value> = in_lane
                    .iter()
                    .map(|(iid, _)| (iid.clone(), json!(by_item(iid))))
                    .collect();
                let elapsed = started.elapsed().as_secs().max(1);
                let budget = json!({
                    "pool": pool, "spent": spent, "reserved": reserved, "forecastPerItem": forecast,
                    "perLane": per_lane, "lanes": in_lane.len(), "maxParallelItems": limit,
                    "perHour": (spent - spent_at_start) * 3600 / i64::try_from(elapsed).unwrap_or(1),
                    "exclusiveWait": exclusive_wait,
                });
                if budget != last_budget {
                    update_pipeline(
                        db,
                        id,
                        PipelineUpdate {
                            merge: Some(json!({ "laneBudget": budget })),
                            ..PipelineUpdate::default()
                        },
                    )
                    .await?;
                    last_budget = budget;
                }

                if running.is_empty() {
                    if halting {
                        let p = get_pipeline(db, id).await?;
                        let summary = p
                            .filter(|p| p.status != "running")
                            .and_then(|p| p.summary)
                            .unwrap_or_else(|| STOPPED_SUMMARY.to_owned());
                        return Ok(Lanes::Stopped(summary));
                    }
                    let pending = items.iter().any(|i| i.status == "pending");
                    if !pending || cap_reached || !out.failed.is_empty() {
                        return Ok(Lanes::Drained(out));
                    }
                    // Nothing runs and nothing can start: only the budget gate
                    // or items stuck on decisions get here.
                    // Only a usage limit stands in the way: the run wakes by
                    // itself. Anything that needs a person waits for them.
                    let waits = items_wait(db, id).await?;
                    let limit_until = waits.limit.filter(|_| !budget_blocked && !waits.person);
                    let wake = match limit_until.as_deref() {
                        Some(until) => {
                            let p = get_pipeline(db, id).await?;
                            let meta = p.as_ref().map_or(&Value::Null, |p| &p.metadata);
                            quota_wake(meta, until)
                        }
                        None => None,
                    };
                    let summary = if let Some(until) = limit_until.as_deref() {
                        let next = match wake {
                            Some(_) => resumes_at(until),
                            None => WAITED_TOO_OFTEN.to_owned(),
                        };
                        let mut on: Vec<&str> = blocked.values().map(String::as_str).collect();
                        on.sort_unstable();
                        format!("Plan-item lanes wait on a usage limit. {next} {}", on.join("; "))
                    } else if budget_blocked {
                        format!(
                            "Plan-item lanes paused at the token pool: {} of {} spent, the next item is forecast at {}. Raise tokenBudget on resume_pipeline to continue.",
                            grouped(spent),
                            grouped(pool),
                            grouped(forecast)
                        )
                    } else if !blocked.is_empty() {
                        let mut on: Vec<&str> = blocked.values().map(String::as_str).collect();
                        on.sort_unstable();
                        format!(
                            "Plan-item lanes wait on decisions: {}. Resume the pipeline to be asked again; those items continue from their saved stage.",
                            on.join("; ")
                        )
                    } else {
                        format!(
                            "No plan-item lane can progress: {}. Resume to try again.",
                            waiting.join("; ")
                        )
                    };
                    // #7: the earliest deferral wakes the run (`wakeDeferredPipelines`).
                    // A deferred item also wakes the run by its own `until`.
                    let deferred = plan.stalled(now).1.map(|(until, item)| {
                        json!({ "resumeAfter": until, "deferredItemId": item })
                    });
                    let merge = match (deferred, wake) {
                        (Some(mut merge), Some(wake)) => {
                            merge_into(&mut merge, &wake);
                            Some(merge)
                        }
                        (deferred, wake) => deferred.or(wake),
                    };
                    if let Some(merge) = merge {
                        update_pipeline(db, id, PipelineUpdate {
                            merge: Some(merge),
                            ..PipelineUpdate::default()
                        })
                        .await?;
                    }
                    set_status(db, id, "paused", &summary).await?;
                    return Ok(Lanes::Stopped(summary));
                }

                tokio::select! {
                    Some(done) = running.next() => {
                        let LaneDone { item, mut end, unescalated, steps, sources } = done;
                        in_lane.retain(|(i, _)| *i != item.id);
                        out.steps = out.steps.saturating_add(steps);
                        if out.unescalated.is_none() {
                            out.unescalated = unescalated;
                        }
                        // The user skipped it while it ran (a merge checks under the merge lock).
                        if !matches!(end, LaneEnd::Merged(_) | LaneEnd::Skipped)
                            && item_status(db, &item.id).await? == "skipped"
                        {
                            end = LaneEnd::Skipped;
                        }
                        match end {
                            LaneEnd::Merged(output) => {
                                update_item(db, &item.id, "done", Some(&self::head(&output, 4000)), None, true).await?;
                                save_lane(db, &item.id, json!({ "state": "done", "mergeState": "merged", "queueReason": null, "walk": null })).await?;
                                lane_event(db, id, "merged", &item, None).await?;
                                out.output = output;
                                out.sources.extend(sources);
                            }
                            LaneEnd::Requeue(why) => {
                                update_item(db, &item.id, "pending", None, None, false).await?;
                                // ponytail: requeues are counted, not capped; Node blocks
                                // the lane after MAX_LANE_REQUEUES (3) failed merges.
                                let requeues = lane_of(db, &item.id).await?.get("requeues").and_then(Value::as_u64).unwrap_or(0) + 1;
                                let merge_state = if why.starts_with("merge conflict:") { "conflict" } else { "gate_failed" };
                                save_lane(db, &item.id, json!({ "state": "queued", "serial": true, "walk": null, "worktree": null,
                                    "requeues": requeues, "mergeState": merge_state, "evidence": why,
                                    "queueReason": "requeued to run alone after a failed merge",
                                    // #45: which flag holds it, and how to clear it.
                                    "holding": { "flag": "lane.serial", "remedy": REQUEUE_REMEDY } })).await?;
                                lane_event(db, id, "requeued_serially", &item, Some(&format!("the touches declaration was wrong: {why}"))).await?;
                                evidence.insert(item.id.clone(), why);
                            }
                            LaneEnd::Failed(message) => {
                                update_item(db, &item.id, "failed", None, Some(&message), false).await?;
                                save_lane(db, &item.id, json!({ "state": "failed", "worktree": null, "walk": null, "queueReason": null,
                                    "block": { "kind": "failed", "reason": message, "at": now_iso() } })).await?;
                                lane_event(db, id, "failed", &item, Some(&message)).await?;
                                out.failed.push(format!("{}: {message}", item.title));
                            }
                            LaneEnd::Blocked(why) => {
                                // Worktree and lane checkpoint stay for the answer.
                                update_item(db, &item.id, "pending", None, None, false).await?;
                                // An item hold (#3 #7) keeps its own record; a
                                // deferral or a new dependency releases itself.
                                let block = lane_of(db, &item.id).await?["block"].take();
                                let kind = block["kind"].as_str().map(str::to_owned);
                                let limited =
                                    kind.as_deref() == Some("paused") && block["until"].is_string();
                                // #43 #46: waiting on another item: released when it merges.
                                let waiting = !crate::pipeline_sched::Plan::load(db, id).await?
                                    .open_prerequisites(&item.id).is_empty();
                                let own = waiting || matches!(kind.as_deref(), Some(crate::pipeline_sched::DECISION
                                    | crate::pipeline_sched::DEFERRED | crate::pipeline_sched::QA_PARKED));
                                let mut patch = json!({ "state": "blocked", "queueReason": null });
                                if !own && !limited {
                                    patch["block"] = json!({ "kind": "paused", "reason": why, "at": now_iso() });
                                }
                                save_lane(db, &item.id, patch).await?;
                                lane_event(db, id, "blocked", &item, Some(&why)).await?;
                                if !waiting && kind.as_deref() != Some(crate::pipeline_sched::DEFERRED) {
                                    blocked.insert(item.id.clone(), format!("\"{}\" {why}", item.title));
                                }
                            }
                            LaneEnd::Halted => {
                                update_item(db, &item.id, "pending", None, None, false).await?;
                                // Node's stopped lane: still `running`, resumed from its walk.
                                save_lane(db, &item.id, json!({ "state": "running", "queueReason": null })).await?;
                                lane_event(db, id, "halted", &item, None).await?;
                            }
                            LaneEnd::Skipped => {
                                let (git, iid) = (ctx.git.clone(), item.id.clone());
                                blocking(move || git.remove(&iid)).await?;
                                save_lane(db, &item.id, json!({ "state": "done", "worktree": null, "walk": null })).await?;
                                lane_event(db, id, "skipped", &item, None).await?;
                            }
                        }
                    }
                    () = tokio::time::sleep(LANE_TICK) => {}
                }
            }
        }
        .await;
        if result.is_err() {
            // Siblings stop at their next stage boundary, keeping their
            // checkpoints; none is dropped mid-merge.
            ctx.halt.store(true, Ordering::Relaxed);
            while running.next().await.is_some() {}
        }
        result
    }

    /// One item through the loop body in its own worktree, then through the
    /// merge lane. Never fails: an error ends the lane as `Failed`. The
    /// worktree is removed unless the lane waits to continue (blocked,
    /// halted).
    async fn run_lane(
        &self,
        ctx: &LaneCtx<'_>,
        item: PlanItem,
        evidence: Option<String>,
        saved: Option<Value>,
    ) -> LaneDone {
        let mut s = ctx.base.clone();
        let mut unescalated = None;
        let end = self
            .lane_work(ctx, &item, evidence, saved, &mut s, &mut unescalated)
            .await
            .unwrap_or_else(|e| LaneEnd::Failed(format!("lane error: {e}")));
        // #44: at every lane exit, whatever the end.
        let wt = ctx.git.path(&item.id).to_string_lossy().into_owned();
        lane_teardown(&self.db, &item.id, &wt, "lane").await;
        if !matches!(end, LaneEnd::Blocked(_) | LaneEnd::Halted) {
            let (git, iid) = (ctx.git.clone(), item.id.clone());
            // #45: a requeued lane keeps its branch for the merge recheck.
            let keep_branch = matches!(end, LaneEnd::Requeue(_));
            // ponytail: a failed removal is left to the next orphan sweep.
            let _ = blocking(move || {
                if keep_branch {
                    git.remove_worktree(&iid);
                } else {
                    git.remove(&iid);
                }
            })
            .await;
        }
        LaneDone {
            item,
            end,
            unescalated,
            steps: s.steps,
            sources: s.pipeline_sources,
        }
    }

    /// The lane's worktree (a saved one when its checkpoint is resumed),
    /// its loop body and its merge.
    async fn lane_work(
        &self,
        ctx: &LaneCtx<'_>,
        item: &PlanItem,
        evidence: Option<String>,
        saved: Option<Value>,
        s: &mut WalkState,
        unescalated: &mut Option<StoppedShort>,
    ) -> Result<LaneEnd> {
        let db = &self.db;
        let path = ctx.git.path(&item.id);
        let resumed = saved
            .as_ref()
            .and_then(WalkState::hydrate)
            .filter(|_| path.join(".git").exists());
        // The base commit of a worktree created now (a resumed one keeps its record).
        let mut created: Option<String> = None;
        if let Some(state) = resumed {
            *s = state;
            // #42: a lane blocked by its set-up repeats it on resume.
            if lane_of(db, &item.id).await?["setup"]["state"] == "failed"
                && let Err(why) =
                    lane_setup(db, &ctx.run.id, &ctx.git.repo, &item.id, &path).await?
            {
                return Ok(LaneEnd::Blocked(why));
            }
            // #50: a scope rewritten while the lane was stopped restarts it
            // at the first stage of the body.
            if let Some(first) = self.scope_restart(ctx.run, ctx.head, &item.id).await? {
                s.cursor = first;
                s.attempt_id = None;
                s.partial = None;
                s.pending_feedback.clear();
            }
        } else {
            s.current_item_id = Some(item.id.clone());
            s.cursor.clone_from(&ctx.first_body);
            if let Some(why) = evidence {
                s.pending_feedback.insert(
                    ctx.first_body.clone(),
                    Verdict {
                        issues: vec![why],
                        feedback: "Merging this item into the run branch failed. Redo it on top of the current run branch.".to_owned(),
                        ..Verdict::default()
                    },
                );
            }
            let (git, iid, base) = (ctx.git.clone(), item.id.clone(), lock(&ctx.green).clone());
            let at = base.clone();
            if let Err(e) = blocking(move || git.add(&iid, &at)).await? {
                return Ok(LaneEnd::Failed(format!("No lane worktree: {e}")));
            }
            created = Some(base);
            // #42: the declared set-up before the fresh lane's first stage.
            if let Err(why) = lane_setup(db, &ctx.run.id, &ctx.git.repo, &item.id, &path).await? {
                return Ok(LaneEnd::Blocked(why));
            }
        }
        let cwd = path.to_string_lossy().into_owned();
        let saved = lane_of(db, &item.id).await?;
        let merge_state = saved
            .get("mergeState")
            .and_then(Value::as_str)
            .filter(|m| matches!(*m, "conflict" | "gate_failed"))
            .unwrap_or("none");
        let mut update = json!({ "state": "running", "queueReason": null, "block": null,
            "resumeRequested": null, "mergeState": merge_state });
        if let Some(base) = created {
            // Node's `LaneWorktree`.
            update["worktree"] = json!({
                "id": path.file_name().map(|n| n.to_string_lossy().into_owned()),
                "path": cwd, "branch": GitLanes::branch(&item.id), "baseSha": base,
                "repoRoot": ctx.git.repo.to_string_lossy(),
            });
        }
        save_lane(db, &item.id, update).await?;
        let cursor = s.cursor.clone();
        // A checkpoint at the loop head: the body is done, only the merge is left.
        if cursor != ctx.head {
            if let Some(end) = self
                .walk_lane(ctx, s, item, &cwd, cursor, unescalated)
                .await?
            {
                return Ok(end);
            }
            ctx.head.clone_into(&mut s.cursor);
            save_lane(db, &item.id, json!({ "walk": s.to_json() })).await?;
        }
        self.merge_lane(ctx, item, &s.previous_output).await
    }

    /// The loop body for one lane from `cursor`; `None` once it is back at
    /// the loop head. Each stage boundary saves the lane checkpoint
    /// (`metadata.lanes[item].checkpoint`) and rechecks the item's status.
    #[allow(clippy::too_many_lines)]
    async fn walk_lane(
        &self,
        ctx: &LaneCtx<'_>,
        s: &mut WalkState,
        item: &PlanItem,
        cwd: &str,
        mut cursor: String,
        unescalated: &mut Option<StoppedShort>,
    ) -> Result<Option<LaneEnd>> {
        let db = &self.db;
        let run = ctx.run;
        let id = run.id.as_str();
        let mut nodes: HashMap<String, NodeRow> = get_nodes(db, id)
            .await?
            .into_iter()
            .map(|n| (n.node_key.clone(), n))
            .collect();
        let mut previous_raw = String::new();
        loop {
            s.cursor.clone_from(&cursor);
            save_lane(db, &item.id, json!({ "walk": s.to_json() })).await?;
            if get_pipeline(db, id)
                .await?
                .is_some_and(|p| truthy(p.metadata.get("pendingItemEdits").unwrap_or(&Value::Null)))
            {
                // `walk` applies queued edits at every node boundary, lanes too.
                Box::pin(apply_item_edits(db, id)).await.map_err(invalid)?;
            }
            if item_status(db, &item.id).await? == "skipped" {
                return Ok(Some(LaneEnd::Skipped));
            }
            // #43 #46 #48: a dependency added while the lane runs ends the
            // attempt at this boundary; the lane parks until it has merged.
            if let Some(w) = crate::pipeline_sched::Plan::load(db, id)
                .await?
                .waits(&item.id, chrono::Utc::now())
            {
                return Ok(Some(LaneEnd::Blocked(w)));
            }
            let status = get_pipeline(db, id)
                .await?
                .map(|p| p.status)
                .unwrap_or_default();
            if run.cancel.is_cancelled()
                || ctx.halt.load(Ordering::Relaxed)
                || matches!(status.as_str(), "paused" | "stopped" | "failed")
            {
                return Ok(Some(LaneEnd::Halted));
            }
            // Known issue #19: a money cap pauses the run, also from a lane.
            if let Some(summary) = get_pipeline(db, id)
                .await?
                .and_then(|p| crate::pipeline_budget::money_exhausted(&p.metadata))
            {
                set_status(db, id, "paused", &summary).await?;
                return Ok(Some(LaneEnd::Halted));
            }
            // The supervising goal's budget pauses the whole run, also from a lane (R5).
            if companion_stage::exhausted(db, id).await? {
                self.pause_for_exhausted_goal(run, &cursor).await?;
                return Ok(Some(LaneEnd::Halted));
            }
            s.steps = s.steps.saturating_add(1);
            if s.steps > MAX_STEPS {
                return Ok(Some(LaneEnd::Failed(format!(
                    "exceeded {MAX_STEPS} node visits without finishing"
                ))));
            }
            let (Some(gnode), Some(node)) = (run.node(&cursor).cloned(), nodes.get_mut(&cursor))
            else {
                return Ok(Some(LaneEnd::Failed(format!("unknown node '{cursor}'"))));
            };
            node.visits = sqlx::query_scalar(
                "UPDATE pipeline_nodes SET visits = visits + 1 WHERE id = $1::uuid RETURNING visits",
            )
            .bind(&node.id)
            .fetch_one(db)
            .await?;
            let node = node.clone();
            save_lane(
                db,
                &item.id,
                json!({ "stage": node.name, "queueReason": null }),
            )
            .await?;
            // #57: an interrupted attempt on this node resumes as itself,
            // handed its saved progress (`savePartial`).
            let partial = s
                .partial
                .take()
                .filter(|p| p.item_id.as_deref() == Some(item.id.as_str()));
            let attempt_id = match self.held_attempt(&item.id, &cursor).await? {
                Some(held) => held,
                None => partial.as_ref().map_or_else(
                    || uuid::Uuid::new_v4().to_string(),
                    |p| p.attempt_id.clone(),
                ),
            };
            let partial = partial.filter(|p| p.attempt_id == attempt_id);
            s.attempt_id = Some(attempt_id.clone());
            s.partial.clone_from(&partial);
            save_lane(db, &item.id, json!({ "walk": s.to_json() })).await?;
            let spec = run.spec(&gnode).cloned();
            // The serial walker's sign-off gate, answered per lane (R5).
            if gnode.kind == NodeKind::Step
                && node.requires_approval
                && !s.previous_output.is_empty()
            {
                let auto = spec.as_ref().is_some_and(|sp| sp.auto_approve_unattended)
                    && run.cfg.attended == Some(false);
                match self.approve_step(run, &node, s, auto, true).await? {
                    Approval::Stop => return Ok(Some(LaneEnd::Halted)),
                    Approval::Wait => {
                        let why = format!("waiting for approval of \"{}\"", node.name);
                        return Ok(Some(LaneEnd::Blocked(why)));
                    }
                    Approval::Skip => {
                        set_node_status(db, &node.id, "skipped").await?;
                        let skipped = if spec.as_ref().is_some_and(StageSpec::is_qa) {
                            NodeOutcome::QaPass
                        } else {
                            NodeOutcome::Ok
                        };
                        let Some(edge) =
                            select_edge(&run.graph, &cursor, skipped, &trav(s)).cloned()
                        else {
                            return Ok(Some(LaneEnd::Failed(format!(
                                "STOPPED at \"{}\" ({}) — no route out of that stage was left to take",
                                node.name,
                                outcome_str(skipped)
                            ))));
                        };
                        *s.traversals.entry(edge.id()).or_insert(0) += 1;
                        if edge.to == ctx.head {
                            return Ok(None);
                        }
                        cursor.clone_from(&edge.to);
                        continue;
                    }
                    Approval::Go => {}
                }
            }
            let stage = stage_span(run, &cursor, gnode.kind, spec.as_ref());
            let outcome = match gnode.kind {
                NodeKind::Human => {
                    let feedback = s.pending_feedback.remove(&cursor);
                    let Some(answer) = self
                        .run_human(
                            run,
                            &node,
                            spec.as_ref(),
                            &s.previous_output,
                            feedback.as_ref(),
                            true,
                        )
                        .instrument(stage.clone())
                        .await
                        .inspect_err(|_| stage_failed(&stage))?
                    else {
                        let why = format!("waiting for an answer to \"{}\"", node.name);
                        return Ok(Some(LaneEnd::Blocked(why)));
                    };
                    s.previous_output.clone_from(&answer);
                    previous_raw = answer;
                    s.pipeline_sources.push(format!(
                        "stage({}: {}/human)",
                        node.ordinal + 1,
                        node.name
                    ));
                    NodeOutcome::Ok
                }
                NodeKind::Step => {
                    let Some(spec) = spec.as_ref() else {
                        return Ok(Some(LaneEnd::Failed(format!(
                            "node '{cursor}' has no template stage"
                        ))));
                    };
                    let before = self.effects.workspace_head(Some(cwd)).await;
                    // A refused spawn waits here, spending neither the lane's
                    // step budget nor a node visit; the stage reruns on the
                    // state it started from (R2).
                    let visit = loop {
                        let before = s.clone();
                        let v = self
                            .visit_step(
                                run,
                                s,
                                &gnode,
                                &node,
                                spec,
                                Some(item),
                                &attempt_id,
                                partial.is_some(),
                                partial.clone(),
                                &mut previous_raw,
                                &mut nodes,
                                Some((cwd, &ctx.heavy)),
                                // Hooks never run in a lane: the run's end
                                // judges the merged tree.
                                &mut Evidence::default(),
                            )
                            .instrument(stage.clone())
                            .await
                            .inspect_err(|_| stage_failed(&stage))?;
                        if !matches!(v, StepVisit::AtCapacity) {
                            break v;
                        }
                        *s = before;
                        save_lane(
                            db,
                            &item.id,
                            json!({ "queueReason": "waiting for a free agent slot" }),
                        )
                        .await?;
                        tokio::time::sleep(CAPACITY_BACKOFF).await;
                        if item_status(db, &item.id).await? == "skipped" {
                            return Ok(Some(LaneEnd::Skipped));
                        }
                        if ctx.halt.load(Ordering::Relaxed) {
                            return Ok(Some(LaneEnd::Halted));
                        }
                    };
                    // #44: nothing the stage started outlives it.
                    lane_teardown(db, &item.id, cwd, "stage").await;
                    match visit {
                        StepVisit::Stopped(_) => return Ok(Some(LaneEnd::Halted)),
                        StepVisit::Failed(m) => return Ok(Some(LaneEnd::Failed(m))),
                        StepVisit::Blocked(why) => return Ok(Some(LaneEnd::Blocked(why))),
                        StepVisit::Exhausted(short) => {
                            return Ok(Some(LaneEnd::Failed(format!(
                                "STOPPED at \"{}\" ({})",
                                short.node, short.outcome
                            ))));
                        }
                        // #15: a stage sends the item back to its producer.
                        StepVisit::Goto(to) => {
                            cursor = to;
                            continue;
                        }
                        StepVisit::Again | StepVisit::AtCapacity => continue,
                        StepVisit::Unescalated(o, short) => {
                            *unescalated = Some(short);
                            o
                        }
                        StepVisit::Done(o) => {
                            if let Some(to) = self
                                .late_replay(
                                    run,
                                    ctx.head,
                                    &node,
                                    spec,
                                    item,
                                    Some(cwd),
                                    before.as_deref(),
                                )
                                .await?
                            {
                                cursor = to;
                                continue;
                            }
                            o
                        }
                    }
                }
                NodeKind::Foreach => {
                    return Ok(Some(LaneEnd::Failed("a loop inside a lane".to_owned())));
                }
            };
            let Some(edge) = select_edge(&run.graph, &cursor, outcome, &trav(s)).cloned() else {
                return Ok(Some(LaneEnd::Failed(format!(
                    "STOPPED at \"{}\" ({}) — no route out of that stage was left to take",
                    node.name,
                    outcome_str(outcome)
                ))));
            };
            *s.traversals.entry(edge.id()).or_insert(0) += 1;
            sqlx::query(
                "UPDATE pipeline_edges SET traversals = traversals + 1 WHERE pipeline_id = $1::uuid
                    AND from_node_key = $2 AND to_node_key = $3 AND condition = $4::pipeline_edge_condition",
            )
            .bind(id).bind(&edge.from).bind(&edge.to).bind(edge.condition.as_str())
            .execute(db)
            .await?;
            if edge.to == ctx.head {
                return Ok(None);
            }
            if matches!(
                edge.condition,
                EdgeCondition::Always | EdgeCondition::QaPass
            ) && let Some(target) = nodes.get(&edge.to)
            {
                s.handoff_chain.push(handoff_between(
                    &node,
                    target,
                    &run.cfg.description,
                    &previous_raw,
                    &s.previous_output,
                ));
            }
            cursor = edge.to.clone();
        }
    }

    /// R4: one merge at a time, then the post-merge gates on the merged
    /// tree under the heavy-gate semaphore. Once merged, every exit but a
    /// green gate puts the run branch back on the last green commit; a
    /// conflict or a red gate requeues the item.
    async fn merge_lane(
        &self,
        ctx: &LaneCtx<'_>,
        item: &PlanItem,
        output: &str,
    ) -> Result<LaneEnd> {
        let db = &self.db;
        let id = ctx.run.id.as_str();
        save_lane(
            db,
            &item.id,
            json!({ "queueReason": "waiting for the merge lane" }),
        )
        .await?;
        let _turn = ctx.merge.lock().await;
        if item_status(db, &item.id).await? == "skipped" {
            return Ok(LaneEnd::Skipped);
        }
        // A pause, stop or failed rollback while this merge queued: keep the
        // worktree and checkpoint for resume, never merge onto that tip.
        let p = get_pipeline(db, id).await?;
        if ctx.run.cancel.is_cancelled()
            || ctx.halt.load(Ordering::Relaxed)
            || p.as_ref().is_none_or(|p| {
                matches!(p.status.as_str(), "paused" | "stopped" | "failed")
                    || p.metadata.get("pauseRequested").is_some_and(truthy)
            })
        {
            return Ok(LaneEnd::Halted);
        }
        save_lane(
            db,
            &item.id,
            json!({ "state": "merging", "mergeState": "merging", "queueReason": null }),
        )
        .await?;
        let lane = lane_of(db, &item.id).await?;
        // Check the saved setup first. Older lanes have only the setup status.
        let shared_links = lane["setup"]["sharedLinks"]
            .as_array()
            .or_else(|| p.as_ref()?.metadata["laneSetup"]["link"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|path| crate::pipeline_lanes::normalize_touch(path.as_str()?).ok())
            .collect::<Vec<_>>();
        let (git, iid, title) = (ctx.git.clone(), item.id.clone(), item.title.clone());
        if let Err(e) = blocking(move || git.merge(&iid, &title, &shared_links)).await? {
            return Ok(LaneEnd::Requeue(format!("merge conflict: {e}")));
        }
        let end = match self.gate_merge(ctx, item).await {
            Ok(Ok(())) => match item_status(db, &item.id).await {
                Ok(s) if s == "skipped" => LaneEnd::Skipped,
                Ok(_) => {
                    let git = ctx.git.clone();
                    match blocking(move || git.head())
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r)
                    {
                        Ok(tip) => {
                            *lock(&ctx.green) = tip;
                            return Ok(LaneEnd::Merged(output.to_owned()));
                        }
                        Err(e) => LaneEnd::Failed(format!("lane error: {e}")),
                    }
                }
                Err(e) => LaneEnd::Failed(format!("lane error: {e}")),
            },
            Ok(Err(e)) => LaneEnd::Requeue(format!("post-merge gate failed: {e}")),
            Err(e) => LaneEnd::Failed(format!("lane error: {e}")),
        };
        let (git, green) = (ctx.git.clone(), lock(&ctx.green).clone());
        let back = green.clone();
        if let Err(e) = blocking(move || git.revert(&back))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
        {
            // The run branch holds an unvalidated merge: stop every lane.
            let message = format!("Rolling the run branch back to {green} failed: {e}");
            ctx.halt.store(true, Ordering::Relaxed);
            set_status(db, id, "failed", &message).await?;
            return Ok(LaneEnd::Failed(message));
        }
        Ok(end)
    }

    /// The post-merge gates under the heavy-gate semaphore.
    async fn gate_merge(
        &self,
        ctx: &LaneCtx<'_>,
        item: &PlanItem,
    ) -> Result<std::result::Result<(), String>> {
        let db = &self.db;
        let id = ctx.run.id.as_str();
        save_lane(
            db,
            &item.id,
            json!({ "queueReason": "waiting for a heavy gate" }),
        )
        .await?;
        let _gate = ctx
            .heavy
            .acquire()
            .await
            .map_err(|e| invalid(e.to_string()))?;
        save_lane(
            db,
            &item.id,
            json!({ "state": "gating", "mergeState": "gating", "queueReason": null }),
        )
        .await?;
        let repo = ctx.git.repo.to_string_lossy().into_owned();
        // R4 (`pipelineGateCommands`): the loop body's verify commands, on
        // the merged run branch.
        let mut vars: Vec<(&str, &str)> = vec![("description", &ctx.run.cfg.description)];
        vars.extend(
            ctx.run
                .cfg
                .params
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        );
        let gates = ctx
            .run
            .body(ctx.head)
            .into_iter()
            .filter_map(|n| {
                let spec = ctx.run.spec(n)?;
                let template = spec.verify_command.as_deref()?;
                let command = js_trim(&expand_prompt_template(template, &vars)).to_owned();
                (!command.is_empty() && !command.contains("{{")).then(|| VerifyRun {
                    pipeline_id: id.to_owned(),
                    node_key: n.key.clone(),
                    command,
                    role: spec.role.clone(),
                    tool_ids: spec.tool_ids.clone(),
                    cwd: Some(repo.clone()),
                })
            })
            .collect();
        Ok(self.effects.post_merge_gates(id, &repo, gates).await)
    }

    /// `runHumanNode`: `None` when the question went unanswered (paused).
    async fn run_human(
        &self,
        run: &Run<'_>,
        node: &NodeRow,
        spec: Option<&StageSpec>,
        previous: &str,
        feedback: Option<&Verdict>,
        lane: bool,
    ) -> Result<Option<String>> {
        let db = &self.db;
        let mut vars: Vec<(&str, &str)> = vec![
            ("description", &run.cfg.description),
            ("previousOutput", previous),
        ];
        vars.extend(run.cfg.params.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut question =
            expand_prompt_template(spec.map_or("", |sp| sp.prompt_template.as_str()), &vars);
        if let Some(f) = feedback {
            question = format!(
                "QA rejected the previous attempt:\n{}\n{}\n\n{question}",
                f.feedback,
                f.issues
                    .iter()
                    .map(|i| format!("- {i}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        let fields = spec.map(|sp| sp.human_fields.clone()).unwrap_or_default();
        let field_text = if fields.is_empty() {
            String::new()
        } else {
            let lines = fields
                .iter()
                .map(|f| match f.options.as_deref() {
                    Some(o) if !o.is_empty() => format!("- {} ({})", f.label, o.join(" / ")),
                    _ => format!("- {}", f.label),
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("\n\nAnswer with one line per field:\n{lines}")
        };
        // Buttons only when a single choice IS the answer.
        let options = match fields.as_slice() {
            [only] => only.options.clone().filter(|o| !o.is_empty()),
            _ => None,
        };
        update_node(
            db,
            &node.id,
            NodeUpdate {
                input: Some(&question),
                status: Some("awaiting_approval"),
                ..NodeUpdate::default()
            },
        )
        .await?;
        self.emit(
            run,
            json!({ "event": "human_input_required", "pipelineId": run.id, "stageId": node.id,
                    "name": node.name, "question": question }),
        );
        let answer = self
            .effects
            .ask(
                &run.id,
                Ask::Human {
                    node: node.name.clone(),
                    title: format!("Pipeline \"{}\" — {}{field_text}", run.cfg.title, node.name),
                    question,
                    options,
                    fields,
                },
            )
            .await;
        if !answer.approved {
            set_node_status(db, &node.id, "skipped").await?;
            if lane {
                // An unanswered question blocks its lane only (R5).
                return Ok(None);
            }
            set_status(
                db,
                &run.id,
                "paused",
                &format!(
                    "Waiting on \"{}\" — the question was not answered.",
                    node.name
                ),
            )
            .await?;
            return Ok(None);
        }
        let output = answer.response.unwrap_or_default().trim().to_owned();
        update_node(
            db,
            &node.id,
            NodeUpdate {
                status: Some("completed"),
                output: Some(Some(&output)),
                completed_at: Some(true),
                approved_at: true,
                ..NodeUpdate::default()
            },
        )
        .await?;
        if !lane {
            update_pipeline(
                db,
                &run.id,
                PipelineUpdate {
                    status: Some("running"),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
        }
        self.emit(
            run,
            json!({ "event": "stage_completed", "pipelineId": run.id, "stageId": node.id, "name": node.name }),
        );
        Ok(Some(output))
    }

    /// `escalateQaFailure` (overnight mode and the best-attempt note are not
    /// ported): `Some` stops the run, or in a `lane` fails only its item and
    /// leaves the run status alone.
    async fn escalate(
        &self,
        id: &str,
        node: &NodeRow,
        verdict: Verdict,
        attempts: u32,
        best_attempt: &str,
        lane: bool,
    ) -> Result<Escalated> {
        let best = if best_attempt.is_empty() {
            String::new()
        } else {
            format!("\n\n{best_attempt}")
        };
        let issues = format!("{}{best}", verdict.issues.join("\n"));
        if let Some(p) = get_pipeline(&self.db, id).await? {
            self.effects.pipeline_event(
                &p.user_id,
                &p.session_id,
                json!({ "event": "qa_escalation", "pipelineId": id, "qaStageId": node.id,
                        "attempts": attempts, "issues": verdict.issues }),
            );
        }
        let answer = self
            .effects
            .ask(
                id,
                Ask::QaEscalation {
                    node: node.name.clone(),
                    attempts,
                    verdict,
                    best_attempt: best_attempt.to_owned(),
                },
            )
            .await;
        if answer.approved && answer.response.as_deref() == Some(QA_REWORK) {
            if !lane {
                update_pipeline(
                    &self.db,
                    id,
                    PipelineUpdate {
                        status: Some("running"),
                        ..PipelineUpdate::default()
                    },
                )
                .await?;
            }
            return Ok(Escalated::Rework);
        }
        if !answer.approved || answer.response.as_deref() == Some("Abort Pipeline") {
            if lane {
                return Ok(Escalated::Stop(format!(
                    "QA failed after {attempts} attempts and was not continued.\n\nUnresolved issues:\n{issues}"
                )));
            }
            set_status(
                &self.db,
                id,
                "failed",
                &format!(
                    "QA failed after {attempts} attempts. Aborted by user.\n\nIssues:\n{issues}"
                ),
            )
            .await?;
            return Ok(Escalated::Stop(format!(
                "Pipeline aborted: QA failed after {attempts} attempts.\n\nUnresolved issues:\n{issues}"
            )));
        }
        if !lane {
            update_pipeline(
                &self.db,
                id,
                PipelineUpdate {
                    status: Some("running"),
                    ..PipelineUpdate::default()
                },
            )
            .await?;
        }
        Ok(Escalated::Continue)
    }
}

/// The QA escalation's rework button (known issue #84).
pub const QA_REWORK: &str = "Rework with Findings";

/// The owner's answer to a QA escalation.
enum Escalated {
    /// Merge despite the failures.
    Continue,
    /// Back to the QA-fail target with the findings and one more attempt.
    Rework,
    /// Abort: the run (serial) or the item (lane) fails.
    Stop(String),
}

/// Shared by the lanes of one loop.
struct LaneCtx<'a> {
    run: &'a Run<'a>,
    head: &'a str,
    first_body: String,
    base: WalkState,
    git: GitLanes,
    /// The merge lane: one merge (and its gates) at a time.
    merge: tokio::sync::Mutex<()>,
    /// The heavy-gate semaphore (`metadata.heavyGateLimit`, default 1),
    /// shared by the post-merge gates and heavy commands inside stages.
    heavy: Arc<tokio::sync::Semaphore>,
    /// The last run-branch commit whose gates passed: new worktrees start
    /// here and a red merge is rolled back to it.
    green: Mutex<String>,
    /// Set on a pause request: lanes stop at their next stage boundary.
    halt: AtomicBool,
}

enum LaneEnd {
    Merged(String),
    /// Conflict or red post-merge gate: back into the loop, serially.
    Requeue(String),
    Failed(String),
    /// An unanswered decision: only this lane waits (worktree and lane
    /// checkpoint kept).
    Blocked(String),
    /// Paused or stopped: continues from its lane checkpoint on resume.
    Halted,
    /// The user skipped the item while it was in its lane.
    Skipped,
}

struct LaneDone {
    item: PlanItem,
    end: LaneEnd,
    unescalated: Option<StoppedShort>,
    steps: u32,
    sources: Vec<String>,
}

#[derive(Default)]
struct Drained {
    output: String,
    sources: Vec<String>,
    steps: u32,
    unescalated: Option<StoppedShort>,
    failed: Vec<String>,
}

enum Lanes {
    Drained(Drained),
    Stopped(String),
}

/// How often the lane scheduler looks again while it waits (slots, budget,
/// a changed limit).
/// #50: lines a late stage may change before Testing and Code Review run
/// again on them.
const LATE_CHANGE_THRESHOLD: u64 = 200;

/// #45: how a lane requeued to run alone after a failed merge is cleared.
const REQUEUE_REMEDY: &str = "Runs alone because a failed merge requeued it (plan_items.lane.serial). Set parallel: \"auto\" on the item to clear it now; it also clears by itself once its branch merges cleanly into the current run branch.";

const LANE_TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// The run's lane count: `pipelines.max_parallel_items` (set at creation
/// from the template, by `PATCH /api/pipelines/:id/settings` and by
/// `update_pipeline_items`), re-read every round. Runs that kept it in
/// `metadata.maxParallelItems` before the column existed get it copied into
/// the column once and the key dropped.
async fn lane_limit(db: &PgPool, id: &str) -> Result<usize> {
    sqlx::query(
        "UPDATE pipelines SET max_parallel_items = CASE
                WHEN jsonb_typeof(metadata->'maxParallelItems') = 'number'
                THEN LEAST(GREATEST(floor((metadata->>'maxParallelItems')::numeric), 1), 32)::int
                ELSE max_parallel_items END,
            metadata = metadata - 'maxParallelItems'
          WHERE id = $1::uuid AND metadata ? 'maxParallelItems'",
    )
    .bind(id)
    .execute(db)
    .await?;
    let n: Option<i32> =
        sqlx::query_scalar("SELECT max_parallel_items FROM pipelines WHERE id = $1::uuid")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(n.and_then(|n| usize::try_from(n).ok()).unwrap_or(1).max(1))
}

/// Each item's `dependsOn` / `touches` / `parallel` from the `plan_items`
/// columns (Node migration `0213_parallel_plan_items`). A lane requeued
/// after a bad merge (`plan_items.lane.serial`, Node's `LaneState.serial`)
/// runs alone. Runs started before 0213 kept the fields in
/// `metadata.itemLanes`; they are copied into the columns once and the key
/// is dropped.
///
/// # Errors
/// The database refuses the read or the one-time copy.
pub async fn load_item_lanes(db: &PgPool, pipeline_id: &str) -> Result<HashMap<String, LaneSpec>> {
    let (db, id) = (db.clone(), pipeline_id.to_owned());
    undisturbed(async move { load_item_lanes_tx(&db, &id).await }).await
}

async fn load_item_lanes_tx(db: &PgPool, pipeline_id: &str) -> Result<HashMap<String, LaneSpec>> {
    let mut tx = db.begin().await?;
    let legacy = sqlx::query(
        "UPDATE plan_items p SET depends_on = COALESCE(l->'dependsOn', '[]'::jsonb),
                touches = NULLIF(l->'touches', 'null'::jsonb), parallel = COALESCE(l->>'parallel', 'auto')
           FROM pipelines pl, jsonb_each(CASE WHEN jsonb_typeof(pl.metadata->'itemLanes') = 'object'
                THEN pl.metadata->'itemLanes' ELSE '{}'::jsonb END) AS e(k, l)
          WHERE pl.id = $1::uuid AND p.pipeline_id = pl.id AND p.id::text = e.k
            AND jsonb_typeof(l) = 'object'",
    )
    .bind(pipeline_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE pipelines SET metadata = metadata - 'itemLanes' WHERE id = $1::uuid AND metadata ? 'itemLanes'")
        .bind(pipeline_id)
        .execute(&mut *tx)
        .await?;
    let rows = sqlx::query(
        "SELECT p.id::text, p.depends_on::text, p.touches::text, p.parallel,
                COALESCE(p.lane->'serial' = 'true'::jsonb, false)
           FROM plan_items p WHERE p.pipeline_id = $1::uuid",
    )
    .bind(pipeline_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    if legacy.rows_affected() > 0 {
        tracing::info!(
            pipeline_id,
            items = legacy.rows_affected(),
            "Copied legacy metadata.itemLanes into plan_items"
        );
    }
    Ok(rows
        .into_iter()
        .map(|r| {
            let parse = |i: usize| {
                r.get::<Option<String>, _>(i)
                    .and_then(|t| serde_json::from_str(&t).ok())
            };
            let serial = r.get::<String, _>(3) == "serial" || r.get::<bool, _>(4);
            let spec = LaneSpec {
                depends_on: parse(1).unwrap_or_default(),
                touches: parse(2),
                parallel: if serial {
                    Parallel::Serial
                } else {
                    Parallel::Auto
                },
            };
            (r.get(0), spec)
        })
        .collect())
}

/// Known issue #17: the run-level decisions (`metadata.runDecisions`: id,
/// the user's wording, scope, time) as a brief section; empty when none.
fn run_decisions_brief(metadata: &Value, stage: &str, role: &str, item: Option<&str>) -> String {
    let lines: Vec<String> = metadata
        .get("runDecisions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let text = d.get("text").and_then(Value::as_str)?;
            let id = d.get("id").and_then(Value::as_str).unwrap_or("decision");
            let scope = d
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("whole run");
            decision_applies(scope, stage, role, item).then(|| format!("- {id} [{scope}]: {text}"))
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "\n\nRECORDED RUN DECISIONS (the user's standing decisions for this run; a stage rule such as \"ask before an outward action\" is satisfied by a matching decision: act on it and do not ask again):\n{}",
        lines.join("\n")
    )
}

/// Known issue #17: whether a run decision's scope covers this stage visit:
/// the whole run, or a scope naming the stage, its role or the item
/// (`stage:<name>`, `role:<role>`, `item:<id>` or the bare name).
fn decision_applies(scope: &str, stage: &str, role: &str, item: Option<&str>) -> bool {
    let scope = js_trim(scope).to_lowercase();
    if matches!(scope.as_str(), "" | "*" | "run" | "whole run" | "all") {
        return true;
    }
    let (kind, name) = scope
        .split_once(':')
        .map_or(("", scope.as_str()), |(k, n)| (k, n.trim()));
    let hit = |v: &str| v.to_lowercase() == name;
    match kind {
        "stage" => hit(stage),
        "role" => hit(role),
        "item" => item.is_some_and(hit),
        _ => hit(stage) || hit(role) || item.is_some_and(hit),
    }
}

/// Known issue #17: the coordinator's applied edits of this item
/// (`itemEditHistory`) with their evidence, so a resumed stage sees why its
/// item changed instead of treating the edit as unexplained.
fn item_edits_brief(metadata: &Value, item: &str) -> String {
    let lines: Vec<String> = metadata
        .get("itemEditHistory")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| {
            let named = |k: &str| {
                e.get(k).and_then(Value::as_array).is_some_and(|a| {
                    a.iter()
                        .any(|v| v.as_str() == Some(item) || v["id"].as_str() == Some(item))
                })
            };
            named("update") || named("reopen")
        })
        .map(|e| {
            format!(
                "- {}: {}",
                e["appliedAt"].as_str().unwrap_or("earlier"),
                e["evidence"].as_str().unwrap_or("(no evidence recorded)")
            )
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "\n\nCOORDINATOR EDITS OF THIS ITEM (made on purpose by the coordinator, with the user's authority; not a new question):\n{}",
        lines.join("\n")
    )
}

/// Known issue #17: record a run-level decision of the user, shown to every
/// later stage.
///
/// # Errors
/// An empty text, an unknown pipeline, or a database error.
pub async fn record_run_decision(
    db: &PgPool,
    id: &str,
    text: &str,
    scope: Option<&str>,
    by: &str,
) -> Result<Value> {
    let text = js_trim(text);
    if text.is_empty() {
        return Err(invalid("A run decision needs its text."));
    }
    let decision = json!({
        "id": format!("RD-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
        "text": text,
        "scope": scope.unwrap_or("whole run"),
        "decidedBy": by,
        "decidedAt": now_iso(),
    });
    let updated = sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{runDecisions}',
            (CASE WHEN jsonb_typeof(metadata->'runDecisions') = 'array' THEN metadata->'runDecisions' ELSE '[]'::jsonb END)
              || jsonb_build_array($2::jsonb)), updated_at = now() WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(decision.to_string())
    .execute(db)
    .await?
    .rows_affected();
    if updated == 0 {
        return Err(invalid(format!("Pipeline {id} not found")));
    }
    Ok(decision)
}

/// Known issue #6: change the token pool of a pipeline in any state, with
/// no stop or resume. The walker reads `metadata.tokenBudget` at every item
/// boundary and lane start, so the new pool applies at once. `0` keeps
/// Node's "no limit"; a pool below what the run already spent is refused.
///
/// # Errors
/// A pool under the spent amount, an unknown pipeline, or a database error.
pub async fn set_token_budget(db: &PgPool, id: &str, budget: i64) -> Result<i64> {
    let spent = spent_tokens(db, id).await?;
    if budget < 0 || (budget > 0 && budget < spent) {
        return Err(invalid(format!(
            "tokenBudget {budget} is below the {spent} tokens this pipeline already spent. Choose at least {spent}, or 0 for no limit."
        )));
    }
    let updated = sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{tokenBudget}', to_jsonb($2::bigint)),
            updated_at = now() WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(budget)
    .execute(db)
    .await?
    .rows_affected();
    if updated == 0 {
        return Err(invalid(format!("Pipeline {id} not found")));
    }
    Ok(spent)
}

async fn spent_tokens(db: &PgPool, id: &str) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(tokens_used), 0)::bigint FROM pipeline_nodes WHERE pipeline_id = $1::uuid",
    )
    .bind(id)
    .fetch_one(db)
    .await?)
}

/// Merge `patch` into `plan_items.lane` (Node's `LaneState`) in one
/// statement, stamping `updatedAt`. A `null` value removes the key, as an
/// `undefined` field does in Node's spread-and-save.
/// #42: `metadata.laneSetup` in the fresh worktree `path`; `Err` is the
/// lane's block with its repair hint. The outcome is in the lane log.
async fn lane_setup(
    db: &PgPool,
    pipeline: &str,
    repo: &std::path::Path,
    item: &str,
    path: &std::path::Path,
) -> Result<std::result::Result<(), String>> {
    let setup = get_pipeline(db, pipeline)
        .await?
        .map(|p| p.metadata["laneSetup"].clone())
        .unwrap_or_default();
    if !setup.is_object() {
        return Ok(Ok(()));
    }
    let (repo, wt) = (repo.to_path_buf(), path.to_path_buf());
    let env = crate::lane_teardown::lane_env(item, &path.to_string_lossy());
    let outcome = blocking(move || crate::lane_setup::run(&setup, &repo, &wt, &env)).await?;
    let record = match &outcome {
        Ok(shared_links) => json!({ "setup": { "state": "done", "time": now_iso(),
            "sharedLinks": shared_links } }),
        Err(why) => json!({ "setup": { "state": "failed", "error": why, "time": now_iso() } }),
    };
    save_lane(db, item, record).await?;
    Ok(outcome.map(drop))
}

/// #44: tear down what a lane stage (`at` = `stage`) or the lane (`lane`)
/// left running, and record what was removed in the lane log. Best effort.
async fn lane_teardown(db: &PgPool, item: &str, worktree: &str, at: &str) {
    let (iid, wt) = (item.to_owned(), std::path::PathBuf::from(worktree));
    let Ok(removed) = blocking(move || crate::lane_teardown::teardown_lane(&iid, Some(&wt))).await
    else {
        return;
    };
    if removed.removed_anything() {
        let record = json!({ "lastTeardown": { "at": at, "removed": removed, "time": now_iso() } });
        if let Err(e) = save_lane(db, item, record).await {
            tracing::warn!(error = %e, item, "Could not record a lane teardown");
        }
    }
}

/// #44: the reaper sweep for lane ids whose plan item this database knows
/// and is no longer active (any run), at the start of every lane round.
async fn reap_lane_leftovers(db: &PgPool) {
    let Ok(ids) = blocking(crate::lane_teardown::lane_ids_in_use).await else {
        return;
    };
    if ids.is_empty() {
        return;
    }
    let finished: Vec<String> = match sqlx::query_scalar(
        "SELECT id::text FROM plan_items WHERE id::text = ANY($1)
           AND status::text NOT IN ('pending', 'running', 'blocked')",
    )
    .bind(&ids)
    .fetch_all(db)
    .await
    {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(error = %e, "Lane reaper could not read finished items");
            return;
        }
    };
    if finished.is_empty() {
        return;
    }
    let finished: HashSet<String> = finished.into_iter().collect();
    let _ = blocking(move || crate::lane_teardown::reap_lane_leftovers(&finished)).await;
}

async fn save_lane(db: &PgPool, item: &str, patch: Value) -> Result<()> {
    let Value::Object(mut patch) = patch else {
        return Err(invalid("lane patch must be an object"));
    };
    let removed: Vec<String> = patch
        .iter()
        .filter(|(_, v)| v.is_null())
        .map(|(k, _)| k.clone())
        .collect();
    patch.retain(|_, v| !v.is_null());
    patch.insert("updatedAt".into(), json!(now_iso()));
    sqlx::query(
        "UPDATE plan_items SET lane = (COALESCE(lane, '{}'::jsonb) - $3::text[]) || $2::jsonb,
            updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(item)
    .bind(Value::Object(patch).to_string())
    .bind(removed)
    .execute(db)
    .await?;
    Ok(())
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// One item's saved `plan_items.lane` (`Null` when it has none).
async fn lane_of(db: &PgPool, item: &str) -> Result<Value> {
    let lane: Option<String> =
        sqlx::query_scalar("SELECT lane::text FROM plan_items WHERE id = $1::uuid")
            .bind(item)
            .fetch_optional(db)
            .await?
            .flatten();
    Ok(lane
        .and_then(|l| serde_json::from_str(&l).ok())
        .unwrap_or(Value::Null))
}

/// Open items whose saved lane carries a walker checkpoint (`walk`): they
/// resume in their worktree.
async fn lane_walks(db: &PgPool, id: &str) -> Result<HashMap<String, Value>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id::text, (lane->'walk')::text FROM plan_items
          WHERE pipeline_id = $1::uuid AND jsonb_typeof(lane->'walk') = 'object'",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(k, w)| serde_json::from_str(&w).ok().map(|w| (k, w)))
        .collect())
}

/// R7: append one scheduling decision to `metadata.laneHistory`.
// ponytail: run history lives in metadata until run events are ported.
async fn lane_event(
    db: &PgPool,
    id: &str,
    event: &str,
    item: &PlanItem,
    reason: Option<&str>,
) -> Result<()> {
    let entry = json!({ "at": chrono::Utc::now().to_rfc3339(), "event": event,
        "itemId": item.id, "item": item.title, "reason": reason });
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{laneHistory}',
            COALESCE(metadata->'laneHistory', '[]'::jsonb) || jsonb_build_array($2::jsonb)),
            updated_at = now()
          WHERE id = $1::uuid",
    )
    .bind(id)
    .bind(entry.to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// An item's current status; a deleted item counts as skipped.
async fn item_status(db: &PgPool, item: &str) -> Result<String> {
    Ok(
        sqlx::query_scalar("SELECT status::text FROM plan_items WHERE id = $1::uuid")
            .bind(item)
            .fetch_optional(db)
            .await?
            .unwrap_or_else(|| "skipped".to_owned()),
    )
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| invalid(e.to_string()))
}

enum Approval {
    Go,
    Skip,
    Stop,
    /// A lane's approval went unanswered: that lane waits.
    Wait,
}

/// Where a stage reply leads (`after_reply`).
enum After {
    Complete,
    Visit(StepVisit),
    /// Run the attempt again with this note appended; `true` = the attempt
    /// is verification-only from now on.
    Rerun(String, bool),
    /// A stage contract failure, retried on its own budget.
    Contract(String),
    /// A missing toolchain or service (`StageEnvironmentError`).
    Environment(String),
}

/// Who must act before a paused attempt can go on.
#[derive(Clone, Copy)]
enum Pause<'a> {
    /// `pauseForCoordinator`, with the action it asks for.
    Coordinator(&'static str),
    /// `pauseForCoordinator` on uncertain actions: the request also names
    /// the recovery records a resume waits on (#27).
    Recovery(&'static str, &'a [String]),
    /// `pauseForEnvironment`.
    Environment,
}

const COORDINATOR_ACTION: &str = "Use root get_work_plan/update_work_plan or correct the coordinator-owned criterion, then resume the saved attempt.";

/// A worker error that only the coordinator can fix (a missing tool).
fn tool_unavailable(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("tool is not available to this agent")
        || ((lower.contains("update_work_plan") || lower.contains("get_work_plan"))
            && (lower.contains("not available") || lower.contains("environment blocked")))
}

enum StepVisit {
    /// The run paused (or, in a lane, only this item blocked) and waits for
    /// a person: a deferral, a decision, a coordinator or environment repair.
    Blocked(String),
    Done(NodeOutcome),
    /// Re-enter the same node (contract retry, verdict repair).
    Again,
    Stopped(String),
    Exhausted(StoppedShort),
    /// Go to this node without traversing an edge: failing evidence hooks
    /// send the work back to the auditor's `qa_fail` target.
    Goto(String),
    /// Retries exhausted and the user chose to continue: route on the
    /// outcome, but report the run as stopped short if nothing follows.
    Unescalated(NodeOutcome, StoppedShort),
    /// A lane's stage failed (its item fails, the run goes on).
    Failed(String),
    /// The worker spawn was refused by the concurrency cap.
    AtCapacity,
}

struct ForeachStep {
    outcome: NodeOutcome,
    item: Option<PlanItem>,
    stopped: Option<String>,
}

fn trav(s: &WalkState) -> HashMap<String, u32> {
    s.traversals.iter().map(|(k, v)| (k.clone(), *v)).collect()
}

const fn outcome_str(o: NodeOutcome) -> &'static str {
    match o {
        NodeOutcome::Ok => "ok",
        NodeOutcome::QaPass => "qa_pass",
        NodeOutcome::QaFail => "qa_fail",
        NodeOutcome::AuditGateFailed => "audit_gate_failed",
        NodeOutcome::LoopNext => "loop_next",
        NodeOutcome::LoopDone => "loop_done",
        NodeOutcome::Error => "error",
    }
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
        && v.as_str() != Some("")
        && v.as_f64() != Some(0.0)
}

/// First `n` UTF-16 units, as `String.prototype.slice(0, n)` (never half a
/// character).
fn head(s: &str, n: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= n
        })
        .collect()
}

/// `createHandoffContext` for a forward edge: the raw reply when it carried
/// a handoff block, else the stage's stored output.
fn handoff_between(
    from: &NodeRow,
    to: &NodeRow,
    description: &str,
    raw: &str,
    output: &str,
) -> Value {
    let end = |n: &NodeRow| HandoffEnd {
        role: n.role.clone(),
        stage_name: Some(n.name.clone()),
        stage_index: Some(i64::from(n.ordinal)),
    };
    create_handoff_context(
        end(from),
        end(to),
        description,
        if raw.is_empty() { output } else { raw },
        uuid::Uuid::new_v4().simple().to_string(),
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
    .to_json()
}

/// The attempt ledger of auditor `node` (`qaAttempts[node]`).
fn qa_ledger(s: &WalkState, node: &str) -> Vec<QaAttempt> {
    s.qa_attempts
        .get(node)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// The gate's `verification_evidence` rows. The ledger is the record, not
/// the decision: a row that cannot be written is logged, as in Node.
async fn record_evidence(
    db: &PgPool,
    session_id: &str,
    pipeline_id: &str,
    stage: &str,
    rows: &[EvidenceRow],
) {
    for row in rows {
        let written = sqlx::query(
            "INSERT INTO verification_evidence (session_id, pipeline_id, stage, kind, passed, confidence, detail)
             VALUES ($1::uuid, $2::uuid, $3, $4::verification_kind, $5, $6, $7::jsonb)",
        )
        .bind(session_id)
        .bind(pipeline_id)
        .bind(stage)
        .bind(row.kind)
        .bind(row.passed)
        .bind(row.confidence.as_deref())
        .bind(row.detail.to_string())
        .execute(db)
        .await;
        if let Err(err) = written {
            tracing::warn!(%err, pipeline_id, stage, kind = row.kind, "Failed to record QA verification evidence");
        }
    }
}

/// Last `n` UTF-16 units, as `slice(-n)`.
fn tail(s: &str, n: usize) -> String {
    let mut units = 0;
    let mut out: Vec<char> = s
        .chars()
        .rev()
        .take_while(|c| {
            units += c.len_utf16();
            units <= n
        })
        .collect();
    out.reverse();
    out.into_iter().collect()
}

/// The stage's own reason, without the spawner's `Worker "x" failed: ` prefix.
fn strip_worker_prefix(message: &str) -> String {
    if let Some(rest) = message.strip_prefix("Worker \"")
        && let Some(end) = rest.find("\" failed: ")
    {
        return rest[end + "\" failed: ".len()..].to_owned();
    }
    message.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_like_node() {
        let vars = [("description", "do $& it"), ("param.x", "X")];
        assert_eq!(
            expand_prompt_template("a {{description}} b {{ param.x }} {{param_x}} {{", &vars),
            "a do $& it b X {{param_x}} {{"
        );
    }

    #[test]
    fn pool_summary_groups_digits() {
        assert!(pool_exhausted_summary(0, 5, "n").is_none());
        assert!(pool_exhausted_summary(1000, 999, "n").is_none());
        let s = pool_exhausted_summary(1_000_000, 1_234_567, "QA").unwrap_or_default();
        assert!(s.starts_with(
            "Pipeline exhausted its 1,000,000-token pool (1,234,567 spent) before \"QA\"."
        ));
    }

    #[test]
    fn hydrate_round_trips_and_refuses_bad_state() {
        let mut s = WalkState::fresh("n1");
        s.traversals.insert("n2->n1:qa_fail".into(), 2);
        s.pending_feedback.insert(
            "n1".into(),
            Verdict {
                feedback: "f".into(),
                issues: vec!["i".into()],
                ..Verdict::default()
            },
        );
        s.handoff_chain
            .push(json!({ "timestamp": "2026-11-29T10:00:00.000Z", "completedWork": "w" }));
        s.current_item_id = Some("item".into());
        s.attempt_id = Some("a".into());
        assert_eq!(WalkState::hydrate(&s.to_json()), Some(s.clone()));
        assert!(WalkState::hydrate(&json!({ "cursor": "" })).is_none());
        assert!(
            WalkState::hydrate(
                &json!({ "cursor": "n0", "handoffChain": [{ "timestamp": "nope" }] })
            )
            .is_none()
        );
        let lenient = WalkState::hydrate(&json!({ "cursor": "n0", "steps": -1, "traversals": [] }))
            .unwrap_or_default();
        assert_eq!((lenient.steps, lenient.traversals.len()), (0, 0));
    }

    #[test]
    fn new_denial_summary_is_nodes_text() {
        let meta = json!({ "deniedRequests": [
            { "toolId": "shell", "action": "execute", "command": "old", "at": "t0" },
            { "toolId": "shell", "action": "execute", "command": "make deploy", "at": "2026-12-14T01:00:00.000Z", "reason": "r" },
            { "toolId": "git", "action": "push", "reason": "Denied by existing policy" },
        ]});
        assert!(new_denial_summary(&meta, "completed", 3).is_none());
        assert!(new_denial_summary(&meta, "completed", 9).is_none());
        let (body, new, total) = new_denial_summary(&meta, "completed", 1).unwrap();
        assert_eq!((new, total), (2, 3));
        assert_eq!(
            body,
            "This execution recorded 2 new denied requests. Pipeline status: completed. Historical total: 3.\nThese are past outcomes, not a fresh permission check; later repairs may have changed authorization.\n- 2026-12-14T01:00:00.000Z — shell.execute: make deploy\n- time not recorded — git.push: Denied by existing policy"
        );
    }

    #[test]
    fn utf16_slices_never_split_characters() {
        assert_eq!(head("a😀b", 2), "a");
        assert_eq!(tail("a😀b", 2), "b");
        assert_eq!(strip_worker_prefix("Worker \"coder\" failed: boom"), "boom");
    }
}
