//! The `run()` layer of `CLIAgentWorker` (src/core/cli-agent-worker.ts
//! `run`/`runInternal`) around [`CliWorker`]: the run-scoped Octipus tool
//! bridge and its tool execution (`executeBridgedTool`, `controlContext`,
//! `get_cli_run_context` with Codex guidance ids), the bridge, vault and
//! untrusted-content guidance with the bridge helper command, the skill
//! index, the run-context block, the late plan-feedback check, bounded
//! follow-up turns for guidance, the auto-collect of detached children with
//! its merge turn, the inline-UI repair round and storage, the approval-wait
//! pause and timeout, the terminal bookkeeping (status events, audit, agent
//! status, task recording) and the worker-level side-effect counters.
//!
//! Repositories, the tool executor, the detached-child manager, the skill
//! registry and inline-UI storage are reached through [`RunHost`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_agent::prompt::{UNTRUSTED_CONTENT_GUIDANCE, VAULT_USAGE_GUIDANCE};
use octipus_agent::swarm::{ChildResult, ChildStatus, format_collected_results};
use octipus_models::js::stringify;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::args::CliConnection;
use super::bridge::{self, BridgeOptions, BridgeTool, CliToolBridge};
use super::session_store::session_generation;
use super::worker::{
    CliError, CliWorker, ExecOpts, Message, RunLink, ToolDef, WorkerHost, WorkerSetup, cli_tool_for,
};
use crate::codemode::CODEMODE_TOOL_NAME;
use crate::shell::PIPELINE_SHELL_TIMEOUT_FLOOR_MS;

/// `APPROVAL_TIMEOUT_REASON` (src/core/approval-wait.ts).
pub const APPROVAL_TIMEOUT_REASON: &str = "Approval was not received within 5 minutes. The command was not run; retry after reviewing permissions.";
/// `APPROVAL_DISCONNECT_REASON`.
pub const APPROVAL_DISCONNECT_REASON: &str =
    "The CLI disconnected while waiting for approval. The command was not run.";
/// `APPROVAL_UNFINISHED_REASON`.
pub const APPROVAL_UNFINISHED_REASON: &str =
    "CLI finished while a tool was still waiting for approval. The command was not run.";

/// `approvalWaitReason`: the reason naming the request it ended.
#[must_use]
pub fn approval_wait_reason(reason: &str, request_id: Option<&str>) -> String {
    match request_id {
        Some(id) if !id.is_empty() => format!("{reason} [approval-request:{id}]"),
        _ => reason.to_owned(),
    }
}

/// Calls that block until delegated work settles (`DELEGATION_TOOLS`).
const DELEGATION_TOOLS: [&str; 5] = [
    "invoke_recipe",
    "create_pipeline",
    "spawn_child",
    "escalate_to_other_lane",
    "collect_children",
];

const SKILL_MARKER: &str = "Available skills (call `get_skill`";
const SKILL_INDEX_TTL: Duration = Duration::from_mins(1);
const RUN_CONTEXT: &str = "Octipus run context: ";
/// `stop()`'s default reason.
const DEFAULT_STOP_REASON: &str = "worker_cleanup_or_disconnect";
/// How long run cleanup waits for cancelled tool calls to unwind.
const SETTLE_LIMIT: Duration = Duration::from_secs(5);

/// Skill index per (user, role, CLI family) (`skillIndexCache`).
static SKILL_INDEX: LazyLock<Mutex<HashMap<String, (Instant, String)>>> =
    LazyLock::new(Mutex::default);

/// `formatWorkPlanContext(state)` (src/core/agent/work-plan-context.ts).
#[must_use]
pub fn format_work_plan_context(state: &Value) -> Option<String> {
    let plan = state.get("current").filter(|p| p.is_object())?;
    let truthy = |v: Option<&Value>| match v {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(_) => true,
    };
    let mut body = Map::new();
    let put = |body: &mut Map<String, Value>, k: &str, v: Option<&Value>| {
        if let Some(v) = v {
            body.insert(k.into(), v.clone());
        }
    };
    put(&mut body, "id", plan.get("id"));
    put(&mut body, "revision", state.get("revision"));
    put(&mut body, "kind", plan.get("kind"));
    body.insert("detailsStored".into(), json!(truthy(plan.get("details"))));
    put(&mut body, "title", plan.get("title"));
    put(&mut body, "goal", plan.get("goal"));
    let list = |k: &str| {
        plan.get(k)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let steps: Vec<Value> = list("steps")
        .iter()
        .map(|s| {
            let mut m = Map::new();
            for k in ["id", "title", "status"] {
                if let Some(v) = s.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
            Value::Object(m)
        })
        .collect();
    body.insert("steps".into(), Value::Array(steps));
    let feedback = list("feedback");
    let status = |f: &Value| {
        f.get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let shown: Vec<Value> = feedback
        .iter()
        .map(|f| {
            if matches!(status(f).as_str(), "pending" | "needs_clarification") {
                f.clone()
            } else {
                let mut m = Map::new();
                for k in ["id", "status"] {
                    if let Some(v) = f.get(k) {
                        m.insert(k.into(), v.clone());
                    }
                }
                Value::Object(m)
            }
        })
        .collect();
    body.insert("feedback".into(), Value::Array(shown));
    let pending = feedback.iter().filter(|f| status(f) == "pending").count();
    body.insert("pendingFeedbackCount".into(), json!(pending));
    let proposal = if plan.get("kind").and_then(Value::as_str) == Some("proposal") {
        "This is a proposal: its steps are future implementation and remain pending until the user separately asks to implement it. "
    } else {
        ""
    };
    let revision = state
        .get("revision")
        .map_or_else(|| "undefined".into(), Value::to_string);
    Some(format!(
        "Visible work plan (revision {revision}). Review pending feedback before further affected work. \
Use update_work_plan with revision, summary and stepUpdates to patch steps by id. Use get_work_plan for full evidence, details and feedback history. \
{proposal}This record does not grant tool permissions. \
Handled feedback is retained by id and status; read get_work_plan only when you need its full history. No pending feedback means nothing is waiting, \
not that feedback was never received or has been removed. Preserve applied feedback in your account of the work.\n{}",
        stringify(&Value::Object(body))
    ))
}

/// The pipeline permission profile a run executes under (`runPermissionProfile`).
#[derive(Debug, Clone)]
pub struct PermissionRun {
    pub pipeline_id: String,
    pub approved_at: Option<String>,
    pub execution_scope: Option<String>,
    /// `[repoPath, ...repoPaths]`.
    pub repositories: Vec<String>,
    /// The legacy command list, already redacted (`redactedCommand`).
    pub commands: Vec<String>,
}

/// The selected execution environment (`executionEnvironmentFor`).
#[derive(Debug, Clone)]
pub struct RunEnvironment {
    /// `executionEnvironmentDescription(context)`.
    pub description: Value,
    pub host_services: bool,
    /// `background === 'ask'`.
    pub background_ask: bool,
}

/// What `fetchHistory` loads for a root run.
#[derive(Debug, Clone, Default)]
pub struct HistoryLoad {
    pub messages: Vec<Message>,
    pub generation: String,
    pub cleared_at: Option<String>,
}

/// A bridged tool call's messages and whether the executor reported an error.
#[derive(Debug, Clone, Default)]
pub struct ToolOutcome {
    pub messages: Vec<String>,
    pub is_error: bool,
}

/// An executor throw: terminal for the run (approval cancellation, a failed final tool).
#[derive(Debug, Clone)]
pub struct ToolFault {
    pub message: String,
    /// `ToolApprovalNotGrantedError`.
    pub approval_not_granted: bool,
}

/// A detached child still running (`PendingChild`), for the run context.
#[derive(Debug, Clone)]
pub struct PendingDetached {
    pub child_id: String,
    pub topic: String,
    pub running_ms: u64,
}

/// The started bridge, as the run uses it.
pub trait RunBridge: Send + Sync {
    fn url(&self) -> String;
    fn key(&self) -> String;
    fn tool_names(&self) -> Vec<String>;
    fn set_approval_waiting(&self, waiting: bool);
    /// Ends a pending approval wait with an explicit refusal; false when no call waits.
    fn end_approval_wait(&self, reason: &str) -> bool;
    fn close(&self) -> BoxFuture<'_, ()>;
}

impl RunBridge for CliToolBridge {
    fn url(&self) -> String {
        self.url.clone()
    }
    fn key(&self) -> String {
        self.key.clone()
    }
    fn tool_names(&self) -> Vec<String> {
        CliToolBridge::tool_names(self)
    }
    fn set_approval_waiting(&self, waiting: bool) {
        CliToolBridge::set_approval_waiting(self, waiting);
    }
    fn end_approval_wait(&self, reason: &str) -> bool {
        CliToolBridge::end_approval_wait(self, reason)
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(CliToolBridge::close(self))
    }
}

/// The services a CLI run reaches beyond one invocation.
pub trait RunHost: WorkerHost {
    /// The session's `context` when the requester may act in it
    /// (`findById` + `canActInSession`); `None`: ownership mismatch.
    fn session_access(&self) -> BoxFuture<'_, Result<Option<Value>, String>>;
    /// `fetchHistory()` of a root run.
    fn history(&self) -> BoxFuture<'_, Result<HistoryLoad, String>>;
    /// Persists the root's user message (`messageRepository.create`,
    /// `incrementMessageCount`); its transcript cursor.
    fn persist_user_message(
        &self,
        content: String,
    ) -> BoxFuture<'_, Result<Option<super::worker::Cursor>, String>>;
    /// `createAgentActivityTools()` and `buildToolDiscoveryHandlers(registered)`.
    fn run_tools(&self, _registered: &[ToolDef]) -> Vec<ToolDef> {
        Vec::new()
    }
    /// `startCliToolBridge`.
    fn start_bridge(
        &self,
        options: BridgeOptions,
    ) -> BoxFuture<'_, std::io::Result<Arc<dyn RunBridge>>> {
        Box::pin(async move {
            let started: Arc<dyn RunBridge> = Arc::new(bridge::start(options).await?);
            Ok(started)
        })
    }
    /// The bridge's view of a registered tool.
    fn bridge_tool(&self, def: &ToolDef) -> BridgeTool {
        BridgeTool::new(&def.name, &def.description, def.parameters.clone())
    }
    /// `advertisedBridgeTools()`: the codemode or lazy subset.
    fn advertised(&self, tools: Vec<ToolDef>) -> Vec<ToolDef> {
        tools
    }
    /// `toolExecutor.toolsDisabled`.
    fn tools_disabled(&self) -> bool {
        false
    }
    fn tool_blocked(&self, _name: &str) -> bool {
        false
    }
    /// The tool is `final` (a delegation pause covers it).
    fn is_final_tool(&self, _name: &str) -> bool {
        false
    }
    /// `toolExecutor.handleToolCalls([{ id, name, arguments }])`. `abort` is
    /// the executor's signal (`abortController`): it fires on stop, failure
    /// and run end, and the call must then stop its work and settle.
    fn execute_tool(
        &self,
        call_id: String,
        name: String,
        args: Map<String, Value>,
        abort: CancellationToken,
    ) -> BoxFuture<'_, Result<ToolOutcome, ToolFault>>;
    /// Why this CLI may be given nothing more of its conversation; `None`: it
    /// may. Asked before each hand-over: the conversation's protection level
    /// can rise while the CLI runs.
    fn withheld(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(std::future::ready(None))
    }
    /// `toolExecutor.getSideEffectCounters()`.
    fn native_counters(&self) -> Value {
        super::worker::empty_counters()
    }
    /// The role's skill index (`buildPromptSummary` over the assigned skills
    /// not starting with `native_prefix`).
    fn skill_index(
        &self,
        role: &str,
        native_prefix: Option<&str>,
    ) -> BoxFuture<'_, Result<String, String>>;
    /// `pluginPromptSections(role)`: the text of each installed plugin's
    /// prompt contribution for this role.
    fn plugin_sections(&self, _role: &str) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async { Vec::new() })
    }
    /// `workPlanRepository.read(session, user)`: `{ revision, current }`.
    fn work_plan(&self) -> BoxFuture<'_, Result<Value, String>>;
    /// `runPermissionProfile(context)`.
    fn permission_run(&self) -> BoxFuture<'_, Result<Option<PermissionRun>, String>>;
    fn environment(&self) -> Option<RunEnvironment> {
        None
    }
    /// Give a person's steer the CLI was never shown back to its root queue,
    /// which puts it back in the session's queue (S8). False: the host keeps
    /// none (a child's guidance, no queue), and the steer stays noted.
    fn give_back_steer(&self, _id: &str, _content: &str) -> bool {
        false
    }
    // The detached-child manager.
    fn detached_count(&self) -> usize;
    fn detached_list(&self) -> Vec<PendingDetached>;
    fn take_notices(&self) -> Vec<String>;
    /// `computeAutoCollectTimeoutMs()`.
    fn auto_collect_timeout(&self) -> Duration;
    fn collect_all(&self, timeout: Duration) -> BoxFuture<'_, Vec<ChildResult>>;
    fn cancel_all(&self, reason: &str);
    fn redeliver_last(&self) -> usize;
    fn interrupt_waits(&self);
    /// `swarmNodeRepository.markCollected(nodeId)`.
    fn mark_collected(&self, node_id: String) -> BoxFuture<'_, Result<(), String>>;
    /// `inlineUiRepairMessage(text)`.
    fn inline_ui_repair(&self, text: String) -> BoxFuture<'_, Result<Option<String>, String>>;
    /// `storeInlineUiBlocks(text, …).text`.
    fn store_inline_ui(&self, text: String) -> BoxFuture<'_, Result<String, String>>;
    /// `auditRepository.logAgentCompleted` / `logAgentFailed`.
    fn audit(&self, completed: bool, details: Value) -> BoxFuture<'_, Result<(), String>>;
    /// `agentRepository.updateStatus`.
    fn update_status(&self, patch: Value) -> BoxFuture<'_, Result<(), String>>;
    /// `recordAgentCompletion`.
    fn record_completion(&self, record: Value) -> BoxFuture<'_, Result<(), String>>;
    /// `getPermissionManager().cancelWaits(agentId)`.
    fn cancel_waits(&self) {}
}

