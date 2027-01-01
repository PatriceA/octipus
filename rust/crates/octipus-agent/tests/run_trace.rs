//! What a run leaves in the turn's log: the compact steps, and a full trace
//! whose requests replay to the messages the model received.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use octipus_agent::trajectories::trace::{
    FinishedTrace, RunInfo, TraceHost, TraceRun, TraceScope, TraceTurn,
};
use octipus_agent::trajectories::{
    Mask, MaskHost, Outcome, RecorderOptions, RunLog, TrajectoryRecorder, TurnLog,
};
use octipus_agent::{Agent, ChatModel, LoopConfig, Tool};
use octipus_core::{ClassifiedError, FailoverReason, RecoveryAction};
use octipus_models::{Completion, Message, Request, ToolCall, ToolSpec, Usage};
use serde_json::{Value, json};

type Reply = Result<Completion, ClassifiedError>;

/// Pops scripted replies and keeps every request. A request without tools
/// that the script does not expect is a compaction summary.
#[derive(Clone, Default)]
struct Model {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Model {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies: Arc::new(Mutex::new(replies.into())),
            requests: Arc::default(),
        }
    }
}

impl ChatModel for Model {
    async fn complete(&self, req: &Request) -> Reply {
        if req.tools.is_empty() {
            return Ok(answer("SUMMARY", vec![]));
        }
        self.requests.lock().unwrap().push(req.clone());
        self.replies.lock().unwrap().pop_front().unwrap()
    }
}

fn answer(text: &str, calls: Vec<(&str, &str, Value)>) -> Completion {
    Completion {
        content: text.into(),
        tool_calls: calls
            .into_iter()
            .map(|(id, name, arguments)| ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            })
            .collect(),
        finish_reason: "stop".into(),
        usage: Usage {
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            available: true,
            ..Usage::default()
        },
        model: "served-model".into(),
        request_id: None,
        latency_ms: 1,
        reasoning_content: Some("thinking".into()),
        provider_raw: None,
    }
}

fn error(reason: FailoverReason, message: &str) -> Reply {
    Err(ClassifiedError::new(
        reason,
        RecoveryAction::RetryNow,
        message,
    ))
}

fn tool(name: &str, out: Result<String, String>) -> Tool {
    Tool::new(
        ToolSpec {
            name: name.into(),
            description: format!("{name} for a@b.de"),
            parameters: json!({"type": "object", "properties": {"n": {"type": "integer", "maximum": 10_000_000_000_u64}}}),
            strict: false,
        },
        move |_| {
            let out = out.clone();
            async move { out }
        },
    )
}

fn agent(model: &Model, window: usize, tools: Vec<Tool>) -> Agent<Model> {
    Agent::new(
        model.clone(),
        LoopConfig {
            model: "m".into(),
            max_iterations: 50,
            context_window: window,
            max_token_budget: 0,
            tool_output_soft_cap: 1000,
            retry_backoff: Duration::from_millis(1),
        },
        "sys",
        tools,
    )
}

fn info() -> RunInfo {
    RunInfo {
        agent_id: "agent".into(),
        parent_agent_id: None,
        role: "general".into(),
        model_name: "m".into(),
        model_id: "m-id".into(),
        provider: "openai".into(),
    }
}

fn turn() -> TraceTurn {
    TraceTurn {
        root_session_id: "session".into(),
        user_id: "user".into(),
        workspace_id: "ws".into(),
        channel: Some("api".into()),
        workspace_root: "/nowhere".into(),
    }
}

/// Keeps what is stored, as it would be written with `mask`.
struct Scope {
    limit: usize,
    stored: Mutex<Vec<(FinishedTrace, Vec<Value>)>>,
    mask: fn(&str) -> String,
}

/// The test's handle on the scope the log holds.
struct Shared(Arc<Scope>);

impl TraceScope for Shared {
    fn limit(&self) -> usize {
        self.0.limit
    }
    fn store(&self, trace: FinishedTrace) -> BoxFuture<'static, Option<String>> {
        let text = trace.to_jsonl(&turn(), "1.2.3", None, None, &self.0.mask);
        let lines = String::from_utf8(text)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        self.0.stored.lock().unwrap().push((trace, lines));
        async { Some("path".to_owned()) }.boxed()
    }
    fn discard(&self) {
        self.0.stored.lock().unwrap().clear();
    }
}

