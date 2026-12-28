//! The root turn runner and its gateway bridge.
//!
//! [`RootTurnRunner::run`] is the execution half of Node's root turn
//! (`src/core/agent/root-runner.ts`, from registering the root agent to its
//! terminal bookkeeping): the root agent is registered with the
//! [`AgentManager`], the turn publishes `swarm.node_spawned`, `worker_spawned`,
//! runs the agent loop, then `worker_completed` and `swarm.node_completed`,
//! and answers success, a stop or a failure the way Node does.
//!
//! The bridge maps turn events and agent events onto gateway events as
//! `src/core/gateway/event-bridge.ts` does ([`turn_event_to_gateway`],
//! [`agent_event_to_gateway`], [`bridge_agent_events`]).
//!
//! [`RootTurnRunner::run_with`] adds what `runRootAgent` does around that:
//! the spawn admission (quota, spend budget), the root `swarm_nodes` row and
//! its terminal update, the empty-answer fallback to the last status message,
//! `humanizeProviderError` on failure texts, and a steering handle per running
//! root (the `chat.send` / `chat.steer` target). The message-level work of
//! `AgentService.handleMessage` is [`crate::service`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde_json::{Map, Value, json};

use sqlx::PgPool;

use crate::agent_manager::{
    AgentContext, AgentEvent, AgentEventKind, AgentHandle, AgentManager, AgentStatus,
    ConcurrencyLimitError, SpawnAdmission, SpawnOptions, SpawnRefused,
};
use crate::hub::{Hub, NewEvent};
use crate::model::ChatModel;
use crate::persistence::{create_root_node, finish_root_node};
use crate::runner::{Agent, AgentError};
use crate::steering::Steering;
use crate::swarm::{NodeBudget, PgSwarmStore};
use crate::text::JsRegex;

/// What the root runner tells its listeners (`TurnEvent.type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEventKind {
    ChatResponse,
    StatusUpdate,
    ApprovalRequired,
    ApprovalResolved,
    WorkerSpawned,
    WorkerCompleted,
    PipelineEvent,
}

/// A root-agent event (`TurnEvent`).
#[derive(Debug, Clone, PartialEq)]
pub struct TurnEvent {
    pub kind: TurnEventKind,
    pub session_id: String,
    pub user_id: String,
    pub data: Value,
}

/// `mapTurnEventType` + `turnEventToGateway`.
#[must_use]
pub fn turn_event_to_gateway(event: &TurnEvent) -> NewEvent {
    let kind = match event.kind {
        TurnEventKind::ChatResponse => "chat.response",
        TurnEventKind::StatusUpdate => "rootAgent.status",
        TurnEventKind::ApprovalRequired => "agent.approval_required",
        TurnEventKind::ApprovalResolved => "approval.resolved",
        TurnEventKind::WorkerSpawned => "agent.spawned",
        TurnEventKind::WorkerCompleted => "agent.completed",
        TurnEventKind::PipelineEvent => "pipeline.event",
    };
    let payload = if event.kind == TurnEventKind::ChatResponse {
        json!({ "response": event.data })
    } else {
        event.data.clone()
    };
    NewEvent::new(
        kind,
        "root",
        Some(&event.user_id),
        Some(&event.session_id),
        payload,
    )
}

