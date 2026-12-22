//! The agent registry, the root turn runner and the gateway hub together.
//!
//! `replays_the_node_recorded_root_turn` runs the turn Node recorded in
//! `conformance/baseline/25-gateway-ws.json` (a `chat.send` of the same
//! message against the conformance fake provider with its default script)
//! through the Rust runner and compares the gateway events, normalized as
//! the conformance suite normalizes them. `fixtures/root-turn-node.json` is
//! that recording, kept in step with the baseline while it exists.
//!
//! The other tests cover the tool loop, cancellation, failure, the replay
//! buffer after a turn, and the registry's cap, cascade, event buffers and
//! cleanup.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_agent::agent_manager::{AgentEventKind, AgentManager, AgentStatus, SpawnOptions};
use octipus_agent::hub::{GatewayEvent, Hub};
use octipus_agent::root_turn::{
    RootTurn, RootTurnRunner, STOPPED_RESPONSE, TurnOutcome, bridge_agent_events,
};
use octipus_agent::swarm::{LevelDefaults, NodeBudget};
use octipus_agent::{Agent, ChatModel, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig, Tool};
use octipus_models::{
    ClassifiedError, Completion, Dialect, Provider, Request, ToolCall, ToolSpec, Usage,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(manifest().join("tests/fixtures/root-turn-node.json")).unwrap(),
    )
    .unwrap()
}

/// The conformance fake provider (conformance/src/fake-provider.ts), as
/// `tests/agent_loop.rs` runs it; killed when dropped.
struct Fake {
    child: Child,
    url: String,
}

impl Fake {
    async fn start(script: Value) -> Self {
        let dir = manifest();
        let root = node_reference();
        let mut child = Command::new(root.join("node_modules/.bin/tsx"))
            .arg(in_node_reference(
                &dir.join("../octipus-models/tests/fake-provider-peer.ts"),
            ))
            .arg(script.to_string())
            .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the repository's node_modules (tsx) is required");
        let mut first = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut first)
            .await
            .unwrap();
        Self {
            url: first.trim().to_owned(),
            child,
        }
    }

    fn provider(&self) -> Provider {
        Provider::new(
            "openai",
            Dialect::OpenAi,
            format!("{}/v1", self.url),
            Some("k".into()),
        )
        .unwrap()
    }

    async fn finish(mut self) {
        drop(self.child.stdin.take());
        let mut out = String::new();
        self.child
            .stdout
            .as_mut()
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        assert!(self.child.wait().await.unwrap().success());
        let report: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
        assert_eq!(report["unmatched"], json!([]));
    }
}

/// A model answering from a script, in order.
#[derive(Clone, Default)]
struct Scripted(Arc<Mutex<VecDeque<Completion>>>);

impl Scripted {
    fn new(replies: Vec<Completion>) -> Self {
        Self(Arc::new(Mutex::new(replies.into())))
    }
}

impl ChatModel for Scripted {
    fn complete(
        &self,
        _req: &Request,
    ) -> impl Future<Output = Result<Completion, ClassifiedError>> + Send {
        let next = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("an unscripted model call");
        async move { Ok(next) }
    }
}

fn reply(text: &str, calls: Vec<ToolCall>) -> Completion {
    Completion {
        content: text.into(),
        tool_calls: calls,
        finish_reason: "stop".into(),
        usage: Usage {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            available: true,
            ..Usage::default()
        },
        model: "fake-model".into(),
        request_id: None,
        latency_ms: 1,
        reasoning_content: None,
        provider_raw: None,
    }
}

fn config(budget: u64) -> LoopConfig {
    LoopConfig {
        model: "fake-model".into(),
        max_iterations: 10,
        context_window: 128_000,
        max_token_budget: budget,
        tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
        retry_backoff: Duration::from_millis(1),
    }
}

fn echo_tool() -> Tool {
    Tool::new(
        ToolSpec {
            name: "echo".into(),
            description: "Echo".into(),
            parameters: json!({"type": "object"}),
            strict: false,
        },
        |args: Value| async move { Ok(args.to_string()) },
    )
}

fn hang_tool() -> Tool {
    Tool::new(
        ToolSpec {
            name: "hang".into(),
            description: "Never returns".into(),
            parameters: json!({"type": "object"}),
            strict: false,
        },
        |_args: Value| std::future::pending::<Result<String, String>>(),
    )
}

/// A hub, a registry bridged onto it, and everything published, in order.
struct Rig {
    runner: RootTurnRunner,
    seen: Arc<Mutex<Vec<GatewayEvent>>>,
}

