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
//! Not here (item c9764a53, the joint gateway cutover): the message-level
//! work of `AgentService.handleMessage` (classification, the `_Sources_`
//! footer, session and message rows, prompt composition, tools), the
//! `chat.response` / `chat.delivery` frames of the message handler, the root
//! `swarm_nodes` row, and the narration bridge.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{Map, Value, json};

use crate::agent_manager::{
    AgentContext, AgentEvent, AgentEventKind, AgentHandle, AgentManager, AgentStatus,
    ConcurrencyLimitError, SpawnOptions,
};
use crate::hub::{Hub, NewEvent};
use crate::model::ChatModel;
use crate::runner::{Agent, AgentError};
use crate::swarm::NodeBudget;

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    pub response: String,
    pub agent_id: String,
    pub outcome: TurnOutcome,
}

/// What a stopped turn answers.
pub const STOPPED_RESPONSE: &str =
    "Task was stopped. Would you like to adjust the request or start something new?";

/// Stops a root agent whose turn future was dropped before it finished.
struct StopOnDrop(Arc<AgentHandle>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if !self.0.status().is_terminal() {
            self.0.stop("system_stop");
        }
    }
}

/// Runs root turns on a hub and a registry.
#[derive(Debug, Clone)]
pub struct RootTurnRunner {
    pub hub: Arc<Hub>,
    pub manager: AgentManager,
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
        Self { hub, manager }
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
        let handle = self.manager.spawn(SpawnOptions {
            session_id: turn.session_id.clone(),
            user_id: turn.user_id.clone(),
            workspace_id: turn.workspace_id.clone(),
            topic: "general".into(),
            model: turn.model.clone(),
            role: turn.role.clone(),
            root: true,
            spoken: turn.spoken,
            ..SpawnOptions::default()
        })?;
        // A dropped (aborted) turn future must not leave the agent Running
        // and holding a concurrency slot.
        let _guard = StopOnDrop(Arc::clone(&handle));
        let _worker = handle.worker();
        Ok(self
            .drive(turn, agent.with_handle(Arc::clone(&handle)), &handle)
            .await)
    }

    #[allow(clippy::too_many_lines)] // one port of the root runner's terminal paths
    async fn drive<M: ChatModel>(
        &self,
        turn: &RootTurn,
        mut agent: Agent<M>,
        handle: &Arc<AgentHandle>,
    ) -> TurnResult {
        let agent_id = handle.id();
        let started_at_ms = chrono::Utc::now().timestamp_millis();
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
                self.emit(TurnEventKind::WorkerCompleted, turn, completed(json!({})));
                self.swarm(
                    "swarm.node_completed",
                    &agent_id,
                    turn,
                    terminal("completed", None),
                );
                return TurnResult {
                    response: outcome.text,
                    agent_id,
                    outcome: TurnOutcome::Success,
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
            self.swarm(
                "swarm.node_completed",
                &agent_id,
                turn,
                terminal("cancelled", None),
            );
            return TurnResult {
                response: STOPPED_RESPONSE.into(),
                agent_id,
                outcome: TurnOutcome::Cancelled,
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
        self.swarm(
            "swarm.node_completed",
            &agent_id,
            turn,
            terminal(status, error_text),
        );
        // ponytail: Node passes the text through `humanizeProviderError`;
        // that mapping arrives with the native chat routes (c9764a53).
        TurnResult {
            response: format!("I encountered an error while processing your request: {message}"),
            agent_id,
            outcome: TurnOutcome::Failed,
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

    #[test]
    fn prefix_counts_utf16_units() {
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
    }
}