/// The run's own settings (the parts of `AgentContext`/config the run layer reads).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // context flags
pub struct RunSetup {
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub topic: String,
    /// `context.attended === true`.
    pub attended: bool,
    /// `metadata.hostServices === true`.
    pub host_services: bool,
    /// `metadata.inlineUiOffered === true`.
    pub inline_ui_offered: bool,
    /// `metadata.pipelineId` is set: the bridge's tool timeout floor applies.
    pub pipeline: bool,
    /// The bridge's shell fallback, argv prefix (`<octipus-mcp> agent-bridge-client`).
    pub bridge_helper: Vec<String>,
    /// How long a tool call may wait on a human (5 minutes).
    pub approval_timeout: Duration,
    /// `context.createdAt` (durations).
    pub created_at: Instant,
}

#[derive(Default)]
struct RunState {
    status: &'static str,
    in_run: bool,
    pauses: HashSet<&'static str>,
    pause_started: Option<tokio::time::Instant>,
    paused: Duration,
    run_started: Option<tokio::time::Instant>,
    /// `metadata.interruption.reason` (`markStopped`): the first stop's reason.
    stop_reason: Option<String>,
    /// The open questions of this agent, oldest first, and whether a bridged
    /// Octipus tool asks it (else a tool of the CLI itself).
    questions: Vec<(String, bool)>,
    bridge: Option<Arc<dyn RunBridge>>,
    /// Codex guidance shown but not acknowledged (`pendingCodexGuidance`), in order.
    pending_codex: Vec<(String, Message)>,
    /// The turn's note counted the guidance left: it is not given back after.
    steers_noted: bool,
    plan_mode: bool,
}

/// One CLI agent: [`CliWorker`] plus the run layer around its invocations.
pub struct CliAgentRun {
    me: Weak<Self>,
    worker: CliWorker,
    host: Arc<dyn RunHost>,
    setup: RunSetup,
    root: bool,
    agent_id: String,
    session_id: String,
    model: String,
    role: String,
    codex: bool,
    state: Mutex<RunState>,
    /// Held by a stop until it has cancelled the children, so a run that
    /// fails because of it reports after it, as Node's synchronous `stop()`.
    stopping: Mutex<()>,
    /// `abortController`: cancels executor calls on stop, failure and run end.
    abort: CancellationToken,
}

fn text(t: impl Into<String>) -> Value {
    json!({ "type": "text", "text": t.into() })
}

fn quote(v: &str) -> String {
    format!("'{}'", v.replace('\'', "'\"'\"'"))
}