fn scope(limit: usize, mask: fn(&str) -> String) -> (Arc<Scope>, Arc<TurnLog>) {
    let scope = Arc::new(Scope {
        limit,
        stored: Mutex::default(),
        mask,
    });
    let log = Arc::new(TurnLog::new(Some(Arc::new(Shared(Arc::clone(&scope))))));
    (scope, log)
}

/// A message in the trace's own form.
fn traced(m: &Message) -> Value {
    let mut v = json!({"role": m.role.as_str(), "content": m.content});
    if !m.tool_calls.is_empty() {
        v["toolCalls"] = m
            .tool_calls
            .iter()
            .map(|c| json!({"id": c.id, "name": c.name, "arguments": c.arguments}))
            .collect();
    }
    for (key, value) in [
        ("toolCallId", &m.tool_call_id),
        ("toolName", &m.name),
        ("reasoning", &m.reasoning_content),
    ] {
        if let Some(s) = value {
            v[key] = json!(s);
        }
    }
    v
}

/// The message list of every request, rebuilt from the `request` lines.
fn replay(lines: &[Value]) -> Vec<Vec<Value>> {
    let mut list: Vec<Value> = Vec::new();
    lines
        .iter()
        .filter(|l| l["type"] == "request")
        .map(|l| {
            if l["reset"] == true {
                list.clear();
            }
            list.extend(l["messages"].as_array().unwrap().iter().cloned());
            list.clone()
        })
        .collect()
}

/// Run `prompts` on one traced agent; the trace's lines.
async fn traced_run(model: &Model, window: usize, tools: Vec<Tool>, prompt: &str) -> Vec<Value> {
    let (scope, log) = scope(usize::MAX, str::to_owned);
    let mut trace: TraceRun = log.open_trace(info()).unwrap();
    let mut agent = agent(model, window, tools).with_log(RunLog::new(log, Some(&trace)));
    let out = agent.run(prompt).await.unwrap();
    trace.settle(Outcome::Success, out.text);
    trace.store().await;
    let stored = scope.stored.lock().unwrap();
    stored[0].1.clone()
}

fn assert_replays(lines: &[Value], model: &Model) {
    let sent: Vec<Vec<Value>> = model
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.messages.iter().map(traced).collect())
        .collect();
    assert_eq!(replay(lines), sent);
}

#[tokio::test]
async fn a_trace_replays_to_what_the_model_received() {
    let model = Model::new(vec![
        Ok(answer("", vec![("c1", "look", json!({"n": 1}))])),
        error(FailoverReason::ProviderDown, "503 overloaded"),
        Ok(answer("done", vec![])),
    ]);
    let lines = traced_run(&model, 128_000, vec![tool("look", Ok("seen".into()))], "go").await;
    assert_replays(&lines, &model);
    let kinds: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "header", "tools", "request", "response", "request", "error", "request", "response",
            "footer"
        ]
    );
    assert_eq!(
        lines[0]["model"],
        json!({"name": "m", "modelId": "m-id", "provider": "openai", "adapter": null})
    );
    assert_eq!(lines[0]["parentAgentId"], Value::Null);
    assert_eq!(lines[0]["octipusVersion"], "1.2.3");
    // The retry asks the same again: nothing new, nothing edited.
    assert_eq!(
        (&lines[4]["reset"], &lines[6]["reset"]),
        (&json!(false), &json!(false))
    );
    assert_eq!(lines[6]["messages"], json!([]));
    assert_eq!(lines[4]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        lines[3]["toolCalls"],
        json!([{"id": "c1", "name": "look", "arguments": {"n": 1}}])
    );
    assert_eq!(
        lines[3]["usage"],
        json!({"inputTokens": 10, "outputTokens": 2})
    );
    assert_eq!(lines[3]["reasoning"], "thinking");
    for l in lines.iter().filter(|l| l["type"] == "request") {
        assert_eq!(l["toolsHash"], lines[1]["hash"]);
    }
    assert_eq!(lines[8]["outcome"], "success");
    assert_eq!(lines[8]["finalResponse"], "done");
}