impl Rig {
    fn new(max_agents: usize) -> Self {
        let hub = Hub::new(500);
        let manager = AgentManager::new(max_agents);
        bridge_agent_events(&manager, &hub);
        let seen: Arc<Mutex<Vec<GatewayEvent>>> = Arc::default();
        let sink = Arc::clone(&seen);
        hub.bus().subscribe(
            "*",
            Arc::new(move |e: &GatewayEvent| sink.lock().unwrap().push(e.clone())),
        );
        Self {
            runner: RootTurnRunner::new(hub, manager),
            seen,
        }
    }

    fn turn(message: &str) -> RootTurn {
        RootTurn {
            session_id: uuid::Uuid::new_v4().to_string(),
            user_id: uuid::Uuid::new_v4().to_string(),
            workspace_id: None,
            message: message.into(),
            role: "general".into(),
            model: "fake-model".into(),
            budget: NodeBudget::root(&LevelDefaults::default()),
            spoken: false,
        }
    }

    fn events(&self) -> Vec<GatewayEvent> {
        self.runner.hub.flush_deltas();
        self.seen.lock().unwrap().clone()
    }

    fn kinds(&self) -> Vec<String> {
        self.events().iter().map(|e| e.kind().to_owned()).collect()
    }
}

/// The conformance normalization of event frames, for what a turn sends:
/// ids by first appearance, the agent id as `<hex>`, the session and user
/// as `<uuid:1>`/`<uuid:2>`, clock readings as `<time>`, durations `<num>`.
fn canon(
    events: &[Value],
    agent: Option<&str>,
    session: Option<&str>,
    user: Option<&str>,
) -> Vec<Value> {
    let mut text = Value::Array(events.to_vec()).to_string();
    for (from, to) in [(agent, "<hex>"), (session, "<uuid:1>"), (user, "<uuid:2>")] {
        if let Some(from) = from {
            text = text.replace(from, to);
        }
    }
    let mut labels = HashMap::new();
    let mut out: Vec<Value> = serde_json::from_str(&text).unwrap();
    for e in &mut out {
        let n = labels.len() + 1;
        let id = e["id"].as_str().unwrap().to_owned();
        e["id"] = json!(format!("<id:{}>", labels.entry(id).or_insert(n)));
        e["timestamp"] = json!("<time>");
        let p = &mut e["payload"];
        if p.get("durationMs").is_some() {
            p["durationMs"] = json!("<num>");
        }
        if p.pointer("/budgets/wallClockMs/startedAt").is_some() {
            p["budgets"]["wallClockMs"]["startedAt"] = json!("<time>");
        }
    }
    out
}

/// What the runner publishes of a turn: not `chat.response` (the message
/// handler's, with classification and footer) nor `swarm.narration` (the
/// narration bridge's); both are item c9764a53's.
fn runner_owned(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|e| {
            !matches!(
                e["type"].as_str(),
                Some("chat.response" | "swarm.narration")
            )
        })
        .cloned()
        .collect()
}

#[tokio::test]
async fn replays_the_node_recorded_root_turn() {
    let recorded = fixture();
    let want = canon(
        &runner_owned(recorded["events"].as_array().unwrap()),
        None,
        None,
        None,
    );
    // swarm.node_spawned … swarm.node_completed: nine events, the agent's seven among them.
    assert_eq!(want.len(), 9);
    let script: Value = serde_json::from_str(
        &std::fs::read_to_string(manifest().join("../../../conformance/scenarios/default.json"))
            .unwrap(),
    )
    .unwrap();
    // Twice, each on a fresh hub and registry: the replay is deterministic.
    for run in 0..2 {
        let fake = Fake::start(script.clone()).await;
        let rig = Rig::new(4);
        let turn = Rig::turn(recorded["message"].as_str().unwrap());
        let agent = Agent::new(fake.provider(), config(0), "You are Octipus.", Vec::new());
        let result = rig.runner.run(&turn, agent).await.unwrap();
        assert_eq!(result.outcome, TurnOutcome::Success);
        assert_eq!(result.response, "Conformance fake reply.");
        let got: Vec<Value> = rig.events().iter().map(GatewayEvent::to_json).collect();
        let got = canon(
            &got,
            Some(&result.agent_id),
            Some(&turn.session_id),
            Some(&turn.user_id),
        );
        assert_eq!(got.len(), want.len(), "run {run}: {got:#?}");
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "run {run}: event {i} differs from Node's");
        }
        fake.finish().await;
    }
}

/// The fixture is the baseline's recording, while the baseline exists.
#[test]
fn fixture_matches_the_conformance_baseline() {
    let path = manifest().join("../../../conformance/baseline/25-gateway-ws.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return; // phase 6 removed the Node reference; the fixture stands alone.
    };
    let baseline: Value = serde_json::from_str(&text).unwrap();
    let recorded = fixture();
    let found = baseline["ws"].as_array().unwrap().iter().any(|conn| {
        let frames = conn["frames"].as_array().unwrap();
        let sends = frames.iter().any(|f| {
            f["data"]["type"] == "chat.send" && f["data"]["content"] == recorded["message"]
        });
        let events: Vec<Value> = frames
            .iter()
            .filter(|f| f["data"]["type"] == "event")
            .map(|f| f["data"]["event"].clone())
            .collect();
        sends && events == *recorded["events"].as_array().unwrap()
    });
    assert!(
        found,
        "fixtures/root-turn-node.json no longer matches {}",
        path.display()
    );
}