impl CliAgentRun {
    #[must_use]
    pub fn new(
        worker_setup: WorkerSetup,
        setup: RunSetup,
        host: Arc<dyn RunHost>,
        tools: Vec<ToolDef>,
    ) -> Arc<Self> {
        let codex = cli_tool_for(&worker_setup.model).is_some_and(|t| t.adapter == "Codex CLI");
        let (root, agent_id, session_id, model, role) = (
            worker_setup.root,
            worker_setup.agent_id.clone(),
            worker_setup.session_id.clone(),
            worker_setup.model.clone(),
            worker_setup.role.clone(),
        );
        let worker_host: Arc<dyn WorkerHost> = host.clone();
        let worker = CliWorker::new(worker_setup, worker_host, tools);
        let run = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            worker,
            host,
            setup,
            root,
            agent_id,
            session_id,
            model,
            role,
            codex,
            state: Mutex::new(RunState {
                status: "idle",
                ..RunState::default()
            }),
            abort: CancellationToken::new(),
            stopping: Mutex::new(()),
        });
        let (clock, stop) = (Arc::downgrade(&run), Arc::downgrade(&run));
        run.worker.link_run(RunLink {
            active: Arc::new(move || clock.upgrade().map_or(Duration::ZERO, |run| run.elapsed())),
            stopped: Arc::new(move || {
                if let Some(run) = stop.upgrade() {
                    run.stop_effects(DEFAULT_STOP_REASON);
                }
            }),
        });
        run
    }

    /// Waits until the aborted bridged tool calls have settled, so no
    /// executor work outlives the run.
    async fn settle_tool_calls(&self) {
        let deadline = Instant::now() + SETTLE_LIMIT;
        while self.worker.active_bridge_calls() > 0 {
            if Instant::now() >= deadline {
                tracing::warn!(agent = %self.agent_id, "Bridged tool calls still active after the run ended");
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The worker under this run (conversation state, snapshot).
    #[must_use]
    pub fn worker(&self) -> &CliWorker {
        &self.worker
    }

    fn state(&self) -> MutexGuard<'_, RunState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn emit(&self, kind: &str, data: Value) {
        self.host.emit(kind, data);
    }

    fn aborted(&self) -> bool {
        self.worker.snapshot().aborted
    }

    fn buffered(&self) -> bool {
        cli_tool_for(&self.model).is_some_and(super::worker::CliTool::buffers_output)
    }

    /// No follow-up reads them: the person's steers the CLI was never shown
    /// go back to their root, to run as their own messages (S8). What the
    /// host does not take stays queued, and noted as unhandled.
    fn give_back_unshown(&self) {
        let returned: Vec<String> = self
            .worker
            .unshown_steers()
            .into_iter()
            .filter(|(id, content)| self.host.give_back_steer(id, content))
            .map(|(id, _)| id)
            .collect();
        if !returned.is_empty() {
            self.worker.drop_steers(&returned);
            self.emit(
                "thought",
                json!({ "type": "guidance_returned", "count": returned.len() }),
            );
        }
    }

    fn pending_guidance_count(&self) -> usize {
        self.worker.snapshot().steering_queue.len() + self.state().pending_codex.len()
    }

    fn set_pause(&self, reason: &'static str, on: bool) {
        let mut st = self.state();
        if on {
            st.pauses.insert(reason);
        } else {
            st.pauses.remove(reason);
        }
        if !st.pauses.is_empty() && st.pause_started.is_none() {
            st.pause_started = Some(tokio::time::Instant::now());
        }
        if st.pauses.is_empty()
            && let Some(at) = st.pause_started.take()
        {
            st.paused += at.elapsed();
        }
    }

    /// Active run time (paused time excluded).
    fn elapsed(&self) -> Duration {
        let st = self.state();
        let Some(start) = st.run_started else {
            return Duration::ZERO;
        };
        let current = st.pause_started.map_or(Duration::ZERO, |at| at.elapsed());
        start.elapsed().saturating_sub(st.paused + current)
    }

    /// `canAcceptSteering()`.
    #[must_use]
    pub fn can_accept_steering(&self) -> bool {
        self.worker.can_accept_steering()
    }

    /// `acceptsMidTurnSteering()`: a buffered CLI reads guidance only later.
    #[must_use]
    pub fn accepts_mid_turn_steering(&self) -> bool {
        self.can_accept_steering() && !self.buffered()
    }

    /// `steer(message)`.
    pub fn steer(&self, message: Message) -> bool {
        let accepted = self.worker.steer(message);
        if accepted {
            self.host.interrupt_waits();
        }
        accepted
    }

    /// The agent's status (`context.status`).
    #[must_use]
    pub fn status(&self) -> &'static str {
        self.state().status
    }

    /// Guidance not yet handled: queued, or shown to Codex and not acknowledged.
    #[must_use]
    pub fn pending_guidance(&self) -> usize {
        self.pending_guidance_count()
    }

    /// `stop()`: also cancels executor calls, detached children and pending approvals.
    pub fn stop(&self) {
        self.stop_with(DEFAULT_STOP_REASON);
    }

    /// `stop(reason)`: the reason is the run's interruption (`markStopped`).
    pub fn stop_with(&self, reason: &str) {
        self.state()
            .stop_reason
            .get_or_insert_with(|| reason.to_owned());
        let _stopping = self.stop_gate();
        if self.worker.stop() {
            self.state().status = "stopped";
            self.stop_effects(reason);
        }
    }

    fn stop_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.stopping
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What `stop()` does beyond stopping the CLI.
    fn stop_effects(&self, reason: &str) {
        self.state()
            .stop_reason
            .get_or_insert_with(|| reason.to_owned());
        self.abort.cancel();
        self.host.cancel_all("CLI agent stopped");
        self.host.cancel_waits();
    }

    /// `getSideEffectCounters()`.
    #[must_use]
    pub fn side_effect_counters(&self) -> Option<Value> {
        self.worker
            .merged_side_effect_counters(&self.host.native_counters())
    }

    /// One question of this agent opened or ended: the run clock stands
    /// still while any is open, the clock of the bridged call while a
    /// `bridged` one is, and each has its own approval timeout.
    pub fn approval_wait_changed(&self, waiting: bool, request_id: &str, bridged: bool) {
        let (bridge, any, any_bridged) = {
            let mut st = self.state();
            if !st.in_run {
                return;
            }
            st.questions.retain(|(id, _)| id != request_id);
            if waiting {
                st.questions.push((request_id.to_owned(), bridged));
            }
            (
                st.bridge.clone(),
                !st.questions.is_empty(),
                st.questions.iter().any(|(_, bridged)| *bridged),
            )
        };
        self.set_pause("approval", any);
        if let Some(b) = bridge.filter(|_| bridged) {
            b.set_approval_waiting(any_bridged);
        }
        if waiting {
            self.emit(
                "thought",
                json!({ "type": "blocked_progress", "reason": "waiting for approval", "blockedForMs": 0 }),
            );
            // Human approvals remain mandatory; a CLI subprocess cannot hold a
            // serialized tool call while its MCP client gives up.
            let (me, after) = (self.me.clone(), self.setup.approval_timeout);
            let request_id = request_id.to_owned();
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                if let Some(run) = me.upgrade() {
                    run.end_approval_wait(APPROVAL_TIMEOUT_REASON, |(id, _)| *id == request_id);
                }
            });
        }
    }

    /// `endApprovalWait(reason)` for the oldest open question `which` picks;
    /// nothing when none does.
    fn end_approval_wait(&self, reason: &str, which: impl Fn(&(String, bool)) -> bool) {
        let (question, bridge) = {
            let st = self.state();
            let question = st.questions.iter().find(|q| which(q)).cloned();
            (question, st.bridge.clone())
        };
        let Some((awaited, bridged)) = question else {
            return;
        };
        if self.worker.terminal_emitted() || self.aborted() {
            return;
        }
        let error = approval_wait_reason(reason, Some(&awaited));
        self.worker.set_run_error(error.clone());
        // Flush an explicit not-run result before terminating the CLI transport.
        if reason == APPROVAL_TIMEOUT_REASON
            && bridged
            && bridge.is_some_and(|b| b.end_approval_wait(&error))
        {
            self.state().status = "failed";
            return;
        }
        self.stop();
    }

    /// The skill index system message (`cliSkillIndex`).
    async fn skill_index(&self) -> String {
        let system = self.worker.snapshot_system();
        if system.iter().any(|m| m.contains(SKILL_MARKER)) {
            return String::new();
        }
        let adapter = cli_tool_for(&self.model).map(|t| t.adapter);
        let native = match adapter {
            Some("Claude Code") => Some("external:claude-user:"),
            Some("Codex CLI") => Some("external:codex-"),
            _ => None,
        };
        let key = format!("{}|{}|{native:?}", self.setup.user_id, self.role);
        let previous = {
            let cache = SKILL_INDEX.lock().unwrap_or_else(PoisonError::into_inner);
            match cache.get(&key) {
                Some((at, value)) if at.elapsed() <= SKILL_INDEX_TTL => return value.clone(),
                other => other.map(|(_, v)| v.clone()),
            }
        };
        let fetch = async {
            match self.host.skill_index(&self.role, native).await {
                Ok(index) if index.is_empty() => String::new(),
                Ok(index) => format!(
                    "{index}\nWhen a task matches one of these skills, load it with get_skill before starting and follow it."
                ),
                // A failed refresh keeps the last index: it is fingerprinted, so
                // dropping it would restart every resumable vendor conversation.
                Err(e) => {
                    tracing::warn!(agent = %self.agent_id, error = %e, "CLI skill index refresh failed");
                    previous.clone().unwrap_or_default()
                }
            }
        };
        // A resumable vendor fingerprints the index, so it waits for it;
        // elsewhere the index is optional and never holds the spawn > 300 ms.
        let resumable = matches!(
            adapter,
            Some(
                "Claude Code"
                    | "Codex CLI"
                    | "Muse Code"
                    | "Grok Build"
                    | "Antigravity"
                    | "Copilot"
            )
        );
        let value = if resumable {
            fetch.await
        } else {
            // ponytail: a timed-out fetch is dropped (Node lets it finish into
            // the cache); the next run fetches again.
            match tokio::time::timeout(Duration::from_millis(300), fetch).await {
                Ok(v) => v,
                Err(_) => return previous.unwrap_or_default(),
            }
        };
        SKILL_INDEX
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, (Instant::now(), value.clone()));
        value
    }

    /// `controlContext()`: the run-context JSON.
    ///
    /// # Errors
    /// The work plan or the permission profile could not be read.
    #[allow(clippy::too_many_lines)] // controlContext, in key order
    pub async fn control_context(&self) -> Result<String, String> {
        let plan = self.host.work_plan().await?;
        let permission = self.host.permission_run().await?;
        // Last before the guidance counts as handed over: what is withheld
        // stays queued.
        if let Some(why) = self.host.withheld().await {
            return Err(why);
        }
        let (presented, live) = self.worker.present_guidance();
        let (guidance, items) = {
            let mut st = self.state();
            if self.codex {
                for m in &presented {
                    st.pending_codex
                        .push((uuid::Uuid::new_v4().to_string(), m.clone()));
                }
                let guidance: Vec<String> = st
                    .pending_codex
                    .iter()
                    .map(|(_, m)| m.content.clone())
                    .collect();
                let items: Vec<Value> = st
                    .pending_codex
                    .iter()
                    .map(|(id, m)| json!({ "id": id, "content": m.content }))
                    .collect();
                (guidance, Some(items))
            } else {
                (presented.iter().map(|m| m.content.clone()).collect(), None)
            }
        };
        if !presented.is_empty() && !live {
            let kind = if self.codex {
                "steering_presented"
            } else {
                "steering_delivered"
            };
            self.emit(
                "thought",
                json!({ "type": kind, "delivery": "CLI context", "count": presented.len() }),
            );
        }
        let env = self.host.environment();
        let mut out = Map::new();
        if let Some(p) = permission {
            let mut a = Map::new();
            a.insert("pipelineId".into(), json!(p.pipeline_id));
            if let Some(at) = p.approved_at {
                a.insert("approvedAt".into(), json!(at));
            }
            if let Some(scope) = &p.execution_scope {
                a.insert("executionScope".into(), json!(scope));
            }
            a.insert("repositories".into(), json!(p.repositories));
            if p.execution_scope.as_deref() == Some("run") {
                a.insert("commandListRequired".into(), json!(false));
                a.insert("note".into(), json!("The owner approved shell work for this entire run, including new scripts, remote deployment, cleanup, verification and network/credential use. No command list or new per-command consent is required inside the approved repository scope. Historical refusals under the previous profile are not current decisions: use the current permission check and actual execution result. Existing DENY rules, filesystem and shared-workspace restrictions still apply."));
            } else {
                a.insert("commandListRequired".into(), json!(true));
                a.insert("commands".into(), json!(p.commands));
                a.insert("note".into(), json!("This is a legacy command-scoped profile. Use the listed commands for remote verification; transport/output-only verification variants retain the same fixed target. Other commands still need consent."));
            }
            out.insert("pipelineApproval".into(), Value::Object(a));
        }
        out.insert("agentId".into(), json!(self.agent_id));
        out.insert("sessionId".into(), json!(self.session_id));
        if let Some(w) = &self.setup.workspace_id {
            out.insert("workspaceId".into(), json!(w));
        }
        out.insert("planMode".into(), json!(self.state().plan_mode));
        out.insert(
            "executionEnvironment".into(),
            env.as_ref().map_or_else(
                || json!({ "backend": "legacy", "note": "No environment selected. Existing sandbox, CLI and credential settings apply. Configure Settings → Environments & Access for a consistent runtime." }),
                |e| e.description.clone(),
            ),
        );
        out.insert("approvalSurface".into(), json!({ "attended": self.setup.attended, "background": !self.setup.attended,
            "ownerInbox": env.as_ref().is_some_and(|e| e.background_ask),
            "note": "The current environment policy is authoritative. An earlier no-approval-channel refusal does not describe a newly configured environment." }));
        out.insert("shellCapabilities".into(), json!({
            "hostServices": env.as_ref().map_or(self.setup.host_services, |e| e.host_services),
            "androidDevices": if env.is_some() { "Device checks run on the selected machine/account. Trusted host mode sees that account’s host ADB server and devices; isolated mode needs its network/host-services grant. Check adb devices -l there before claiming a phone is unavailable. Profile grants follow children." } else { "Installed Android SDK tools are mounted read-only. For device tests, registered shell calls need network:true to reach the host ADB server on localhost:5037; approved hostServices grants this automatically and also exposes USB devices. Check adb devices -l in the testing runtime before declaring a device unavailable. USB access retains host OS permissions; a phone may still need authorization on its screen. Child agents do not inherit hostServices." },
            "browserCache": "Shared host browser runtimes are mounted read-only independently of hostServices; compatible revisions must already be installed.",
            "docker": "Use permitted dedicated docker tools for host containers; compose_project provides repository-scoped local lifecycle when available. Remote stacks require approved SSH shell commands.",
            "note": if env.is_some() { "Registered shell commands follow executionEnvironment above. Host runs use the OS account; sandbox runs require isolation; SSH runs use the remote machine. API connections have separate service targets." } else { "Registered shell commands use the Octipus sandbox. Without approved hostServices a missing Docker socket describes that sandbox, not the host. Native vendor CLI Bash may have different host access. A root context does not inherit child pipeline approval; inspect that pipeline status for its scope." },
        }));
        out.insert("workPlan".into(), json!(format_work_plan_context(&plan)));
        out.insert("guidance".into(), json!(guidance));
        if let Some(items) = items {
            out.insert("guidanceItems".into(), Value::Array(items));
        }
        // Child-waiting notices go out passively, on the next tool response.
        let notices = self.host.take_notices();
        if !notices.is_empty() {
            out.insert("childNotices".into(), json!(notices));
        }
        if self.host.detached_count() > 0 {
            let list: Vec<Value> = self
                .host
                .detached_list()
                .into_iter()
                .map(|p| json!({ "childId": p.child_id, "topic": p.topic, "runningMs": p.running_ms }))
                .collect();
            out.insert("detachedChildren".into(), Value::Array(list));
            out.insert("detachedChildrenNote".into(), json!("Call collect_children before your final answer to receive their results; otherwise the run collects them for you."));
        }
        out.insert("guidanceDelivery".into(), json!(if self.codex {
            "These are pending owner/session instructions. Briefly answer questions or acknowledge a scope/authorization change in user-visible commentary before continuing affected work. After applying each instruction or reporting its blocker, call get_cli_run_context with acknowledgeGuidanceIds containing its id. A completed CLI turn does not acknowledge guidance. Acknowledgement is receipt, not proof of completion. Pending plan feedback must be acknowledged through update_work_plan."
        } else {
            "Review this guidance before further affected work. Pending feedback must be acknowledged through update_work_plan."
        }));
        Ok(stringify(&Value::Object(out)))
    }

    /// The `get_cli_run_context` tool: acknowledges Codex guidance ids, then
    /// returns the run context.
    ///
    /// # Errors
    /// An unknown acknowledgement, or the context could not be read.
    pub async fn run_context_tool(&self, args: &Map<String, Value>) -> Result<String, String> {
        if let Some(ids) = args.get("acknowledgeGuidanceIds") {
            let unknown = || {
                "Unknown guidance acknowledgement; read current guidance before acknowledging it."
                    .to_owned()
            };
            let ids: Vec<String> = match ids.as_array() {
                Some(a) if self.codex => a
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect::<Option<_>>()
                    .ok_or_else(unknown)?,
                _ => return Err(unknown()),
            };
            {
                let mut st = self.state();
                if ids
                    .iter()
                    .any(|id| !st.pending_codex.iter().any(|(k, _)| k == id))
                {
                    return Err(unknown());
                }
                st.pending_codex.retain(|(k, _)| !ids.contains(k));
            }
            if !ids.is_empty() {
                self.emit(
                    "thought",
                    json!({ "type": "steering_acknowledged", "count": ids.len() }),
                );
            }
        }
        self.control_context().await
    }

    fn available_tools(&self) -> Vec<ToolDef> {
        let disabled = self.host.tools_disabled();
        self.worker
            .tools()
            .into_iter()
            .filter(|t| {
                !disabled
                    || matches!(
                        t.name.as_str(),
                        "get_work_plan" | "update_work_plan" | "get_cli_run_context"
                    )
            })
            .collect()
    }

    /// `executeBridgedTool(name, args)`: `{ content, isError }`, or an
    /// unexpected fault.
    async fn execute_bridged_tool(
        &self,
        name: String,
        args: Map<String, Value>,
    ) -> Result<Value, String> {
        self.worker.bridge_call(true);
        let delegation =
            DELEGATION_TOOLS.contains(&name.as_str()) || self.host.is_final_tool(&name);
        if delegation {
            self.set_pause("delegation", true);
        }
        // What these two hand over counts as delivered: not taken in vain.
        let takes = matches!(name.as_str(), "get_cli_run_context" | "collect_children");
        let before = if takes {
            self.host.withheld().await
        } else {
            None
        };
        // A collect answer can be lost without the bridge noticing: with
        // nothing pending, re-send the last settled batch once.
        let resent =
            if name == "collect_children" && before.is_none() && self.host.detached_count() == 0 {
                self.host.redeliver_last()
            } else {
                0
            };
        let id = uuid::Uuid::new_v4().to_string();
        let outcome = match &before {
            Some(_) => Ok(ToolOutcome {
                messages: Vec::new(),
                is_error: true,
            }),
            None => {
                self.host
                    .execute_tool(id, name.clone(), args, self.abort.clone())
                    .await
            }
        };
        // The call itself, or what ran beside it, can have raised the level. The
        // run context has looked for itself, before it took the guidance.
        let ran = before.is_none();
        let withheld = match before {
            Some(why) => Some(format!("\"{name}\" was not run: {why}")),
            None if name == "get_cli_run_context" => None,
            None => self
                .host
                .withheld()
                .await
                .map(|why| format!("\"{name}\" ran, but its result is withheld: {why}")),
        };
        let result = match outcome {
            Ok(_) if withheld.is_some() => {
                let why = withheld.unwrap_or_default();
                if ran && name == "collect_children" {
                    // Its results reach the user with the answer instead.
                    self.host.redeliver_last();
                }
                tracing::info!(agent = %self.agent_id, tool = name, %why, "Nothing more is handed to the CLI agent");
                Ok(
                    json!({ "content": [text(format!("{why} The same holds for every further result: finish with what you have and tell the user."))], "isError": true }),
                )
            }
            Err(fault) => {
                let mut out = Err(fault.message.clone());
                if !self.aborted() {
                    self.worker.set_run_error(fault.message.clone());
                    let refused =
                        format!("Permission denied for \"{name}\": the approval was not granted ");
                    if fault.approval_not_granted || fault.message.starts_with(&refused) {
                        // Reject queued calls now, but flush the refusal before the stop.
                        self.state().status = "failed";
                        out = Ok(json!({ "content": [text(fault.message)], "isError": true }));
                    } else {
                        self.stop();
                    }
                }
                out
            }
            Ok(outcome) => {
                let context = match self.control_context().await {
                    Ok(c) => format!("{RUN_CONTEXT}{c}"),
                    Err(e) => {
                        tracing::warn!(agent = %self.agent_id, error = %e, "CLI context refresh failed after tool execution");
                        "Tool execution finished. Run context refresh is temporarily unavailable; use get_cli_run_context before further affected work.".to_owned()
                    }
                };
                let mut parts = Vec::new();
                if self.codex {
                    parts.push(text(context.clone()));
                }
                parts.extend(outcome.messages.into_iter().map(text));
                if resent > 0 {
                    parts.push(text(format!("[Octipus] Nothing was pending, so these {resent} result(s) are from your previous collect_children call, re-sent in case its response did not reach you.")));
                }
                if !self.codex {
                    parts.push(text(context));
                }
                Ok(json!({ "content": parts, "isError": outcome.is_error }))
            }
        };
        self.worker.bridge_call(false);
        if delegation {
            self.set_pause("delegation", false);
        }
        result
    }

    fn bridge_options(&self) -> BridgeOptions {
        let me = self.me.clone();
        let with = move |f: &dyn Fn(&Self)| {
            if let Some(run) = me.upgrade() {
                f(&run);
            }
        };
        let (m1, m2, m3, m4, m5) = (
            self.me.clone(),
            self.me.clone(),
            self.me.clone(),
            self.me.clone(),
            self.me.clone(),
        );
        let mut options = BridgeOptions::new(
            Arc::new(move || {
                m1.upgrade().map_or_else(Vec::new, |run| {
                    run.available_tools()
                        .iter()
                        .map(|t| run.host.bridge_tool(t))
                        .collect()
                })
            }),
            Arc::new(move |name, args| {
                let run = m2.upgrade();
                Box::pin(async move {
                    match run {
                        Some(run) => run.execute_bridged_tool(name, args).await,
                        None => Err("CLI run ended".into()),
                    }
                })
            }),
            Arc::new(move || {
                m3.upgrade()
                    .is_some_and(|run| run.state().status == "running" && !run.aborted())
            }),
        );
        options.registered = Some(Arc::new(move |name: &str| {
            m4.upgrade()
                .is_some_and(|run| run.worker.tools().iter().any(|t| t.name == name))
        }));
        let blocked = self.me.clone();
        options.blocked = Some(Arc::new(move |name: &str| {
            blocked
                .upgrade()
                .is_some_and(|run| run.host.tool_blocked(name))
        }));
        options.advertised_tools = Some(Arc::new(move || {
            m5.upgrade().map_or_else(Vec::new, |run| {
                run.host
                    .advertised(run.available_tools())
                    .iter()
                    .map(|t| run.host.bridge_tool(t))
                    .collect()
            })
        }));
        let abandon = with.clone();
        options.abandoned = Some(Arc::new(move |_: &str| {
            abandon(&|run| run.end_approval_wait(APPROVAL_DISCONNECT_REASON, |q| q.1));
        }));
        let deliver = with.clone();
        options.delivered = Some(Arc::new(move || {
            deliver(&|run| {
                let snap = run.worker.snapshot();
                if snap.run_error.is_some() && !snap.aborted {
                    run.stop();
                } else {
                    run.worker.wake();
                }
            });
        }));
        options.unqueued = ["get_cli_run_context", "get_work_plan"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        options.long_wait = DELEGATION_TOOLS.into_iter().map(str::to_owned).collect();
        if self.setup.pipeline {
            options.tool_timeout_floor_ms = PIPELINE_SHELL_TIMEOUT_FLOOR_MS;
        }
        options.undelivered = Some(Arc::new(move |name: &str| {
            if name == "collect_children" {
                with(&|run| {
                    let restored = run.host.redeliver_last();
                    if restored > 0 {
                        tracing::warn!(agent = %run.agent_id, restored, "collect_children response undelivered; results kept for the next collect");
                    }
                });
            }
        }));
        options
    }

    fn add_system_message(&self, content: String) {
        self.worker.update_turn(|t| {
            t.system_messages.push(content.clone());
            t.messages.push(Message {
                id: None,
                role: "system".into(),
                content,
                images: Vec::new(),
            });
        });
    }

    fn push(&self, role: &str, content: String) {
        self.worker.update_turn(|t| {
            t.messages.push(Message {
                id: None,
                role: role.into(),
                content,
                images: Vec::new(),
            });
        });
    }

    async fn execute(&self) -> Result<String, CliError> {
        self.worker.execute_cli(ExecOpts::default()).await
    }

    fn aborted_error(&self) -> CliError {
        let snap = self.worker.snapshot();
        let interruption = self.state().stop_reason.clone();
        CliError::plain(snap.run_error.or(snap.abort_reason).unwrap_or_else(|| {
            format!(
                "Agent aborted: {}",
                interruption.as_deref().unwrap_or("unknown cause")
            )
        }))
    }

    /// `checkLateFeedback`: pending plan feedback becomes guidance.
    async fn check_late_feedback(&self) {
        if !self
            .worker
            .tools()
            .iter()
            .any(|t| t.name == "update_work_plan")
        {
            return;
        }
        match self.host.work_plan().await {
            Ok(state) => {
                let pending = state["current"]["feedback"]
                    .as_array()
                    .is_some_and(|f| f.iter().any(|f| f["status"] == "pending"));
                if pending {
                    self.worker.queue_guidance(Message::user(
                        "New plan feedback arrived. Read the current plan and handle pending feedback before finalizing.",
                    ));
                }
            }
            // Feedback stays pending in the plan record; a read outage does not fail a finished run.
            Err(e) => {
                tracing::warn!(agent = %self.agent_id, error = %e, "Late plan feedback check failed");
            }
        }
    }

    /// `settleDetachedChildren`: a CLI that finished without
    /// `collect_children` still gets its children's results: one merge
    /// turn with ample budget left, otherwise the results are appended.
    fn settle_detached(
        &self,
        result: String,
        buffered: bool,
    ) -> BoxFuture<'_, Result<String, CliError>> {
        Box::pin(async move {
            let timeout = self.host.auto_collect_timeout();
            tracing::warn!(agent = %self.agent_id, pending = self.host.detached_count(), "Auto-collecting detached children left by the CLI before finalizing");
            self.set_pause("delegation", true);
            let collected = self.host.collect_all(timeout).await;
            self.set_pause("delegation", false);
            for r in collected
                .iter()
                .filter(|r| r.status != ChildStatus::Timeout)
            {
                if let Err(e) = self.host.mark_collected(r.node_id.clone()).await {
                    // The orphan reaper settles the node later.
                    tracing::warn!(agent = %self.agent_id, node = %r.node_id, error = %e, "Could not mark an auto-collected child as collected");
                }
            }
            let snap = self.worker.snapshot();
            let mut withheld = self.host.withheld().await.is_some();
            if !snap.steering_queue.is_empty() && !snap.aborted && !withheld {
                self.push("assistant", result.clone());
                match self.control_context().await {
                    Ok(context) => {
                        self.push("user", format!("Collection interrupted by new guidance. Children remain running; decide whether to steer_child or handle the change after collecting.\n{}\n{context}", format_collected_results(&collected)));
                        let result = self.execute().await?;
                        return if self.host.detached_count() > 0 {
                            self.settle_detached(result, buffered).await
                        } else {
                            Ok(result)
                        };
                    }
                    // The level rose since: the guidance stays open, and the
                    // children end below as with any other withheld turn.
                    Err(_) if self.host.withheld().await.is_some() => withheld = true,
                    Err(e) => return Err(CliError::plain(e)),
                }
            }
            let mut result = result;
            if !collected.is_empty() {
                let block = format_collected_results(&collected);
                let snap = self.worker.snapshot();
                let timeout_ms = self.worker.timeout_ms();
                #[allow(clippy::cast_possible_truncation)] // milliseconds
                let remaining = i128::from(timeout_ms) - self.elapsed().as_millis().cast_signed();
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let floor = 60_000_f64.max(timeout_ms as f64 * 0.2) as i128;
                let can_merge = !snap.aborted
                    && !withheld
                    && !buffered
                    && snap.iteration + 1 < snap.max_iterations
                    && remaining > floor;
                let mut merged = String::new();
                if can_merge {
                    self.push("assistant", result.clone());
                    self.push("user", format!("Your detached subagents reported. Write ONE unified final answer for the user that merges these results — deduplicate, do not label per child, and say so if they disagree. An entry marked running has not finished: say that rather than inventing its conclusion.\n{block}"));
                    match self.execute().await {
                        Ok(m) => merged = m,
                        Err(e) => {
                            tracing::warn!(agent = %self.agent_id, error = %e, "Merge turn for detached results failed; appending them instead");
                        }
                    }
                }
                let n = collected.len();
                result = if merged.trim().is_empty() {
                    format!(
                        "{result}\n\n[Octipus] {n} detached subagent{} reported after this CLI's last Octipus tool call; the results were not merged into the answer above:\n{block}",
                        if n == 1 { "" } else { "s" }
                    )
                } else {
                    merged
                };
            }
            let late = collected.iter().any(|r| r.status == ChildStatus::Timeout);
            if self.host.detached_count() > 0 && !collected.is_empty() && !late {
                // The merge turn started them.
                return self.settle_detached(result, buffered).await;
            }
            if self.host.detached_count() > 0 {
                tracing::warn!(agent = %self.agent_id, "Cancelling detached children still pending at CLI completion");
                self.host
                    .cancel_all("parent completed without collecting all children");
            }
            Ok(result)
        })
    }

    /// `run(userMessage)`: one agent turn.
    ///
    /// # Errors
    /// The run failed or was stopped; the terminal events and records are written.
    pub async fn run(&self, user_message: Option<String>) -> Result<String, CliError> {
        let result = if self.root {
            match self.host.history().await {
                Ok(history) => {
                    self.worker.update_turn(|t| {
                        let system: Vec<Message> = t
                            .messages
                            .iter()
                            .filter(|m| m.role == "system")
                            .cloned()
                            .collect();
                        t.messages = history.messages;
                        t.messages.extend(system);
                        t.generation = history.generation;
                        t.cleared_at = history.cleared_at;
                    });
                    self.run_internal(user_message).await
                }
                Err(e) => Err(CliError::plain(e)),
            }
        } else {
            self.run_internal(user_message).await
        };
        // However it ended (an error, a turn limit, a budget): the person's
        // steers it never saw go back too. The root drops them on a stop.
        // Once only: what a note already counted stays noted.
        if !self.state().steers_noted {
            self.worker.close_steering();
            self.give_back_unshown();
        }
        self.worker.finish();
        result
    }

    async fn run_internal(&self, user_message: Option<String>) -> Result<String, CliError> {
        let outcome = self.run_body(user_message).await;
        let outcome = match outcome {
            Ok(result) => Ok(result),
            Err(error) => {
                self.fail(&error).await;
                Err(error)
            }
        };
        // finally
        self.worker.close_steering();
        let bridge = {
            let mut st = self.state();
            st.questions.clear();
            st.in_run = false;
            st.bridge.take()
        };
        self.abort.cancel();
        self.host.cancel_waits();
        self.settle_tool_calls().await;
        if let Some(b) = bridge {
            b.close().await;
        }
        self.worker.configure(|s| s.connection = None);
        outcome
    }

    async fn fail(&self, error: &CliError) {
        let message = if error.message.is_empty() {
            "parent failed"
        } else {
            &error.message
        };
        // Mirror the native worker: abort the cascade, then clear the pending map.
        drop(self.stop_gate());
        self.abort.cancel();
        self.host.cancel_all(message);
        let snap = self.worker.snapshot();
        let stopped = snap.aborted
            && snap.abort_reason.is_none()
            && snap.run_error.is_none()
            && !snap.budget_exceeded;
        let status = if stopped { "stopped" } else { "failed" };
        self.state().status = status;
        if self.worker.mark_terminal() {
            self.emit("status_change", json!({ "status": status }));
            if stopped {
                self.emit(
                    "complete",
                    json!({ "result": "Agent stopped", "stopped": true }),
                );
            } else {
                self.emit("error", json!({ "error": error.message }));
            }
        }
        let duration =
            u64::try_from(self.setup.created_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        if !stopped
            && let Err(e) = self
                .host
                .audit(false, json!({ "error": error.message, "iteration": snap.iteration, "model": self.model, "role": self.role }))
                .await
        {
            tracing::warn!(agent = %self.agent_id, error = %e, "Failed to audit CLI failure");
        }
        let mut patch = json!({ "status": status, "pendingGuidanceCount": self.pending_guidance_count(),
            "iterations": snap.iteration, "durationMs": duration, "totalTokens": snap.total_tokens,
            "billableTokens": snap.billable_tokens });
        if !stopped {
            patch["error"] = json!(error.message);
        }
        if let Err(e) = self.host.update_status(patch).await {
            tracing::error!(agent = %self.agent_id, error = %e, "Failed to persist CLI terminal status");
        }
    }

    #[allow(clippy::too_many_lines)] // runInternal, in order
    async fn run_body(&self, user_message: Option<String>) -> Result<String, CliError> {
        let not_started = || CliError::plain("Agent was aborted before starting");
        if self.aborted() {
            return Err(not_started());
        }
        self.worker.update_turn(|t| t.turn_start = t.messages.len());
        if let Some(content) = user_message {
            self.push("user", content.clone());
            // Only the root persists, and never in a room (the member's post is the row).
            if self.root && !self.worker.room() {
                let cursor = self
                    .host
                    .persist_user_message(content)
                    .await
                    .map_err(CliError::plain)?;
                self.worker.update_turn(|t| t.user_cursor = cursor);
            }
        }
        if self.aborted() {
            return Err(not_started());
        }
        {
            let mut st = self.state();
            st.run_started = Some(tokio::time::Instant::now());
            st.in_run = true;
            st.status = "running";
        }
        self.emit("status_change", json!({ "status": "running" }));

        let session = self.host.session_access().await.map_err(CliError::plain)?;
        if self.aborted() {
            return Err(CliError::plain("Agent was aborted before bridge startup"));
        }
        let Some(session) = session else {
            return Err(CliError::plain("CLI session ownership mismatch"));
        };
        // A child takes the generation once per run: its retries and merge
        // turns reuse it, and a /clear mid-run rejects its save.
        if !self.root {
            let generation = session_generation(&session);
            self.worker.update_turn(|t| t.generation = generation);
        }
        self.state().plan_mode = session.get("planMode") == Some(&Value::Bool(true));
        self.worker
            .register_tools(self.host.run_tools(&self.worker.tools()));
        let bridge = self
            .host
            .start_bridge(self.bridge_options())
            .await
            .map_err(|e| CliError::plain(e.to_string()))?;
        self.state().bridge = Some(bridge.clone());
        if self.aborted() {
            return Err(CliError::plain("Agent was aborted during bridge startup"));
        }
        // The bridge's name for the vendor is as stable as the conversation it serves.
        let resume_key = self.worker.resume_key();
        let conversation = if self.root {
            self.session_id.clone()
        } else if let Some(k) = resume_key.filter(|k| !k.is_empty()) {
            format!("{}::{k}", self.session_id)
        } else {
            self.agent_id.clone()
        };
        let plan_mode = self.state().plan_mode;
        let max = self.worker.snapshot().max_iterations;
        let names = bridge.tool_names();
        self.worker.configure(|s| {
            s.connection = Some(CliConnection {
                url: bridge.url(),
                key: bridge.key(),
                conversation_id: Some(conversation),
                plan_mode,
                max_iterations: Some(f64::from(max)),
                ..CliConnection::default()
            });
            s.bridge_tool_names = names;
        });

        let system = self.worker.snapshot_system();
        if !system
            .iter()
            .any(|m| m.contains(UNTRUSTED_CONTENT_GUIDANCE))
        {
            self.add_system_message(UNTRUSTED_CONTENT_GUIDANCE.into());
        }
        if !self
            .worker
            .snapshot_system()
            .iter()
            .any(|m| m.contains(VAULT_USAGE_GUIDANCE))
        {
            self.add_system_message(VAULT_USAGE_GUIDANCE.into());
        }
        let tools = self.worker.tools();
        let has = |n: &str| tools.iter().any(|t| t.name == n);
        // request_user_approval is a root tool; a child's approvals reach the user anyway.
        let decision = if has("request_user_approval") {
            "Use request_user_approval when a user decision is required"
        } else {
            "Tool calls that need approval are put to the user automatically; any other decision you need from the user, state it in your final answer"
        };
        let helper: Vec<String> = self.setup.bridge_helper.iter().map(|v| quote(v)).collect();
        let helper = helper.join(" ");
        let codemode = if has(CODEMODE_TOOL_NAME) {
            "Ordinary Octipus tool schemas are intentionally omitted from your initial tool list. Use codemode for single calls as well as batches: searchTools(query) finds tools, describeTool(name) gives their signatures, and tools.<name>(args) calls them. Only print the results you need. Coordination tools remain directly available. MCP servers listed as (codemode) are reached only from codemode scripts.\n"
        } else {
            ""
        };
        self.add_system_message(format!("You are connected to your Octipus run through the octipus MCP server. Its tools are your actual registered Octipus tools, including skills, plans and delegation when allowed. Use these tools for Octipus work.
Communication: work quietly. Public intermediate text from the root agent is shown in the user's chat. Write only when there is a meaningful finding, blocker or change of direction; skip routine narration, heartbeats and tool-by-tool summaries. Do not repeat the same update in text and send_status_update. {decision}, and give a concise final answer when finished.
Tool selection: use available dedicated tools before shell equivalents. For reading, searching and editing files, use your CLI's native file tools or the corresponding Octipus tools; do not substitute shell commands or Python scripts when a suitable tool is available. Use the shell for builds, tests, git and system commands that need it. Explicit user instructions take precedence.
Public unauthenticated curl GET/HEAD reads and package installation (including pip inside test containers) may run directly. For other external service or MCP access, use list_tools and describe_tool to find a suitable registered integration, then call_discovered_tool with its name and arguments. Do not create or reuse curl, Python or other shell clients when a suitable integration tool is available. Tools omitted from the initial tool list may still be discoverable. If no suitable tool exists or it is technically unavailable, use an allowed fallback and briefly state the reason; a permission denial is not technical unavailability.
Use TMPDIR/TEMP or the language runtime temporary-directory API for disposable test data. Host commands and CLI invocations receive private scratch directories, cleaned after their processes exit; sandbox temporary storage is also isolated. Put reusable virtual environments, cross-command files and deliverables inside the project/workspace. Hardcoded host /tmp paths may be unavailable in a sandbox; do not escalate permissions just to inspect them.
Call get_cli_run_context before working and before the final answer. Every Octipus tool response also includes fresh plan feedback and queued user guidance. Respect permissions and do not bypass a refused Octipus tool through vendor tools.
Use native MCP calls when supported. Only if your CLI lacks MCP support or loading this MCP server actually fails, use its terminal tool to run the bridge helper: {helper} tools; or {helper} call <tool-name> '<JSON arguments>'. Quote arguments safely. Credentials are supplied by the parent environment; never print them.
Use list_tools and describe_tool to discover authorized Octipus tools, then call_discovered_tool with their name and arguments. mcp_list_tools discovers external MCP servers; an empty external-server list does not mean the parent Octipus MCP connection is unavailable. For failed or already-collected child execution history use get_agent_activity.
{codemode}Delegate only through Octipus spawn_child and collect_children. Your CLI's native subagents are disabled: they live inside this CLI process, and background work is lost when the process exits."));
        let index = self.skill_index().await;
        if !index.is_empty() {
            self.add_system_message(index);
        }
        for section in self.host.plugin_sections(&self.role).await {
            self.add_system_message(section);
        }
        let context = self.control_context().await.map_err(CliError::plain)?;
        self.push("user", format!("{RUN_CONTEXT}{context}"));
        let mut result = self.execute().await?;

        let buffered = self.buffered();
        self.check_late_feedback().await;
        if !self.aborted() && self.host.detached_count() > 0 {
            result = self.settle_detached(result, buffered).await?;
        }
        // A plain CLI has no mid-turn input: guidance after its last bridge
        // call gets a bounded follow-up instead of being lost.
        let mut followups = 0;
        loop {
            let snap = self.worker.snapshot();
            if snap.aborted
                || self.pending_guidance_count() == 0
                || buffered
                || followups >= 2
                || snap.iteration >= snap.max_iterations
                || self.host.withheld().await.is_some()
            {
                break;
            }
            followups += 1;
            self.push("assistant", result.clone());
            let context = match self.control_context().await {
                Ok(context) => context,
                Err(_) if self.host.withheld().await.is_some() => break,
                Err(e) => return Err(CliError::plain(e)),
            };
            self.push("user", format!("New guidance: {context}\nReconcile this guidance with completed effects. Apply only outstanding instructions or report their blocker; do not repeat completed actions."));
            result = self.execute().await?;
            if !self.aborted() {
                // A finished subprocess is not evidence Codex handled its guidance.
                self.emit(
                    "thought",
                    json!({ "type": "steering_followup_completed", "pending": self.pending_guidance_count() }),
                );
            }
            if !self.aborted() && self.host.detached_count() > 0 {
                result = self.settle_detached(result, buffered).await?;
            }
            self.check_late_feedback().await;
        }
        // Closed first: the watcher cannot hand the CLI more in the meantime.
        self.worker.close_steering();
        if !self.aborted() {
            self.give_back_unshown();
        }
        let pending = self.pending_guidance_count();
        if !self.aborted() && pending > 0 {
            let snap = self.worker.snapshot();
            let reason = if buffered {
                "this CLI reports only at completion"
            } else if snap.iteration >= snap.max_iterations {
                "the turn budget is exhausted"
            } else if self.host.withheld().await.is_some() {
                "the conversation is protected now and stays on local models"
            } else {
                "the follow-up limit was reached"
            };
            self.emit(
                "thought",
                json!({ "type": "guidance_pending", "count": pending, "reason": reason }),
            );
            let (s, verb) = if pending == 1 {
                ("", "remains")
            } else {
                ("s", "remain")
            };
            result = format!(
                "{result}\n\n[Octipus] {pending} guidance/feedback item{s} {verb} unhandled at the end of this turn because {reason}. Send another message to continue with it."
            );
            self.state().steers_noted = true;
        }

        if self.aborted() {
            return Err(self.aborted_error());
        }
        let open = self.state().questions.first().cloned();
        if let Some((awaited, _)) = open {
            return Err(CliError::plain(approval_wait_reason(
                APPROVAL_UNFINISHED_REASON,
                Some(&awaited),
            )));
        }

        if self.root {
            let repair = if self.setup.inline_ui_offered {
                self.host
                    .inline_ui_repair(result.clone())
                    .await
                    .map_err(CliError::plain)?
            } else {
                None
            };
            let snap = self.worker.snapshot();
            if let Some(repair) = repair
                && snap.iteration < snap.max_iterations
            {
                self.push("assistant", result);
                self.push("user", repair);
                result = self.execute().await?;
                if self.aborted() {
                    return Err(self.aborted_error());
                }
            }
            result = self
                .host
                .store_inline_ui(result)
                .await
                .map_err(CliError::plain)?;
        }

        self.state().status = "completed";
        self.emit("status_change", json!({ "status": "completed" }));
        self.emit("complete", json!({ "result": result }));
        self.worker.mark_terminal();
        let snap = self.worker.snapshot();
        let duration =
            u64::try_from(self.setup.created_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        if let Err(e) = self
            .host
            .audit(true, json!({ "durationMs": duration, "iterations": snap.iteration, "model": self.model, "role": self.role }))
            .await
        {
            tracing::warn!(agent = %self.agent_id, error = %e, "Failed to audit CLI completion");
        }
        if let Err(e) = self
            .host
            .update_status(json!({ "status": "completed", "pendingGuidanceCount": self.pending_guidance_count(),
                "iterations": snap.iteration, "totalTokens": snap.total_tokens, "billableTokens": snap.billable_tokens,
                "durationMs": duration }))
            .await
        {
            tracing::error!(agent = %self.agent_id, error = %e, "Failed to persist agent completion");
        }
        if let Err(e) = self
            .host
            .record_completion(
                json!({ "agentId": self.agent_id, "sessionId": self.session_id,
                "userId": self.setup.user_id, "workspaceId": self.setup.workspace_id,
                "swarmNodeId": self.agent_id, "role": self.role, "root": self.root,
                "topic": self.setup.topic, "output": result }),
            )
            .await
        {
            tracing::warn!(agent = %self.agent_id, error = %e, "Failed to record agent completion");
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::args::McpLaunch;
    use super::super::run::PermissionFn;
    use super::super::worker::{ContextRow, Cursor, QuotaStatus, ResolvedSettings};
    use super::*;

    type Answer<'a, T> = BoxFuture<'a, Result<T, String>>;

    /// A host and bridge that only record; the run is never started. The
    /// third list: the steers given back (all but id `keep`).
    #[derive(Default)]
    struct Quiet(
        Mutex<Vec<bool>>,
        Mutex<Vec<String>>,
        Mutex<Vec<(String, String)>>,
        /// Steers reported as handed to the CLI (S4 step 4).
        Mutex<Vec<String>>,
        /// Steers the root holds back for a Stop & send.
        Mutex<Vec<String>>,
    );

    impl RunBridge for Arc<Quiet> {
        fn url(&self) -> String {
            String::new()
        }
        fn key(&self) -> String {
            String::new()
        }
        fn tool_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn set_approval_waiting(&self, waiting: bool) {
            self.0.lock().unwrap().push(waiting);
        }
        fn end_approval_wait(&self, reason: &str) -> bool {
            self.1.lock().unwrap().push(reason.to_owned());
            true
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    impl WorkerHost for Quiet {
        fn hand_steers(&self, ids: &[String]) -> Vec<String> {
            let held = self.4.lock().unwrap().clone();
            let (out, handed): (Vec<String>, Vec<String>) =
                ids.iter().cloned().partition(|id| held.contains(id));
            self.3.lock().unwrap().extend(handed);
            out
        }
        fn cli_settings(&self) -> Answer<'_, ResolvedSettings> {
            unreachable!()
        }
        fn quota_status(&self, _: &str) -> Answer<'_, QuotaStatus> {
            unreachable!()
        }
        fn mark_exhausted(&self, _: &str, _: Option<String>) -> Answer<'_, ()> {
            unreachable!()
        }
        fn session_context(&self, _: &str) -> Answer<'_, Option<Value>> {
            unreachable!()
        }
        fn set_cli_session(&self, _: &str, _: &str, _: Option<Value>) -> Answer<'_, ()> {
            unreachable!()
        }
        fn context_messages(
            &self,
            _: &str,
            _: Option<&str>,
            _: &Cursor,
            _: &str,
        ) -> Answer<'_, Vec<ContextRow>> {
            unreachable!()
        }
        fn merge_agent_metadata(&self, _: &str, _: Value) -> Answer<'_, ()> {
            unreachable!()
        }
        fn record_usage(&self, _: Value, _: bool) -> BoxFuture<'_, ()> {
            unreachable!()
        }
        fn redact(&self, _: String, _: Option<String>) -> Answer<'_, (String, Option<String>)> {
            unreachable!()
        }
        fn runtime_env(
            &self,
            _: Vec<(String, String)>,
            _: bool,
        ) -> Answer<'_, (Vec<(String, String)>, Vec<String>)> {
            unreachable!()
        }
        fn permission(&self) -> Option<PermissionFn> {
            None
        }
        fn commentary(&self, _: String, _: String) -> BoxFuture<'_, ()> {
            unreachable!()
        }
        fn emit(&self, _: &str, _: Value) {}
    }

    impl RunHost for Quiet {
        fn give_back_steer(&self, id: &str, content: &str) -> bool {
            if id == "keep" {
                return false;
            }
            self.2
                .lock()
                .unwrap()
                .push((id.to_owned(), content.to_owned()));
            true
        }
        fn session_access(&self) -> Answer<'_, Option<Value>> {
            unreachable!()
        }
        fn history(&self) -> Answer<'_, HistoryLoad> {
            unreachable!()
        }
        fn persist_user_message(&self, _: String) -> Answer<'_, Option<Cursor>> {
            unreachable!()
        }
        fn execute_tool(
            &self,
            _: String,
            _: String,
            _: Map<String, Value>,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<ToolOutcome, ToolFault>> {
            unreachable!()
        }
        fn skill_index(&self, _: &str, _: Option<&str>) -> Answer<'_, String> {
            unreachable!()
        }
        fn work_plan(&self) -> Answer<'_, Value> {
            Box::pin(async { Ok(Value::Null) })
        }
        fn permission_run(&self) -> Answer<'_, Option<PermissionRun>> {
            Box::pin(async { Ok(None) })
        }
        fn detached_count(&self) -> usize {
            0
        }
        fn detached_list(&self) -> Vec<PendingDetached> {
            Vec::new()
        }
        fn take_notices(&self) -> Vec<String> {
            Vec::new()
        }
        fn auto_collect_timeout(&self) -> Duration {
            Duration::ZERO
        }
        fn collect_all(&self, _: Duration) -> BoxFuture<'_, Vec<ChildResult>> {
            unreachable!()
        }
        fn cancel_all(&self, _: &str) {}
        fn redeliver_last(&self) -> usize {
            0
        }
        fn interrupt_waits(&self) {}
        fn mark_collected(&self, _: String) -> Answer<'_, ()> {
            unreachable!()
        }
        fn inline_ui_repair(&self, _: String) -> Answer<'_, Option<String>> {
            unreachable!()
        }
        fn store_inline_ui(&self, _: String) -> Answer<'_, String> {
            unreachable!()
        }
        fn audit(&self, _: bool, _: Value) -> Answer<'_, ()> {
            unreachable!()
        }
        fn update_status(&self, _: Value) -> Answer<'_, ()> {
            unreachable!()
        }
        fn record_completion(&self, _: Value) -> Answer<'_, ()> {
            unreachable!()
        }
    }

    /// A run in progress, on the test's own clock.
    fn running(quiet: &Arc<Quiet>) -> Arc<CliAgentRun> {
        running_on(quiet, "claude-code-sonnet")
    }

    fn running_on(quiet: &Arc<Quiet>, model: &str) -> Arc<CliAgentRun> {
        let worker = WorkerSetup {
            agent_id: "a1".into(),
            session_id: "s1".into(),
            model: model.into(),
            role: "general".into(),
            root: true,
            resume_key: None,
            room: false,
            space: None,
            interrupt_ack: Duration::ZERO,
            max_iterations: 1,
            max_token_budget: 0,
            timeout_ms: 0,
            context_window_size: 0,
            workspace_cwd: "/".into(),
            borrowed_project: false,
            worktree_cwd: None,
            images: Vec::new(),
            connection: None,
            prompt_dumps: false,
            shell_guard: false,
            mcp: McpLaunch {
                command: String::new(),
                args: Vec::new(),
            },
            shell_guard_hook: None,
            bridge_tool_names: Vec::new(),
            tmp_dir: "/".into(),
            home: "/".into(),
            workspace_root: "/".into(),
            process_env: Vec::new(),
        };
        let setup = RunSetup {
            user_id: "u".into(),
            workspace_id: None,
            topic: "general".into(),
            attended: true,
            host_services: false,
            inline_ui_offered: false,
            pipeline: false,
            bridge_helper: Vec::new(),
            approval_timeout: Duration::from_mins(5),
            created_at: Instant::now(),
        };
        let run = CliAgentRun::new(worker, setup, quiet.clone(), Vec::new());
        {
            let mut st = run.state();
            st.run_started = Some(tokio::time::Instant::now());
            st.in_run = true;
            st.bridge = Some(Arc::new(quiet.clone()));
        }
        run
    }

    /// Two questions at once: the clock stands still until both are
    /// answered, the bridged call's own clock only for its own question, and
    /// each question has five minutes from when it was asked. Virtual time.
    #[tokio::test(start_paused = true)]
    async fn overlapping_questions_each_have_their_own_clock() {
        let minutes = |n: u64| tokio::time::sleep(Duration::from_mins(n));
        let quiet = Arc::new(Quiet::default());
        let run = running(&quiet);
        minutes(1).await;
        run.approval_wait_changed(true, "shell", true);
        minutes(4).await;
        run.approval_wait_changed(true, "Bash", false);
        // Approved, so its call runs on: five minutes after the first
        // question nothing ends.
        run.approval_wait_changed(false, "shell", true);
        assert_eq!(*quiet.0.lock().unwrap(), [true, false]);
        minutes(3).await;
        assert_eq!(run.worker.snapshot().run_error, None);
        assert_eq!(run.elapsed(), Duration::from_mins(1));
        run.approval_wait_changed(false, "Bash", false);
        minutes(10).await;
        assert_eq!(run.worker.snapshot().run_error, None);
        assert_eq!(run.elapsed(), Duration::from_mins(11));

        // The second one is never answered: it has its own five minutes, also
        // when the first was answered in the last one.
        run.approval_wait_changed(true, "shell-2", true);
        minutes(4).await;
        run.approval_wait_changed(true, "shell-3", true);
        run.approval_wait_changed(false, "shell-2", true);
        assert_eq!(quiet.0.lock().unwrap().last(), Some(&true));
        minutes(4).await;
        assert_eq!(run.worker.snapshot().run_error, None);
        minutes(2).await;
        let error = approval_wait_reason(APPROVAL_TIMEOUT_REASON, Some("shell-3"));
        assert_eq!(run.worker.snapshot().run_error, Some(error.clone()));
        assert_eq!(*quiet.1.lock().unwrap(), [error]);
    }

    /// Guidance Codex is shown outside its live input is tracked by id until
    /// it is acknowledged; an unknown id is refused and changes nothing.
    /// Node recorded this over `codex exec` (`codex-guidance-ack`); over the
    /// app-server a message normally goes into the running turn instead.
    #[tokio::test]
    async fn codex_acknowledges_guidance_from_its_context_by_id() {
        let quiet = Arc::new(Quiet::default());
        let run = running_on(&quiet, "cli/codex");
        assert!(run.worker.steer(steer("Use the v2 API.", Some("1"))));
        let context = |text: &str| -> Value {
            let body = text.find('{').map_or(text, |at| &text[at..]);
            serde_json::from_str(body).unwrap()
        };
        let read = context(&run.run_context_tool(&Map::new()).await.unwrap());
        assert_eq!(read["guidance"], json!(["Use the v2 API."]));
        let id = read["guidanceItems"][0]["id"].clone();
        assert!(id.is_string(), "{read}");
        assert_eq!(run.pending_guidance_count(), 1);

        let unknown = Map::from_iter([("acknowledgeGuidanceIds".into(), json!(["nope"]))]);
        let refused = run.run_context_tool(&unknown).await.unwrap_err();
        assert!(
            refused.starts_with("Unknown guidance acknowledgement"),
            "{refused}"
        );
        assert_eq!(run.pending_guidance_count(), 1);

        let known = Map::from_iter([("acknowledgeGuidanceIds".into(), json!([id]))]);
        let after = context(&run.run_context_tool(&known).await.unwrap());
        assert_eq!(after["guidanceItems"], json!([]));
        assert_eq!(run.pending_guidance_count(), 0);
    }

    fn steer(content: &str, id: Option<&str>) -> Message {
        Message {
            role: "user".into(),
            content: content.into(),
            id: id.map(str::to_owned),
            images: Vec::new(),
        }
    }

    /// Only the person's steers the CLI never saw go back; plan feedback,
    /// what it was shown and what the host refuses stay noted (S8).
    #[tokio::test]
    async fn only_unshown_steers_go_back_to_the_root() {
        let quiet = Arc::new(Quiet::default());
        let run = running(&quiet);
        assert!(run.worker.steer(steer("seen", Some("1"))));
        // A context read shows it to the CLI (and takes it from the queue).
        assert_eq!(run.worker.present_guidance().0.len(), 1);
        // Its root hears that the CLI has it: no Stop & send takes it back.
        assert_eq!(*quiet.3.lock().unwrap(), ["1".to_owned()]);
        assert!(run.worker.steer(steer("unseen", Some("2"))));
        assert!(run.worker.steer(steer("refused", Some("keep"))));
        run.worker
            .queue_guidance(Message::user("New plan feedback arrived."));
        assert_eq!(run.pending_guidance_count(), 3);
        run.give_back_unshown();
        assert_eq!(
            *quiet.2.lock().unwrap(),
            [("2".to_owned(), "unseen".to_owned())]
        );
        assert_eq!(quiet.3.lock().unwrap().len(), 1);
        let left: Vec<String> = run
            .worker
            .snapshot()
            .steering_queue
            .into_iter()
            .map(|m| m.content)
            .collect();
        assert_eq!(left, ["refused", "New plan feedback arrived."]);
        // Nothing unshown is left to give back.
        run.give_back_unshown();
        assert_eq!(quiet.2.lock().unwrap().len(), 1);
    }

    /// A steer the root holds for a Stop & send never reaches the CLI and
    /// leaves the worker; the rest does, known as handed first (S4 step 4).
    #[tokio::test]
    async fn a_held_steer_stays_with_the_worker() {
        let quiet = Arc::new(Quiet::default());
        quiet.4.lock().unwrap().push("1".into());
        let run = running(&quiet);
        assert!(run.worker.steer(steer("held", Some("1"))));
        assert!(run.worker.steer(steer("read", Some("2"))));
        let shown: Vec<String> = run
            .worker
            .present_guidance()
            .0
            .into_iter()
            .map(|m| m.content)
            .collect();
        assert_eq!(shown, ["read"]);
        assert_eq!(*quiet.3.lock().unwrap(), ["2".to_owned()]);
        let left: Vec<String> = run
            .worker
            .snapshot()
            .steering_queue
            .into_iter()
            .map(|m| m.content)
            .collect();
        // The root has it back: nothing waits here the CLI may not have.
        assert!(left.is_empty());
        assert_eq!(run.pending_guidance_count(), 0);
    }

    #[test]
    fn approval_reason_names_the_request() {
        assert_eq!(
            approval_wait_reason(APPROVAL_TIMEOUT_REASON, Some("abc")),
            format!("{APPROVAL_TIMEOUT_REASON} [approval-request:abc]")
        );
        assert_eq!(approval_wait_reason("x", None), "x");
    }

    #[test]
    fn work_plan_context_keeps_pending_feedback_whole() {
        assert_eq!(
            format_work_plan_context(&json!({ "revision": 0, "current": null })),
            None
        );
        let text = format_work_plan_context(&json!({ "revision": 3, "current": { "id": "p", "kind": "proposal",
            "title": "T", "steps": [{ "id": "s1", "title": "Do", "status": "pending", "evidence": "x" }],
            "feedback": [{ "id": "f1", "status": "pending", "text": "hi" }, { "id": "f2", "status": "applied", "text": "old" }] } }))
        .unwrap();
        assert!(text.starts_with("Visible work plan (revision 3)."));
        assert!(text.contains("This is a proposal:"));
        assert!(text.ends_with(r#"{"id":"p","revision":3,"kind":"proposal","detailsStored":false,"title":"T","steps":[{"id":"s1","title":"Do","status":"pending"}],"feedback":[{"id":"f1","status":"pending","text":"hi"},{"id":"f2","status":"applied"}],"pendingFeedbackCount":1}"#));
    }
}