#[tokio::test]
async fn a_trace_replays_across_compaction_and_output_truncation() {
    let big = "word ".repeat(3000);
    let mut replies: Vec<Reply> = (0..12)
        .map(|_| Ok(answer("", vec![("c", "look", json!({}))])))
        .collect();
    // The overflow truncates every tool output and compacts.
    replies.push(error(FailoverReason::ContextTooBig, "too long"));
    replies.push(Ok(answer("done", vec![])));
    let model = Model::new(replies);
    let lines = traced_run(&model, 40_000, vec![tool("look", Ok(big))], "go").await;
    assert_replays(&lines, &model);
    let requests: Vec<&Value> = lines.iter().filter(|l| l["type"] == "request").collect();
    let resets = requests.iter().filter(|l| l["reset"] == true).count();
    assert!(resets > 2 && resets < requests.len(), "{resets}");
    let sent = Value::from(replay(&lines).concat()).to_string();
    assert!(sent.contains("SUMMARY"), "compacted");
    assert!(sent.contains("truncated"), "tool output truncated");
}

#[tokio::test]
async fn every_string_is_masked_and_the_json_stays_valid() {
    fn mask(s: &str) -> String {
        s.replace("se\"cret\nkey", "[X]")
            .replace("call-7", "[ID]")
            .replace("4242", "[N]")
    }
    let secret = "se\"cret\nkey";
    let model = Model::new(vec![
        Ok(answer(
            secret,
            vec![(
                "call-7",
                "look",
                json!({"a": [{"b": secret, secret: 4242, "ok": 7}]}),
            )],
        )),
        Ok(answer(secret, vec![("c8", "look", json!([secret]))])),
        error(FailoverReason::ProviderDown, &format!("503 {secret}")),
        Ok(answer(&format!("bye {secret}"), vec![])),
    ]);
    let (scope, log) = scope(usize::MAX, mask);
    let mut trace = log.open_trace(info()).unwrap();
    let mut agent = agent(&model, 128_000, vec![tool("look", Ok(secret.into()))])
        .with_log(RunLog::new(log, Some(&trace)));
    let out = agent.run(secret).await.unwrap();
    trace.settle(Outcome::Success, out.text);
    trace.store().await;
    let stored = scope.stored.lock().unwrap();
    let lines = &stored[0].1;
    let all = Value::from(lines.clone()).to_string();
    for leak in ["cret", "call-7", "4242"] {
        assert!(!all.contains(leak), "{leak}: {all}");
    }
    let first = &lines.iter().find(|l| l["type"] == "response").unwrap()["toolCalls"][0];
    assert_eq!(
        first["arguments"],
        json!({"a": [{"b": "[X]", "[X]": "[N]", "ok": 7}]})
    );
    // The masked call id still joins the call and its result.
    let last = replay(lines).pop().unwrap();
    let result = last.iter().find(|m| m["role"] == "tool").unwrap();
    assert_eq!(result["toolCallId"], first["id"]);
    assert_eq!(result["content"], "[X]");
    // Arguments are always an object.
    assert!(
        all.contains(r#""arguments":{"_arguments":["[X]"]}"#),
        "{all}"
    );
    assert_eq!(lines.last().unwrap()["finalResponse"], "bye [X]");
}

#[tokio::test]
async fn a_run_over_the_limit_keeps_nothing() {
    let model = Model::new(vec![
        Ok(answer("", vec![("c1", "look", json!({}))])),
        Ok(answer("done", vec![])),
    ]);
    let (scope, log) = scope(10_000, str::to_owned);
    let trace = log.open_trace(info()).unwrap();
    let mut agent = agent(&model, 128_000, vec![tool("look", Ok("x".repeat(20_000)))])
        .with_log(RunLog::new(log, Some(&trace)));
    agent.run("go").await.unwrap();
    // Dropped without an outcome, as when the turn's future is dropped.
    drop(trace);
    let stored = scope.stored.lock().unwrap();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].0.too_large);
    assert_eq!(stored[0].0.outcome, Outcome::Cancelled);
    assert_eq!(stored[0].1.len(), 2, "no step was kept");
}

#[tokio::test]
async fn a_run_without_a_model_call_or_on_a_cli_is_not_stored() {
    let (scope, log) = scope(usize::MAX, str::to_owned);
    drop(log.open_trace(info()).unwrap());
    let cli = RunInfo {
        provider: "cli".into(),
        ..info()
    };
    assert!(log.open_trace(cli).is_none());
    assert!(scope.stored.lock().unwrap().is_empty());
}