#[tokio::test]
async fn tool_loop_reports_each_call_and_iteration() {
    let rig = Rig::new(4);
    let turn = Rig::turn("Echo something.");
    let model = Scripted::new(vec![
        reply(
            "Let me check.",
            vec![ToolCall {
                id: "c1".into(),
                name: "echo".into(),
                arguments: json!({"x": 1}),
            }],
        ),
        reply("Done.", Vec::new()),
    ]);
    let agent = Agent::new(model, config(0), "sys", vec![echo_tool()]);
    let result = rig.runner.run(&turn, agent).await.unwrap();
    assert_eq!(
        (result.outcome, result.response.as_str()),
        (TurnOutcome::Success, "Done.")
    );
    assert_eq!(
        rig.kinds(),
        [
            "swarm.node_spawned",
            "agent.spawned",
            "agent.event",
            "agent.iteration",
            "chat.delta",
            "agent.action",
            // Node's executor: the call batch, its completion, the observation.
            "agent.action",
            "agent.action",
            "agent.event",
            "agent.iteration",
            "chat.delta",
            "agent.event",
            "agent.event",
            "agent.completed",
            "swarm.node_completed",
        ]
    );
    let events = rig.events();
    assert_eq!(events[7].event.payload["type"], "tool_call_complete");
    assert_eq!(
        events[5].event.payload,
        json!({"agentId": result.agent_id, "agentEvent": "action", "type": "tool_call", "toolName": "echo", "sessionId": turn.session_id})
    );
    assert_eq!(events[9].event.payload["iteration"], 2);
    assert_eq!(events[13].event.payload["iterations"], 2);
    assert_eq!(events[13].event.payload["totalTokens"], 30);
    assert_eq!(events[12].event.payload["result"], "Done.");
    let agent = rig.runner.manager.get(&result.agent_id).unwrap();
    assert_eq!(agent.status(), AgentStatus::Completed);
    // Polling buffer: every event but the streamed text, in order. Each
    // iteration buffers Node's three thoughts: the tick, the model call
    // (`{model, messageCount}`) and the model's prose (`{text, truncated}`).
    let buffered: Vec<_> = rig
        .runner
        .manager
        .events(&result.agent_id, 0)
        .iter()
        .map(|b| b.event.kind)
        .collect();
    assert_eq!(
        buffered,
        [
            AgentEventKind::StatusChange,
            AgentEventKind::Thought,
            AgentEventKind::Thought,
            AgentEventKind::Thought,
            AgentEventKind::Action,
            AgentEventKind::Action,
            AgentEventKind::Action,
            AgentEventKind::Observation,
            AgentEventKind::Thought,
            AgentEventKind::Thought,
            AgentEventKind::Thought,
            AgentEventKind::StatusChange,
            AgentEventKind::Complete,
        ]
    );
    let all = rig.runner.manager.events(&result.agent_id, 0);
    assert_eq!(
        all[2].event.data,
        json!({"model": "fake-model", "messageCount": 2})
    );
    assert_eq!(
        all[3].event.data,
        json!({"text": "Let me check.", "truncated": false})
    );
    let after = all[4].seq;
    assert_eq!(rig.runner.manager.events(&result.agent_id, after).len(), 8);
}