/// The agent-manager half of `bridgeEventsToGateway`: what an agent event
/// becomes on the gateway, for the agent's owner and session. Reasoning
/// `thought`s stay internal; only streamed text, iteration ticks and
/// blocked-progress notes go out.
#[must_use]
pub fn agent_event_to_gateway(event: &AgentEvent, ctx: &AgentContext) -> Option<NewEvent> {
    let source = format!("agent:{}", event.agent_id);
    let user = Some(ctx.user_id.as_str());
    let session = Some(ctx.session_id.as_str());
    let data = &event.data;
    if event.kind == AgentEventKind::Thought {
        let sub = data.get("type").and_then(Value::as_str);
        if sub == Some("text_delta")
            && let Some(delta) = data.get("delta").and_then(Value::as_str)
        {
            let mut payload = json!({
                "agentId": event.agent_id,
                "delta": delta,
                "iteration": data.get("iteration").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
            });
            if ctx.spoken {
                payload["spoken"] = json!(true);
            }
            return Some(NewEvent::new("chat.delta", source, user, session, payload));
        }
        if sub == Some("iteration_update")
            && let Some(iteration) = data.get("iteration").filter(|v| v.is_number())
        {
            let payload = json!({"agentId": event.agent_id, "iteration": iteration});
            return Some(NewEvent::new(
                "agent.iteration",
                source,
                user,
                session,
                payload,
            ));
        }
        if sub == Some("blocked_progress")
            && let Some(reason) = data.get("reason").and_then(Value::as_str)
        {
            let payload = json!({
                "agentId": event.agent_id,
                "reason": reason,
                "blockedForMs": data.get("blockedForMs").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
            });
            return Some(NewEvent::new(
                "agent.blocked",
                source,
                user,
                session,
                payload,
            ));
        }
        // A root's steering receipts (steering v2, S7): `submitted` names the
        // batch a CLI took, `read` says the model has it. Children's are not
        // the person's steers.
        if ctx.root
            && let Some(stage) = match sub {
                Some("steering_submitted") => Some("submitted"),
                Some("steering_delivered") => Some("read"),
                _ => None,
            }
        {
            let mut payload = json!({"agentId": event.agent_id, "stage": stage});
            for key in ["id", "count"] {
                if let Some(v) = data.get(key).filter(|v| v.is_string() || v.is_u64()) {
                    payload[key] = v.clone();
                }
            }
            return Some(NewEvent::new(
                "chat.steering",
                source,
                user,
                session,
                payload,
            ));
        }
        return None;
    }
    let kind = if event.kind == AgentEventKind::Action {
        "agent.action"
    } else {
        "agent.event"
    };
    let payload = match data {
        Value::Object(fields) => {
            let mut p = Map::new();
            p.insert("agentId".into(), json!(event.agent_id));
            p.insert("agentEvent".into(), json!(event.kind.as_str()));
            for (k, v) in fields {
                p.insert(k.clone(), v.clone());
            }
            Value::Object(p)
        }
        other => other.clone(),
    };
    Some(NewEvent::new(kind, source, user, session, payload))
}

/// Publish every agent event of `manager` on `hub` (an event of an agent
/// already removed has no owner and is dropped). Returns the subscription.
pub fn bridge_agent_events(manager: &AgentManager, hub: &Arc<Hub>) -> u64 {
    let hub = Arc::downgrade(hub);
    let agents = manager.downgrade();
    manager.on_event(Arc::new(move |event| {
        let Some(agents) = agents.upgrade() else {
            return;
        };
        let (Some(hub), Some(agent)) = (hub.upgrade(), agents.get(&event.agent_id)) else {
            tracing::debug!(agent_id = %event.agent_id, "agent event after agent removal — dropped");
            return;
        };
        if let Some(e) = agent_event_to_gateway(event, &agent.context()) {
            hub.publish_event(e);
        }
    }))
}

/// One root turn's input.
#[derive(Debug, Clone)]
pub struct RootTurn {
    pub session_id: String,
    pub user_id: String,
    pub workspace_id: Option<String>,
    pub message: String,
    /// The root agent's role (`general` unless an expert routes it).
    pub role: String,
    /// The model name the turn runs on (`swarm_nodes.model`).
    pub model: String,
    /// The root node's budget (`createRootBudget`).
    pub budget: NodeBudget,
    pub spoken: bool,
}

/// How a turn ended (`TurnOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Success,
    Failed,
    Cancelled,
}

impl TurnOutcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The root agent's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnResult {
    pub response: String,
    pub agent_id: String,
    pub outcome: TurnOutcome,
    /// A successful turn's messages between its user message and the
    /// answer: the tool calls and their results (`AgentWorker.run` saves
    /// them in the native conversation).
    pub transcript: Vec<octipus_models::Message>,
    /// The answering call's billable tokens (the session's token count).
    pub answer_tokens: u64,
    /// The person's steers the run never read, in the order they were sent
    /// (steering v2, S8): the turn's owner queues them again.
    pub unread: Vec<crate::steering::UnreadSteer>,
}