fn recorder(content_storage_off: bool) -> (tempfile::TempDir, TrajectoryRecorder) {
    let dir = tempfile::tempdir().unwrap();
    let options = RecorderOptions {
        root_session_id: "session".into(),
        user_id: "user".into(),
        user_message: "go".into(),
        channel: None,
        workspace_id: Some("ws".into()),
        workspace_root: dir.path().to_path_buf(),
        content_storage_off,
    };
    let no_secrets: MaskHost =
        Arc::new(|_, _| Box::pin(async { Some(Arc::new(str::to_owned) as Mask) }));
    (dir, TrajectoryRecorder::new(options, no_secrets))
}

async fn closed_db() -> sqlx::PgPool {
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/unused")
        .unwrap();
    db.close().await;
    db
}

#[tokio::test]
async fn the_compact_record_lists_steps_tokens_and_models_without_content() {
    let model = Model::new(vec![
        Ok(answer(
            "",
            vec![
                ("c1", "look", json!({"path": "PRIVATE"})),
                ("c2", "fails", json!({})),
                ("c3", "missing", json!({})),
                ("c4", "look {\"path\": \"PRIVATE\"}", json!({})),
            ],
        )),
        error(FailoverReason::ProviderDown, "503 PRIVATE"),
        Ok(answer("done", vec![])),
    ]);
    let (_dir, mut rec) = recorder(false);
    let (_, log) = rec.start_root(info()).unwrap();
    let mut agent = agent(
        &model,
        128_000,
        vec![
            tool("look", Ok("PRIVATE".into())),
            tool("fails", Err("PRIVATE".into())),
        ],
    )
    .with_log(log);
    agent.run("go").await.unwrap();
    let record = rec
        .finalize(&closed_db().await, "done", Outcome::Success, None)
        .await
        .unwrap();
    let steps = record["steps"].as_array().unwrap();
    let short: Vec<(&str, &str, &str)> = steps
        .iter()
        .map(|s| {
            (
                s["kind"].as_str().unwrap(),
                s["model"].as_str().or(s["tool"].as_str()).unwrap(),
                s["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        short,
        [
            ("llm_call", "served-model", "ok"),
            ("tool_call", "look", "ok"),
            ("tool_call", "fails", "error"),
            ("tool_call", "unknown", "error"),
            ("tool_call", "unknown", "error"),
            ("llm_call", "m", "error"),
            ("llm_call", "served-model", "ok"),
        ]
    );
    assert_eq!(steps[0]["tokensIn"], 10);
    assert_eq!(steps[0]["tokensOut"], 2);
    // What nobody reported is unknown, never zero.
    for key in [
        "cachedTokens",
        "costUsd",
        "servedBy",
        "timeToFirstTokenMs",
        "generationMs",
    ] {
        assert_eq!(steps[0].get(key), Some(&json!(null)), "{key}");
    }
    assert_eq!(steps[0]["provider"], info().provider);
    // The place in the batch and the class of a failure, and no id for a
    // name the model made up.
    assert_eq!(steps[1]["operationId"], "c1");
    assert_eq!(
        (&steps[2]["batchIndex"], &steps[2]["batchSize"]),
        (&json!(1), &json!(4))
    );
    assert_eq!(steps[2]["errorClass"], "other");
    assert!(steps[1].get("errorClass").is_none());
    assert_eq!(steps[3]["errorClass"], "invalid_reference");
    assert!(steps[3]["operationId"].is_null());
    assert_eq!(record["runtime"]["variants"], json!([]));
    assert!(steps[0]["durationMs"].is_u64() && steps[1]["durationMs"].is_u64());
    assert!(steps[0]["timestamp"].is_string());
    assert!(steps[5].get("tokensIn").is_none());
    assert_eq!(record["totalTokens"], 24);
    assert_eq!(record["modelsUsed"], json!(["served-model", "m"]));
    assert!(record.get("trace").is_none() && record.get("verification").is_none());
    assert!(!record.to_string().contains("PRIVATE"), "{record}");
}

#[tokio::test]
async fn the_host_is_not_asked_when_the_session_stores_no_content() {
    let asked = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&asked);
    let host: TraceHost = Arc::new(move |_| {
        *seen.lock().unwrap() += 1;
        async { None }.boxed()
    });
    let (_a, mut off) = recorder(true);
    off.admit(&host).await;
    assert!(off.start_root(info()).is_none());
    assert_eq!(*asked.lock().unwrap(), 0);
    let (_b, mut on) = recorder(false);
    on.admit(&host).await;
    assert_eq!(*asked.lock().unwrap(), 1);
}