#[tokio::test]
async fn failed_and_unknown_tools_publish_errors_and_persist_transcripts_before_recovery() {
    let rig = Rig::new(1);
    let turn = Rig::turn("Recover from failed tools.");
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let saved = Arc::clone(&transcript);
    let failing = Tool::new(
        ToolSpec {
            name: "failing".into(),
            description: "Return an error".into(),
            parameters: json!({"type": "object"}),
            strict: false,
        },
        |_: Value| async { Err("invalid input".into()) },
    );
    let model = Scripted::new(vec![
        reply(
            "",
            vec![
                ToolCall {
                    id: "failed".into(),
                    name: "failing".into(),
                    arguments: json!({}),
                },
                ToolCall {
                    id: "unknown".into(),
                    name: "missing".into(),
                    arguments: json!({}),
                },
            ],
        ),
        reply("Recovered.", Vec::new()),
    ]);
    let agent = Agent::new(model, config(0), "sys", vec![failing]).with_tool_sink(Arc::new(
        move |id, name, content| {
            saved.lock().unwrap().push((id, name, content));
            Box::pin(async { None })
        },
    ));
    let result = rig.runner.run(&turn, agent).await.unwrap();
    assert_eq!(result.outcome, TurnOutcome::Success);
    assert_eq!(result.response, "Recovered.");
    assert_eq!(
        *transcript.lock().unwrap(),
        [
            (
                "failed".into(),
                "failing".into(),
                Err("invalid input".into())
            ),
            (
                "unknown".into(),
                "missing".into(),
                Err("Tool not found: missing".into())
            ),
        ]
    );
    let buffered = rig.runner.manager.events(&result.agent_id, 0);
    let completions: Vec<_> = buffered
        .iter()
        .filter(|e| e.event.data["type"] == "tool_call_complete")
        .collect();
    assert_eq!(completions.len(), 1, "unknown tools were never executed");
    assert_eq!(completions[0].event.data["toolCallId"], "failed");
    assert_eq!(completions[0].event.data["status"], "error");
    assert_eq!(completions[0].event.data["error"], "invalid input");
    let observations: Vec<_> = buffered
        .iter()
        .filter(|e| e.event.kind == AgentEventKind::Observation)
        .collect();
    assert_eq!(observations.len(), 1);
    assert_eq!(
        observations[0].event.data,
        json!({"results": [
            {"toolCallId": "failed", "result": null, "error": "invalid input"},
            {"toolCallId": "unknown", "result": null, "error": "Tool not found: missing"},
        ]})
    );
    assert_eq!(rig.runner.manager.running_count(), 0);
}

#[tokio::test]
async fn a_stop_cancels_the_running_tool_and_answers_stopped() {
    let rig = Rig::new(4);
    let turn = Rig::turn("Hang.");
    let model = Scripted::new(vec![reply(
        "",
        vec![ToolCall {
            id: "c1".into(),
            name: "hang".into(),
            arguments: json!({}),
        }],
    )]);
    let agent = Agent::new(model, config(0), "sys", vec![hang_tool()]);
    let runner = rig.runner.clone();
    let t = turn.clone();
    let task = tokio::spawn(async move { runner.run(&t, agent).await });
    let agent_id = loop {
        if let Some(e) = rig
            .seen
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.kind() == "agent.action")
        {
            break e.event.payload["agentId"].as_str().unwrap().to_owned();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    rig.runner
        .manager
        .stop(&agent_id, true, Some(&turn.user_id));
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.outcome, TurnOutcome::Cancelled);
    assert_eq!(result.response, STOPPED_RESPONSE);
    let events = rig.events();
    let reason = format!("user_stop:{}", turn.user_id);
    let stop = events
        .iter()
        .find(|e| e.event.payload["status"] == "stopped" && e.kind() == "agent.event")
        .unwrap();
    assert_eq!(stop.event.payload["reason"], json!(reason));
    let complete = events
        .iter()
        .find(|e| e.event.payload["agentEvent"] == "complete")
        .unwrap();
    assert_eq!(
        complete.event.payload,
        json!({"agentId": agent_id, "agentEvent": "complete", "result": format!("Agent stopped: {reason}"), "stopped": true, "reason": reason})
    );
    let done = events
        .iter()
        .find(|e| e.kind() == "agent.completed")
        .unwrap();
    assert_eq!(done.event.payload["status"], "stopped");
    assert!(done.event.payload.get("error").is_none());
    let node = events
        .iter()
        .find(|e| e.kind() == "swarm.node_completed")
        .unwrap();
    assert_eq!(node.event.payload["status"], "cancelled");
    // One terminal pair only: a second stop just cancels.
    rig.runner.manager.stop(&agent_id, false, None);
    let terminals = rig
        .events()
        .iter()
        .filter(|e| e.event.payload["agentEvent"] == "complete")
        .count();
    assert_eq!(terminals, 1);
}

#[tokio::test]
async fn a_failed_run_answers_the_error_and_marks_the_node() {
    let rig = Rig::new(4);
    let turn = Rig::turn("Anything.");
    // A token cap of 1 refuses the first call.
    let agent = Agent::new(Scripted::default(), config(1), "sys", Vec::new());
    let result = rig.runner.run(&turn, agent).await.unwrap();
    assert_eq!(result.outcome, TurnOutcome::Failed);
    assert!(result.response.starts_with(
        "I encountered an error while processing your request: token budget exceeded"
    ));
    let events = rig.events();
    let failed = events
        .iter()
        .find(|e| e.event.payload["agentEvent"] == "error")
        .unwrap();
    assert!(
        failed.event.payload["error"]
            .as_str()
            .unwrap()
            .starts_with("token budget exceeded")
    );
    assert!(
        events
            .iter()
            .any(|e| e.event.payload["status"] == "failed" && e.kind() == "agent.event")
    );
    let done = events
        .iter()
        .find(|e| e.kind() == "agent.completed")
        .unwrap();
    assert_eq!(done.event.payload["status"], "failed");
    let node = events
        .iter()
        .find(|e| e.kind() == "swarm.node_completed")
        .unwrap();
    assert_eq!(node.event.payload["status"], "budget");
    assert_eq!(
        rig.runner.manager.get(&result.agent_id).unwrap().status(),
        AgentStatus::Failed
    );
}