/// What `runRootAgent` adds to a turn beyond [`RootTurn`].
#[derive(Debug, Clone, Default)]
pub struct TurnExtras {
    /// `model_config.name` of the row (`agents.metadata.modelName`).
    pub model_name: Option<String>,
    /// [`SpawnOptions::model_from_workspace`].
    pub model_from_workspace: bool,
    /// The turn's run id (`agents.metadata.runId`).
    pub run_id: Option<String>,
    /// `agents.metadata.origin`.
    pub origin: Option<Value>,
    /// The last `send_status_update` text of the root agent
    /// (`metadata.lastStatusMessage`), written by that tool while the turn
    /// runs: the answer when the agent ends with an empty reply.
    pub last_status: Arc<Mutex<Option<String>>>,
    /// The turn's lane (`agents.topic`, the session's `currentTopic`);
    /// `general` when unset.
    pub topic: Option<String>,
    /// A read-only Companion briefing (`agents.metadata.companionBriefing`).
    pub companion_briefing: bool,
}

/// How the message starts when a local model could not anonymize what an
/// external one was to get. It names the model and what to do.
pub const NOT_ANONYMIZED: &str =
    "This conversation holds confidential content, which the local model";

/// `humanizeProviderError` (`src/core/errors/humanize.ts`): a provider
/// failure as the user reads it.
#[must_use]
pub fn humanize_provider_error(raw: &str) -> String {
    use std::sync::LazyLock;
    static MALFORMED: LazyLock<JsRegex> =
        LazyLock::new(|| JsRegex::new(r"Value looks like object|find closing '\}' symbol", ""));
    // Before the others: these texts quote the model, whose words may read like
    // any of them. In this order: llama-server for a call in the history,
    // octipus-models, llama-server for the model's output, Ollama's parsers of
    // JSON and of XML calls.
    static BROKEN_ARGUMENTS: LazyLock<JsRegex> = LazyLock::new(|| {
        JsRegex::new(
            "Failed to parse tool call arguments as JSON|Malformed tool call JSON from |\
             The model produced output that does not match the expected |\
             failed to parse JSON: |XML syntax error on line \\d+: ",
            "",
        )
    });
    static MISSING: LazyLock<JsRegex> =
        LazyLock::new(|| JsRegex::new(r#"404 model ["']([^"']+)["'] not found"#, ""));
    static UNREACHABLE: LazyLock<JsRegex> = LazyLock::new(|| {
        JsRegex::new(
            "ECONNREFUSED|Cannot connect to host|ENOTFOUND|getaddrinfo",
            "",
        )
    });
    static RATE: LazyLock<JsRegex> = LazyLock::new(|| JsRegex::new("rate.?limit|429", "i"));
    static CONTEXT: LazyLock<JsRegex> =
        LazyLock::new(|| JsRegex::new("context.?length|context window|maximum context", "i"));
    let msg = crate::text::js_trim(raw);
    if msg.is_empty() {
        return "unknown error".into();
    }
    // It quotes the local model's failure, which would read as the chat model's.
    if msg.contains(NOT_ANONYMIZED) {
        return msg.to_owned();
    }
    if MALFORMED.test(msg) {
        return "The model produced malformed tool-call output (Ollama could not parse the response). This usually means the active model is too small for the requested task — try a larger model or simplify the prompt.".into();
    }
    if BROKEN_ARGUMENTS.test(msg) {
        return "The model produced malformed tool-call output (the call could not be read). This usually means the active model is too small for the requested task — try a larger model or simplify the prompt.".into();
    }
    if let Some(model) = MISSING.group(msg, 1) {
        return format!(
            "Model \"{model}\" is not available on the configured provider. Pull or assign it before retrying."
        );
    }
    if UNREACHABLE.test(msg) {
        return "The model provider is unreachable. Check that the upstream service (Ollama, LiteLLM, API endpoint) is running and the URL is correct.".into();
    }
    if RATE.test(msg) {
        return "The model provider is rate-limiting requests. Wait a moment and try again, or switch to a different provider.".into();
    }
    if CONTEXT.test(msg) {
        return "The conversation has grown larger than the model can handle. Compaction will run on the next turn — please retry.".into();
    }
    msg.to_owned()
}

/// What a stopped turn answers.
pub const STOPPED_RESPONSE: &str =
    "Task was stopped. Would you like to adjust the request or start something new?";

/// Stops a root agent whose turn future was dropped before it finished.
pub(crate) struct StopOnDrop(pub(crate) Arc<AgentHandle>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if !self.0.status().is_terminal() {
            self.0.stop("system_stop");
        }
    }
}

/// Runs root turns on a hub and a registry.
#[derive(Clone)]
pub struct RootTurnRunner {
    pub hub: Arc<Hub>,
    pub manager: AgentManager,
    /// The quota and spend checks before the root spawns; none: the global
    /// cap only.
    admission: Option<Arc<dyn SpawnAdmission>>,
    /// Where the root `swarm_nodes` row goes; none: not persisted.
    pool: Option<PgPool>,
    /// The steering queue of every running root, by agent id.
    steering: Arc<Mutex<HashMap<String, Steering>>>,
}

impl std::fmt::Debug for RootTurnRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootTurnRunner")
            .field("admission", &self.admission.is_some())
            .field("pool", &self.pool.is_some())
            .finish_non_exhaustive()
    }
}