#[tokio::test]
async fn the_turn_is_replayable_without_its_streamed_text() {
    let rig = Rig::new(4);
    let turn = Rig::turn("Hi.");
    let agent = Agent::new(
        Scripted::new(vec![reply("Hello!", Vec::new())]),
        config(0),
        "sys",
        Vec::new(),
    );
    rig.runner.run(&turn, agent).await.unwrap();
    let published = rig.events();
    let bus = rig.runner.hub.bus();
    let all = bus.replay_since(&turn.session_id, None);
    assert!(!all.gap);
    let expected: Vec<_> = published
        .iter()
        .filter(|e| e.kind() != "chat.delta")
        .cloned()
        .collect();
    assert_eq!(all.events, expected);
    let from_third = bus.replay_since(&turn.session_id, Some(&expected[2].id));
    assert_eq!(from_third.events, expected[3..]);
    let gap = bus.replay_since(&turn.session_id, Some("unknown"));
    assert!(gap.gap);
    let swarm: Vec<_> = bus
        .get_replay_by_pattern("swarm.*", &turn.session_id, None)
        .iter()
        .map(|e| e.kind().to_owned())
        .collect();
    assert_eq!(swarm, ["swarm.node_spawned", "swarm.node_completed"]);
    // Ids: one per-process prefix, a growing base-36 sequence.
    let prefix = &published[0].id[..12];
    assert!(
        published
            .iter()
            .all(|e| e.id.starts_with(prefix) && e.id.len() > 12)
    );
}

#[tokio::test]
async fn streamed_text_is_merged_until_the_next_event() {
    let hub = Hub::new(500);
    let seen: Arc<Mutex<Vec<GatewayEvent>>> = Arc::default();
    let sink = Arc::clone(&seen);
    hub.bus().subscribe(
        "chat.*",
        Arc::new(move |e: &GatewayEvent| sink.lock().unwrap().push(e.clone())),
    );
    let delta = |t: &str| {
        octipus_agent::hub::NewEvent::new(
            "chat.delta",
            "agent:a",
            Some("u"),
            Some("s"),
            json!({"agentId": "a", "delta": t, "iteration": 1}),
        )
    };
    hub.publish_event(delta("Hel"));
    hub.publish_event(delta("lo"));
    assert!(seen.lock().unwrap().is_empty());
    // The timer flushes held text after 40 ms.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(seen.lock().unwrap()[0].event.payload["delta"], "Hello");
    hub.publish_event(delta(" again"));
    hub.publish_event(octipus_agent::hub::NewEvent::new(
        "chat.response",
        "rootAgent",
        Some("u"),
        Some("s"),
        json!({}),
    ));
    let kinds: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|e| e.kind().to_owned())
        .collect();
    assert_eq!(kinds, ["chat.delta", "chat.delta", "chat.response"]);
}

#[test]
fn the_cap_refuses_spawns_and_keeps_a_chat_slot() {
    let m = AgentManager::new(2);
    let spawn = |keep: bool| {
        m.spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "u".into(),
            keep_chat_slot: keep,
            ..SpawnOptions::default()
        })
    };
    let a = spawn(false).unwrap();
    a.start();
    assert_eq!(m.free_lane_slots(), 0);
    assert!(spawn(true).is_err());
    let b = spawn(false).unwrap();
    b.start();
    let err = spawn(false).unwrap_err();
    assert_eq!(err.to_string(), "Maximum concurrent agents (2) reached");
    // Finished agents free their slot.
    b.complete("ok");
    assert!(spawn(false).is_ok());
    assert_eq!(m.running_count(), 1);
    assert_eq!(a.context().role, "general");
}

#[test]
fn a_cascading_stop_reaches_every_descendant() {
    let m = AgentManager::new(10);
    let spawn = |parent: Option<String>| {
        let h = m
            .spawn(SpawnOptions {
                session_id: "s".into(),
                user_id: "u".into(),
                workspace_id: Some("w".into()),
                parent_agent_id: parent,
                ..SpawnOptions::default()
            })
            .unwrap();
        h.start();
        h
    };
    let root = spawn(None);
    let child = spawn(Some(root.id()));
    let grandchild = spawn(Some(child.id()));
    let other = spawn(None);
    assert!(m.is_descendant(&grandchild.id(), &root.id()));
    assert!(!m.is_descendant(&other.id(), &root.id()));
    m.stop(&root.id(), true, None);
    for h in [&root, &child, &grandchild] {
        assert_eq!(h.status(), AgentStatus::Stopped);
        assert!(h.cancelled().is_cancelled());
    }
    assert_eq!(other.status(), AgentStatus::Running);
    let reason = m.events(&grandchild.id(), 0).last().unwrap().event.data["reason"].clone();
    assert_eq!(reason, "cascade_cancelled_from_ancestor");
    assert_eq!(m.stop_workspace("w", Some("u"), None), 4);
    assert_eq!(other.status(), AgentStatus::Stopped);
    assert_eq!(
        m.events(&other.id(), 0).last().unwrap().event.data["reason"],
        "system_stop"
    );
    assert_eq!(m.list().len(), 4);
}