/// Removes a root's steering entry when its turn ends, however it ends.
struct Unsteer(Arc<Mutex<HashMap<String, Steering>>>, String);

impl Drop for Unsteer {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.1);
    }
}

/// `message.slice(0, n)` in UTF-16 units, never splitting a character.
fn utf16_prefix(s: &str, n: usize) -> String {
    let mut units = 0;
    s.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= n
        })
        .collect()
}

fn millis(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `parentNode.budget` as Node publishes it.
fn budget_json(b: &NodeBudget, started_at_ms: i64) -> Value {
    json!({
        "tokens": {"cap": b.tokens_cap, "used": b.tokens_used},
        "wallClockMs": {"cap": millis(b.wall_cap), "startedAt": started_at_ms},
        "fanOut": {"cap": b.fan_out_cap, "used": b.fan_out_used},
        "depth": b.depth,
    })
}

impl RootTurnRunner {
    #[must_use]
    pub fn new(hub: Arc<Hub>, manager: AgentManager) -> Self {
        Self {
            hub,
            manager,
            admission: None,
            pool: None,
            steering: Arc::default(),
        }
    }

    /// Check quotas and spend budgets before every root spawn.
    #[must_use]
    pub fn with_admission(mut self, admission: Arc<dyn SpawnAdmission>) -> Self {
        self.admission = Some(admission);
        self
    }

    /// Persist the root `swarm_nodes` row of every turn.
    #[must_use]
    pub fn with_pool(mut self, pool: PgPool) -> Self {
        self.pool = Some(pool);
        self
    }

    /// The steering queue of the running root agent `agent_id`, while its
    /// turn runs.
    #[must_use]
    pub fn steering(&self, agent_id: &str) -> Option<Steering> {
        self.steering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(agent_id)
            .cloned()
    }

    fn emit(&self, kind: TurnEventKind, turn: &RootTurn, data: Value) {
        self.hub.publish_event(turn_event_to_gateway(&TurnEvent {
            kind,
            session_id: turn.session_id.clone(),
            user_id: turn.user_id.clone(),
            data,
        }));
    }

    fn swarm(&self, kind: &str, agent_id: &str, turn: &RootTurn, payload: Value) {
        self.hub.publish_event(NewEvent::new(
            kind,
            format!("swarm:{agent_id}"),
            Some(&turn.user_id),
            Some(&turn.session_id),
            payload,
        ));
    }

    /// Register the root agent and run `agent` (built without a handle) on
    /// `turn.message`. The registered agent is returned for steering and
    /// stopping only through [`AgentManager::get`].
    ///
    /// # Errors
    /// The global agent cap refused the root agent: nothing ran.
    pub async fn run<M: ChatModel>(
        &self,
        turn: &RootTurn,
        agent: Agent<M>,
    ) -> Result<TurnResult, ConcurrencyLimitError> {
        let handle = self
            .manager
            .spawn(Self::spawn_options(turn, &TurnExtras::default()))?;
        Ok(self
            .run_spawned(turn, agent, handle, &TurnExtras::default())
            .await)
    }

    /// [`Self::run`] as `runRootAgent` runs it: admitted (quota, spend
    /// budget), with the root `swarm_nodes` row when a pool is set, the
    /// empty-answer fallback to `extras.last_status`, and `extras` on the
    /// agent's metadata.
    ///
    /// # Errors
    /// The spawn was refused (cap, quota or spend budget): nothing ran.
    pub async fn run_with<M: ChatModel>(
        &self,
        turn: &RootTurn,
        agent: Agent<M>,
        extras: &TurnExtras,
    ) -> Result<TurnResult, SpawnRefused> {
        let handle = self.spawn_admitted(turn, extras).await?;
        Ok(self.run_spawned(turn, agent, handle, extras).await)
    }

    /// Register the root agent of `turn` (admitted when an admission is
    /// set), for a caller that needs its id before it runs.
    ///
    /// # Errors
    /// The spawn was refused (cap, quota or spend budget).
    pub async fn spawn_admitted(
        &self,
        turn: &RootTurn,
        extras: &TurnExtras,
    ) -> Result<Arc<AgentHandle>, SpawnRefused> {
        let opts = Self::spawn_options(turn, extras);
        match &self.admission {
            Some(admission) => self.manager.spawn_admitted(opts, admission.as_ref()).await,
            None => self.manager.spawn(opts).map_err(SpawnRefused::Concurrency),
        }
    }

    fn spawn_options(turn: &RootTurn, extras: &TurnExtras) -> SpawnOptions {
        SpawnOptions {
            session_id: turn.session_id.clone(),
            user_id: turn.user_id.clone(),
            workspace_id: turn.workspace_id.clone(),
            topic: extras.topic.clone().unwrap_or_else(|| "general".into()),
            model: turn.model.clone(),
            role: turn.role.clone(),
            root: true,
            spoken: turn.spoken,
            model_name: extras.model_name.clone(),
            model_from_workspace: extras.model_from_workspace,
            run_id: extras.run_id.clone(),
            origin: extras.origin.clone(),
            companion_briefing: extras.companion_briefing,
            ..SpawnOptions::default()
        }
    }

    /// Run `agent` as the root agent `handle` (from [`Self::spawn_admitted`]).
    pub async fn run_spawned<M: ChatModel>(
        &self,
        turn: &RootTurn,
        agent: Agent<M>,
        handle: Arc<AgentHandle>,
        extras: &TurnExtras,
    ) -> TurnResult {
        // A dropped (aborted) turn future must not leave the agent Running
        // and holding a concurrency slot.
        let _guard = StopOnDrop(Arc::clone(&handle));
        let _worker = handle.worker();
        let id = handle.id();
        self.steering
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), agent.steering());
        let _unsteer = Unsteer(Arc::clone(&self.steering), id);
        let steering = agent.steering();
        let mut result = self
            .drive(
                turn,
                agent.with_handle(Arc::clone(&handle)),
                &handle,
                extras,
            )
            .await;
        // However it ended, nothing more is read: what is left was not.
        // A stopped turn keeps nothing back for a late label either.
        result.unread = steering.take_unread(result.outcome != TurnOutcome::Cancelled);
        result
    }

    #[allow(clippy::too_many_lines)] // one port of the root runner's terminal paths
    async fn drive<M: ChatModel>(
        &self,
        turn: &RootTurn,
        mut agent: Agent<M>,
        handle: &Arc<AgentHandle>,
        extras: &TurnExtras,
    ) -> TurnResult {
        let agent_id = handle.id();
        let started_at_ms = chrono::Utc::now().timestamp_millis();
        if let Some(pool) = &self.pool {
            create_root_node(
                pool,
                &agent_id,
                &turn.session_id,
                &turn.role,
                &turn.model,
                &turn.budget,
                &turn.message,
            )
            .await;
        }
        let node_id = agent_id.as_str();
        let finish = |status: &'static str, error: Option<String>| async move {
            if let Some(pool) = &self.pool {
                let store = PgSwarmStore::new(pool.clone());
                finish_root_node(&store, node_id, status, handle.total_tokens(), error).await;
            }
        };
        let node = |status: &str| {
            json!({
                "rootSessionId": turn.session_id,
                "nodeId": agent_id,
                "parentNodeId": null,
                "kind": "root",
                "depth": 0,
                "topicPath": "root",
                "role": turn.role,
                "status": status,
            })
        };
        let mut spawned = node("");
        if let Value::Object(p) = &mut spawned {
            p.remove("status");
            p.insert("model".into(), json!(turn.model));
            p.insert("budgets".into(), budget_json(&turn.budget, started_at_ms));
            p.insert(
                "taskBriefPreview".into(),
                json!(utf16_prefix(&turn.message, 200)),
            );
        }
        self.swarm("swarm.node_spawned", &agent_id, turn, spawned);
        self.emit(
            TurnEventKind::WorkerSpawned,
            turn,
            json!({"agentId": agent_id, "role": turn.role, "root": true, "model": turn.model}),
        );

        let started = Instant::now();
        handle.start();
        let run = agent.run(&turn.message).await;
        let elapsed = || millis(started.elapsed());
        let completed = |extra: Value| {
            let mut data = json!({
                "workerId": agent_id,
                "role": turn.role,
                "root": true,
                "result": "",
                "model": turn.model,
                "durationMs": elapsed(),
                "totalTokens": handle.total_tokens(),
                "iterations": handle.iteration(),
            });
            if let (Value::Object(d), Value::Object(x)) = (&mut data, extra) {
                d.extend(x);
            }
            data
        };
        let terminal = |status: &str, error: Option<&str>| {
            let mut p = node(status);
            p["usedTokens"] = json!(handle.total_tokens());
            p["durationMs"] = json!(elapsed());
            if let Some(e) = error {
                p["error"] = json!(e);
            }
            p
        };

        let error = match run {
            // A stop that lands while the answer is published wins: `complete`
            // is then a no-op and the turn answers stopped.
            Ok(outcome)
                if {
                    handle.complete(&outcome.text);
                    handle.status() != AgentStatus::Stopped
                } =>
            {
                // `send_status_update` as the last word: the user still gets it.
                let answer_tokens = outcome.answer_tokens;
                let mut response = outcome.text;
                if (outcome.empty || response.trim().is_empty())
                    && let Some(last) = extras
                        .last_status
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                {
                    tracing::warn!(%agent_id, role = %turn.role, "Root agent returned empty — falling back to last send_status_update message");
                    response = last;
                }
                // Answered after its tools kept failing: the reply explains,
                // the task is not done, and the turn says so.
                let gave_up = outcome.end == crate::runner::RunEnd::GaveUp;
                let (status, error) = if gave_up {
                    (
                        "tool_error",
                        Some("tool calls kept failing; the task is not done"),
                    )
                } else {
                    ("completed", None)
                };
                self.emit(TurnEventKind::WorkerCompleted, turn, completed(json!({})));
                finish(status, error.map(str::to_owned)).await;
                self.swarm(
                    "swarm.node_completed",
                    &agent_id,
                    turn,
                    terminal(status, error),
                );
                // After the user message, without the closing answer.
                let mut transcript = agent.turn_transcript();
                if transcript.last().is_some_and(|m| {
                    m.role == octipus_models::Role::Assistant && m.tool_calls.is_empty()
                }) {
                    transcript.pop();
                }
                return TurnResult {
                    unread: Vec::new(),
                    response,
                    agent_id,
                    // ponytail: still Success to the session, so the reply
                    // reaches every channel and the transcript is kept; the
                    // turn record and swarm events carry the give-up.
                    outcome: TurnOutcome::Success,
                    transcript,
                    answer_tokens,
                };
            }
            Ok(_) => AgentError::Stopped,
            Err(e) => e,
        };
        let stopped =
            matches!(error, AgentError::Stopped) || handle.status() == AgentStatus::Stopped;
        let message = error.to_string();
        if stopped {
            tracing::info!(%agent_id, reason = %message, "Root agent cancelled");
            // `stop()` already emitted the terminal events.
            self.emit(
                TurnEventKind::WorkerCompleted,
                turn,
                completed(json!({"status": "stopped"})),
            );
            finish("cancelled", None).await;
            self.swarm(
                "swarm.node_completed",
                &agent_id,
                turn,
                terminal("cancelled", None),
            );
            return TurnResult {
                unread: Vec::new(),
                response: STOPPED_RESPONSE.into(),
                agent_id,
                outcome: TurnOutcome::Cancelled,
                transcript: Vec::new(),
                answer_tokens: 0,
            };
        }
        tracing::error!(%agent_id, error = %message, "Root agent failed");
        handle.fail(&message);
        self.emit(
            TurnEventKind::WorkerCompleted,
            turn,
            completed(json!({"status": "failed", "error": message})),
        );
        let status = if matches!(error, AgentError::BudgetExceeded { .. }) {
            "budget"
        } else {
            "tool_error"
        };
        let error_text = Some(message.as_str()).filter(|m| !m.is_empty());
        finish(status, error_text.map(str::to_owned)).await;
        self.swarm(
            "swarm.node_completed",
            &agent_id,
            turn,
            terminal(status, error_text),
        );
        TurnResult {
            unread: Vec::new(),
            response: format!(
                "I encountered an error while processing your request: {}",
                humanize_provider_error(&message)
            ),
            agent_id,
            outcome: TurnOutcome::Failed,
            transcript: Vec::new(),
            answer_tokens: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_events_map_like_node() {
        let e = TurnEvent {
            kind: TurnEventKind::ChatResponse,
            session_id: "s".into(),
            user_id: "u".into(),
            data: json!({"response": "hi"}),
        };
        let g = turn_event_to_gateway(&e);
        assert_eq!(g.kind, "chat.response");
        assert_eq!(g.source, "root");
        assert_eq!(g.payload, json!({"response": {"response": "hi"}}));
        let g = turn_event_to_gateway(&TurnEvent {
            kind: TurnEventKind::StatusUpdate,
            data: json!({"message": "x"}),
            ..e
        });
        assert_eq!(
            (g.kind.as_str(), g.payload),
            ("rootAgent.status", json!({"message": "x"}))
        );
    }

    fn context(root: bool) -> AgentContext {
        let now = chrono::Utc::now();
        AgentContext {
            id: "a1".into(),
            session_id: "s".into(),
            user_id: "u".into(),
            workspace_id: None,
            funding: None,
            topic: String::new(),
            model: String::new(),
            role: String::new(),
            root,
            spoken: false,
            model_name: None,
            model_from_workspace: false,
            run_id: None,
            content_storage_off: false,
            companion_briefing: false,
            execution_environment_id: None,
            pipeline_owned: false,
            hook_id: None,
            status: crate::agent_manager::AgentStatus::Running,
            created_at: now,
            updated_at: now,
            completed_at: None,
        }
    }

    fn thought(data: Value) -> AgentEvent {
        AgentEvent {
            kind: AgentEventKind::Thought,
            agent_id: "a1".into(),
            data,
            timestamp: chrono::Utc::now(),
        }
    }

    #[test]
    fn a_roots_steering_receipts_are_published() {
        let submitted = thought(
            json!({"type": "steering_submitted", "id": "u-1", "count": 2, "delivery": "CLI input stream"}),
        );
        let g = agent_event_to_gateway(&submitted, &context(true)).expect("published");
        assert_eq!(g.kind, "chat.steering");
        assert_eq!(
            g.payload,
            json!({"agentId": "a1", "stage": "submitted", "id": "u-1", "count": 2})
        );
        let read = thought(
            json!({"type": "steering_delivered", "count": 1, "delivery": "next model call"}),
        );
        let g = agent_event_to_gateway(&read, &context(true)).expect("published");
        assert_eq!(
            g.payload,
            json!({"agentId": "a1", "stage": "read", "count": 1})
        );
        // A child's receipts are not the person's steers.
        assert!(agent_event_to_gateway(&read, &context(false)).is_none());
        assert!(
            agent_event_to_gateway(&thought(json!({"type": "steering_wakeup"})), &context(true))
                .is_none()
        );
    }

    #[test]
    fn prefix_counts_utf16_units() {
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
    }
}