/// Known issue #28: ending, stopping or interrupting the coordinator turn
/// that started or resumed a pipeline never reaches the pipeline's stage
/// worker; stopping the worker itself still does.
#[test]
fn a_coordinator_stop_never_reaches_a_pipeline_stage_worker_issue28() {
    let m = AgentManager::new(10);
    let spawn = |parent: Option<String>, root: bool, pipeline_owned: bool| {
        let h = m
            .spawn(SpawnOptions {
                session_id: "s".into(),
                user_id: "u".into(),
                root,
                parent_agent_id: parent,
                pipeline_owned,
                ..SpawnOptions::default()
            })
            .unwrap();
        h.start();
        h
    };
    let coordinator = spawn(None, true, false);
    let child = spawn(Some(coordinator.id()), false, false);
    let stage = spawn(Some(coordinator.id()), false, true);
    let mut turn: Vec<String> = m.turn_agents("s").iter().map(|a| a.id()).collect();
    turn.sort();
    let mut expected = vec![coordinator.id(), child.id()];
    expected.sort();
    assert_eq!(turn, expected);
    m.stop(&coordinator.id(), true, Some("u"));
    assert_eq!(child.status(), AgentStatus::Stopped);
    assert_eq!(stage.status(), AgentStatus::Running);
    assert!(!stage.cancelled().is_cancelled());
    m.stop(&stage.id(), false, None);
    assert!(stage.cancelled().is_cancelled());
}

#[test]
fn cleanup_forgets_finished_agents_and_the_bridge_drops_their_events() {
    let m = AgentManager::new(10);
    let hub = Hub::new(500);
    bridge_agent_events(&m, &hub);
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&seen);
    hub.bus().subscribe(
        "*",
        Arc::new(move |e: &GatewayEvent| sink.lock().unwrap().push(e.kind().to_owned())),
    );
    let opts = || SpawnOptions {
        session_id: "s".into(),
        user_id: "u".into(),
        ..SpawnOptions::default()
    };
    let done = m.spawn(opts()).unwrap();
    done.start();
    done.complete("ok");
    let live = m.spawn(opts()).unwrap();
    live.start();
    let later = chrono::Utc::now() + chrono::TimeDelta::minutes(11);
    assert_eq!(
        m.cleanup(octipus_agent::agent_manager::FINISHED_RETENTION, later),
        1
    );
    assert!(m.get(&done.id()).is_none());
    assert!(m.events(&done.id(), 0).is_empty());
    let before = seen.lock().unwrap().len();
    done.emit(
        AgentEventKind::Thought,
        json!({"type": "iteration_update", "iteration": 9}),
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        before,
        "an event of a removed agent has no owner"
    );
    assert!(m.remove(&live.id()));
    assert_eq!(live.status(), AgentStatus::Stopped);
    assert!(!m.remove(&live.id()));
}

#[tokio::test]
async fn stop_on_spawn_does_not_restart_the_agent() {
    let rig = Rig::new(1);
    let manager = rig.runner.manager.clone();
    rig.runner.hub.bus().subscribe(
        "agent.spawned",
        Arc::new(move |e: &GatewayEvent| {
            manager.stop(e.event.payload["agentId"].as_str().unwrap(), false, None);
        }),
    );
    let turn = Rig::turn("Stop before calling the model.");
    let agent = Agent::new(Scripted::default(), config(0), "sys", Vec::new());
    let result = rig.runner.run(&turn, agent).await.unwrap();
    assert_eq!(result.outcome, TurnOutcome::Cancelled);
    let handle = rig.runner.manager.get(&result.agent_id).unwrap();
    assert_eq!(handle.status(), AgentStatus::Stopped);
    assert_eq!(rig.runner.manager.running_count(), 0);
    assert!(
        !rig.events()
            .iter()
            .any(|e| e.event.payload["status"] == "running")
    );
}

#[test]
fn late_events_do_not_recreate_removed_agent_buffers() {
    let manager = AgentManager::new(1);
    let handle = manager.spawn(SpawnOptions::default()).unwrap();
    handle.start();
    assert!(manager.remove(&handle.id()));
    handle.next_iteration();
    handle.fail("late failure");
    assert!(manager.events(&handle.id(), 0).is_empty());
    assert!(manager.list().is_empty());
}

#[tokio::test]
async fn zero_cap_refuses_a_turn_without_events_or_model_calls() {
    let rig = Rig::new(0);
    let agent = Agent::new(Scripted::default(), config(0), "sys", Vec::new());
    let error = rig.runner.run(&Rig::turn("Hi"), agent).await.unwrap_err();
    assert_eq!(error.to_string(), "Maximum concurrent agents (0) reached");
    assert!(rig.events().is_empty());
    assert!(rig.runner.manager.list().is_empty());
}

#[test]
fn workspace_stop_respects_user_and_funding_boundaries() {
    let manager = AgentManager::new(10);
    let spawn = |workspace: &str, user: &str, funding: &str| {
        let handle = manager
            .spawn(SpawnOptions {
                workspace_id: Some(workspace.into()),
                user_id: user.into(),
                funding: Some(funding.into()),
                ..SpawnOptions::default()
            })
            .unwrap();
        handle.start();
        handle
    };
    let selected = spawn("w", "alice", "personal");
    let others = [
        spawn("other", "alice", "personal"),
        spawn("w", "bob", "personal"),
        spawn("w", "alice", "sponsored"),
    ];
    assert_eq!(
        manager.stop_workspace("w", Some("alice"), Some("personal")),
        1
    );
    assert_eq!(selected.status(), AgentStatus::Stopped);
    for handle in &others {
        assert_eq!(handle.status(), AgentStatus::Running);
    }
    assert_eq!(manager.stop_workspace("missing", None, None), 0);
    assert!(manager.events("unknown", 0).is_empty());
    for handle in others {
        manager.stop(&handle.id(), false, None);
    }
}

#[test]
fn polling_ring_preserves_cursor_order_at_capacity() {
    let manager = AgentManager::new(1);
    let handle = manager.spawn(SpawnOptions::default()).unwrap();
    for iteration in 1..=205 {
        assert_eq!(handle.next_iteration(), iteration);
    }
    handle.text_delta("transient");
    let buffered = manager.events(&handle.id(), 0);
    assert_eq!(buffered.len(), 200);
    assert_eq!(buffered[0].event.data["iteration"], 6);
    assert_eq!(buffered[199].event.data["iteration"], 205);
    assert!(buffered.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert_eq!(manager.events(&handle.id(), buffered[198].seq).len(), 1);
    assert!(manager.events(&handle.id(), u64::MAX).is_empty());
}

#[tokio::test]
async fn root_turn_throughput_benchmark_keeps_sessions_isolated() {
    let rig = Rig::new(1);
    let started = std::time::Instant::now();
    for _ in 0..100 {
        let turn = Rig::turn("Hi");
        let agent = Agent::new(
            Scripted::new(vec![reply("Hello", Vec::new())]),
            config(0),
            "sys",
            Vec::new(),
        );
        let result = rig.runner.run(&turn, agent).await.unwrap();
        assert_eq!(result.outcome, TurnOutcome::Success);
        let replay = rig.runner.hub.bus().replay_since(&turn.session_id, None);
        assert_eq!(replay.events.len(), 8);
        assert!(
            replay
                .events
                .iter()
                .all(|e| e.event.session_id.as_deref() == Some(&turn.session_id))
        );
        assert_eq!(rig.runner.manager.running_count(), 0);
    }
    eprintln!("100 isolated scripted root turns: {:?}", started.elapsed());
}

struct PendingModel(Arc<tokio::sync::Notify>);

impl ChatModel for PendingModel {
    async fn complete(&self, _req: &Request) -> Result<Completion, ClassifiedError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn stop_cancels_a_pending_model_call() {
    let rig = Rig::new(1);
    let called = Arc::new(tokio::sync::Notify::new());
    let agent = Agent::new(
        PendingModel(Arc::clone(&called)),
        config(0),
        "sys",
        Vec::new(),
    );
    let turn = Rig::turn("Wait for the model.");
    let runner = rig.runner.clone();
    let mut task = tokio::spawn(async move { runner.run(&turn, agent).await });
    if tokio::time::timeout(Duration::from_secs(5), called.notified())
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
        panic!("model was never called");
    }
    let id = rig.runner.manager.list()[0].id.clone();
    rig.runner.manager.stop(&id, false, None);
    let result = if let Ok(result) = tokio::time::timeout(Duration::from_secs(5), &mut task).await {
        result.unwrap().unwrap()
    } else {
        task.abort();
        let _ = task.await;
        panic!("model cancellation did not finish");
    };
    assert_eq!(result.outcome, TurnOutcome::Cancelled);
    assert_eq!(result.response, STOPPED_RESPONSE);
    assert_eq!(rig.runner.manager.running_count(), 0);
    assert_eq!(rig.runner.manager.get(&id).unwrap().total_tokens(), 0);
    assert_eq!(
        rig.events()
            .iter()
            .filter(|e| e.kind() == "agent.completed")
            .count(),
        1
    );
}

#[test]
fn bridging_does_not_keep_the_manager_and_its_subscribers_alive() {
    let marker = Arc::new(());
    let weak_marker = Arc::downgrade(&marker);
    let manager = AgentManager::new(1);
    manager.on_event(Arc::new(move |_| {
        let _ = &marker;
    }));
    let hub = Hub::new(1);
    bridge_agent_events(&manager, &hub);
    drop(hub);
    drop(manager);
    assert!(
        weak_marker.upgrade().is_none(),
        "manager has a subscriber ownership cycle"
    );
}

#[test]
fn terminal_states_cannot_be_restarted() {
    for terminal in [
        AgentStatus::Completed,
        AgentStatus::Failed,
        AgentStatus::Stopped,
    ] {
        let manager = AgentManager::new(1);
        let handle = manager.spawn(SpawnOptions::default()).unwrap();
        handle.start();
        match terminal {
            AgentStatus::Completed => handle.complete("done"),
            AgentStatus::Failed => handle.fail("failed"),
            AgentStatus::Stopped => handle.stop("stopped"),
            _ => unreachable!(),
        }
        let before = manager.events(&handle.id(), 0);
        handle.start();
        handle.complete("late");
        handle.fail("late");
        assert_eq!(handle.status(), terminal);
        assert_eq!(manager.events(&handle.id(), 0), before);
        assert_eq!(manager.running_count(), 0);
    }
}

#[tokio::test]
async fn an_aborted_turn_stops_its_agent_and_frees_the_slot() {
    let rig = Rig::new(1);
    let called = Arc::new(tokio::sync::Notify::new());
    let agent = Agent::new(
        PendingModel(Arc::clone(&called)),
        config(0),
        "sys",
        Vec::new(),
    );
    let turn = Rig::turn("Wait for the model.");
    let runner = rig.runner.clone();
    let task = tokio::spawn(async move { runner.run(&turn, agent).await });
    tokio::time::timeout(Duration::from_secs(5), called.notified())
        .await
        .expect("model was never called");
    let id = rig.runner.manager.list()[0].id.clone();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let handle = rig.runner.manager.get(&id).unwrap();
    assert_eq!(handle.status(), AgentStatus::Stopped);
    assert!(handle.cancelled().is_cancelled());
    assert_eq!(rig.runner.manager.running_count(), 0);
    assert!(
        rig.runner.manager.spawn(SpawnOptions::default()).is_ok(),
        "the aborted turn still holds its slot"
    );
}

#[tokio::test]
async fn a_stop_while_the_answer_is_published_answers_stopped() {
    let rig = Rig::new(1);
    let manager = rig.runner.manager.clone();
    rig.runner.manager.on_event(Arc::new(move |e| {
        if e.data["type"] == "text_delta" {
            manager.stop(&e.agent_id, false, None);
        }
    }));
    let turn = Rig::turn("Hi.");
    let agent = Agent::new(
        Scripted::new(vec![reply("Hello!", Vec::new())]),
        config(0),
        "sys",
        Vec::new(),
    );
    let result = rig.runner.run(&turn, agent).await.unwrap();
    assert_eq!(result.outcome, TurnOutcome::Cancelled);
    assert_eq!(result.response, STOPPED_RESPONSE);
    let handle = rig.runner.manager.get(&result.agent_id).unwrap();
    assert_eq!(handle.status(), AgentStatus::Stopped);
    let events = rig.events();
    let done: Vec<_> = events
        .iter()
        .filter(|e| e.kind() == "agent.completed")
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].event.payload["status"], "stopped");
    let node = events
        .iter()
        .find(|e| e.kind() == "swarm.node_completed")
        .unwrap();
    assert_eq!(node.event.payload["status"], "cancelled");
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event.payload["agentEvent"] == "complete")
            .count(),
        1
    );
}

#[test]
fn idle_agents_hold_their_slot_until_they_finish() {
    let m = AgentManager::new(2);
    let a = m.spawn(SpawnOptions::default()).unwrap();
    let b = m.spawn(SpawnOptions::default()).unwrap();
    assert_eq!(
        m.spawn(SpawnOptions::default()).unwrap_err().to_string(),
        "Maximum concurrent agents (2) reached"
    );
    assert_eq!(m.free_lane_slots(), 0);
    a.start();
    b.start();
    assert_eq!(m.running_count(), 2);
    assert!(m.spawn(SpawnOptions::default()).is_err());
    a.stop("system_stop");
    let c = m.spawn(SpawnOptions::default()).unwrap();
    assert!(m.spawn(SpawnOptions::default()).is_err());
    c.start();
    assert_eq!(m.running_count(), 2);
}
