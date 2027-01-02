//! CLI agent run-layer parity: each scenario, recorded from Node's own
//! `CLIAgentWorker.run` (the real worker with its repositories, tool executor,
//! detached-child manager and bridge server mocked), runs through
//! [`octipus_tools::cli_agent::CliAgentRun`] with a host that mirrors those
//! mocks, both against the fake vendor CLI (`tests/fake-cli-worker.sh`). The
//! traces must be equal: the run's outcome, every agent event in order, what
//! each spawned CLI saw (argv with the bridge guidance and run-context block,
//! environment, stdin), bridged tool calls and their responses, the stored
//! vendor sessions, the terminal records (audit, agent status, task recording),
//! detached-child and inline-UI calls, the worker's final state and the
//! worker-level side-effect counters.
//!
//! Scenarios: follow-up turns after late plan feedback, Codex guidance
//! acknowledgement by id, unacknowledged Codex guidance and its follow-ups, the
//! auto-collect merge turn, the approval-wait timeout and the inline-UI repair
//! round, approval refusal delivery and terminal executor faults, executor
//! cancellation on stop, the active-time budget (approval pauses excluded,
//! exhaustion) and Codex's live context reading.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_agent::swarm::{ChildKind, ChildResult, ChildStatus};
use octipus_tools::cli_agent::agent_run::{
    HistoryLoad, PendingDetached, PermissionRun, ToolFault, ToolOutcome,
};
use octipus_tools::cli_agent::args::{CliSettings, McpLaunch};
use octipus_tools::cli_agent::bridge::{BridgeOptions, ExecuteFn};
use octipus_tools::cli_agent::worker::{
    ContextRow, Cursor, Message, QuotaStatus, ResolvedSettings, ToolDef, empty_counters,
};
use octipus_tools::cli_agent::{
    CliAgentRun, PermissionFn, RunBridge, RunHost, RunSetup, WorkerHost, WorkerSetup,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-agent-run.json")
}

/// Rust scenario runs share the process-wide session claims and skill cache.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const INIT: &str =
    r#"{"type":"system","subtype":"init","session_id":"vendor-1","model":"claude-x"}"#;
const GROK_INIT: &str = r#"{"type":"system","subtype":"init","session_id":"g-1","model":"grok-code-fast","tools":["search_tool","use_tool","octipus__notes"],"mcp_servers":[{"name":"octipus","status":"connected"}]}"#;
const TEST_PATH: &str = "/usr/bin:/bin";
const SKILL_INDEX: &str = "Available skills (call `get_skill` with the id to load the full spec):\n- `s1` **Testing** — Write tests first.";

fn ok_result(text: &str) -> String {
    json!({ "type": "result", "subtype": "success", "result": text, "num_turns": 1,
        "usage": { "input_tokens": 12, "output_tokens": 5, "cache_read_input_tokens": 3 } })
    .to_string()
}

fn assistant(id: &str, text: &str) -> String {
    json!({ "type": "assistant", "message": { "id": id, "content": [{ "type": "text", "text": text }],
        "usage": { "input_tokens": 12, "output_tokens": 5, "cache_read_input_tokens": 3 } } }).to_string()
}

fn ok_spawn(text: &str) -> Value {
    json!([
        "@read",
        INIT,
        assistant("m1", text),
        ok_result(text),
        "@exit 0"
    ])
}

/// A Claude turn that runs `echo <marker>` through Bash.
fn bash_use(marker: &str) -> String {
    json!({ "type": "assistant", "message": { "id": "u1", "content": [
        { "type": "tool_use", "id": "t9", "name": "Bash", "input": { "command": format!("echo {marker}") } }] } })
    .to_string()
}

/// A Codex process over its app-server, for `fake-cli-worker.sh`: it answers
/// requests 1, 2 and 3 in the order Octipus sends them, opens `thread`, plays
/// `turn` (notifications of turn `t1`, answers, or fake directives such as
/// `@wait`),
/// then reports 40 input tokens (10 cached) and 7 output and ends the turn.
pub(crate) fn codex_app_spawn(thread: &str, turn: &[Value]) -> Vec<String> {
    let note = |method: &str, params: &Value| {
        let mut params = params.clone();
        params["threadId"] = json!(thread);
        json!({ "method": method, "params": params }).to_string()
    };
    let tokens = json!({ "inputTokens": 40, "cachedInputTokens": 10, "outputTokens": 7 });
    let mut lines: Vec<String> = vec![
        "@read".into(),
        json!({ "id": 1, "result": {} }).to_string(),
        "@read".into(),
        "@read".into(),
        json!({ "id": 2, "result": { "thread": { "id": thread } } }).to_string(),
        "@read".into(),
        json!({ "id": 3, "result": { "turn": { "id": "t1" } } }).to_string(),
        // Best-effort account/rateLimits/read. No `turn/started`: Node's
        // recorded `codex exec` lines had no `turn.started` either.
        "@read".into(),
    ];
    lines.extend(turn.iter().map(|l| match l.as_str() {
        Some(directive) => directive.to_owned(),
        None => match l["method"].as_str() {
            Some(method) => note(method, &l["params"]),
            None => l.to_string(),
        },
    }));
    lines.extend([
        note(
            "thread/tokenUsage/updated",
            &json!({ "turnId": "t1", "tokenUsage": { "total": tokens, "last": tokens } }),
        ),
        note(
            "turn/completed",
            &json!({ "turn": { "id": "t1", "status": "completed" } }),
        ),
        "@exit 0".into(),
    ]);
    lines
}

/// A reasoning summary of turn `t1` over the app-server.
pub(crate) fn codex_app_thought(text: &str) -> Value {
    json!({ "method": "item/completed", "params": { "turnId": "t1",
        "item": { "type": "reasoning", "id": "r1", "summary": [text], "content": [] } } })
}

/// Node recorded these Codex cases over `codex exec`, which was removed on
/// 2026-12-29. They now run over the app-server; everything but the launch
/// (the command line, what went to stdin, the prompt dump) is still compared
/// with Node's trace. `cli_agent_lifecycle` tests the app-server launch.
const EXEC_RECORDED: [&str; 1] = ["codex-live-context"];

/// Drops the launch from a trace of an [`EXEC_RECORDED`] case: the command
/// line and stdin of each spawn, and the dump sections that show them. The
/// prompts in the dumps do not depend on the transport and stay.
pub(crate) fn exec_launch_dropped(trace: &mut Value) {
    for dump in trace["log"]["dumps"].as_array_mut().into_iter().flatten() {
        if let Some(body) = dump["body"].as_str() {
            let kept = body
                .find("\n\n## stdinPrompt")
                .or_else(|| body.find("\n\n## CLI args"))
                .map_or(body, |at| &body[..at]);
            dump["body"] = json!(kept);
        }
    }
    for spawn in trace["spawns"].as_array_mut().into_iter().flatten() {
        if let Some(spawn) = spawn.as_object_mut() {
            spawn.remove("argv");
            spawn.remove("stdin");
        }
    }
}

/// The live-context scenario's Codex thread and its rollout log, under the root.
const CODEX_THREAD: &str = "6f1c2a1e-1111-4222-8333-444455556666";
const CODEX_LOG: &str = "home/.codex/sessions/2026/12/04/rollout-2026-12-04T10-00-00-6f1c2a1e-1111-4222-8333-444455556666.jsonl";

fn token_count(at: &str, input: u64, output: u64) -> String {
    json!({ "type": "event_msg", "timestamp": at, "payload": { "type": "token_count", "info": {
        "last_token_usage": { "input_tokens": input, "output_tokens": output }, "model_context_window": 200_000 } } })
    .to_string()
}

fn scenarios() -> Vec<Value> {
    let notes = json!({ "name": "notes", "description": "Take notes.", "parameters": { "type": "object", "properties": { "text": { "type": "string" } } } });
    let claude = |name: &str, extra: Value| {
        let mut base = json!({ "name": name, "model": "cli/claude-code", "root": false, "settings": {},
            "systemMessages": ["You are a test agent."], "tools": [notes], "userMessage": "Do the task." });
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    };
    let codex = |name: &str, extra: Value| {
        let mut base = json!({ "name": name, "model": "cli/codex", "root": false, "settings": {},
            "systemMessages": ["Codex agent."], "tools": [notes], "userMessage": "Do the task.",
            "codexMcp": [], "codexInfo": {} });
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    };
    let live_context = codex_app_spawn(
        CODEX_THREAD,
        &[
            codex_app_thought("ctx-marker"),
            json!("@wait go"),
            json!({ "method": "item/completed", "params": { "turnId": "t1",
                "item": { "type": "agentMessage", "id": "a1", "text": "Context read." } } }),
        ],
    );
    vec![
        // Pending plan feedback after the CLI finished: two bounded follow-up
        // turns, then the item is reported unhandled.
        claude(
            "late-feedback-followups",
            json!({
            "tools": [notes, { "name": "update_work_plan", "description": "Update the plan.", "parameters": { "type": "object", "properties": {} } }],
            "workPlan": { "revision": 2, "current": { "id": "plan-1", "kind": "execution", "title": "Plan", "goal": "Ship",
                "steps": [{ "id": "s1", "title": "Step", "status": "working", "evidence": "x" }],
                "feedback": [{ "id": "f1", "status": "pending", "text": "Please add tests." }, { "id": "f0", "status": "applied", "text": "Old." }] } },
            "spawns": [ok_spawn("First pass."), ok_spawn("Handled feedback."), ok_spawn("Handled again.")] }),
        ),
        // A detached child the CLI never collected: auto-collected, one merge turn.
        claude(
            "auto-collect-merge",
            json!({
            "detached": [{ "childId": "c-1", "topic": "research" }],
            "collected": [{ "nodeId": "node-1", "kind": "subagent", "status": "ok", "output": "Child found X.", "usedTokens": 12, "durationMs": 0 }],
            "nativeCounters": { "toolCalls": 2, "filesChanged": 0, "commandsRun": 0, "approvalsRequired": 1, "approvalsDenied": 0,
                "autoApproved": 0, "permissionDenials": 0, "toolErrors": 0, "byName": { "notes": 2 } },
            "spawns": [ok_spawn("Parent answer."), ok_spawn("Merged answer.")] }),
        ),
        // A tool call waits on a human past the approval timeout: the run fails, naming the request.
        claude(
            "approval-timeout",
            json!({ "approvalTimeoutMs": 300,
            "triggers": [{ "when": "approval-marker", "approval": "wait", "requestId": "0b5c2a1e-1111-4222-8333-444455556666" }],
            "spawns": [["@read", INIT, json!({ "type": "assistant", "message": { "id": "u1", "content": [
                    { "type": "tool_use", "id": "t9", "name": "Bash", "input": { "command": "echo approval-marker" } }] } }).to_string(),
                "@hang"]] }),
        ),
        // Approval refusals must reach the CLI as an explicit isError result,
        // even though the executor fault makes the whole run fail.
        claude(
            "approval-refusal-flushed",
            json!({
            "toolFaults": { "notes": { "approval": true, "message": "Owner refused this action." } },
            "triggers": [{ "when": "refusal-marker", "touch": "go", "bridge": [
                { "name": "notes", "args": { "text": "must not execute" } }] }],
            "spawns": [["@read", INIT, json!({ "type": "assistant", "message": { "id": "u1", "content": [{ "type": "tool_use", "id": "t9", "name": "Bash", "input": { "command": "echo refusal-marker" } }] } }).to_string(), "@wait go",
                ok_result("CLI received refusal."), "@exit 0"]] }),
        ),
        // An ordinary executor fault takes the terminal error path instead
        // of masquerading as a delivered approval refusal.
        claude(
            "executor-fault-stops-run",
            json!({
            "toolFaults": { "notes": { "approval": false, "message": "Executor unavailable." } },
            "triggers": [{ "when": "fault-marker", "bridge": [
                { "name": "notes", "args": { "text": "must not execute" } }] }],
            "spawns": [["@read", INIT, json!({ "type": "assistant", "message": { "id": "u1", "content": [{ "type": "tool_use", "id": "t9", "name": "Bash", "input": { "command": "echo fault-marker" } }] } }).to_string(), "@hang"]] }),
        ),
        // Stop while a slow tool runs: the executor's abort signal cancels
        // it, so its effect never lands after the run returns.
        claude(
            "stop-cancels-active-tool",
            json!({
            "toolDelays": { "notes": 3000 },
            "triggers": [{ "when": "slow-marker", "stopAfterMs": 200, "bridge": [
                { "name": "notes", "args": { "text": "slow" } }] }],
            "spawns": [["@read", INIT, bash_use("slow-marker"), "@hang"]] }),
        ),
        // An approval pause longer than the whole timeout: paused time is
        // not active work, so the run survives it.
        claude(
            "approval-pause-keeps-active-budget",
            json!({ "timeoutMs": 1000,
            "triggers": [{ "when": "pause-marker", "approval": "wait", "requestId": "0b5c2a1e-1111-4222-8333-777788889999",
                "resolveAfterMs": 1700, "touch": "go" }],
            "spawns": [["@read", INIT, bash_use("pause-marker"), "@wait go",
                ok_result("Survived approval pause."), "@exit 0"]] }),
        ),
        // Active work past the timeout ends the run. Long enough for the CLI
        // to start on a busy machine; Node's recording had 600 ms.
        claude(
            "active-budget-exhausted",
            json!({ "timeoutMs": 5000, "spawns": [["@read", INIT, "@hang"]] }),
        ),
        // Codex live context: read when the thread starts, every 5 s while
        // it runs (the log grows meanwhile) and once more at exit.
        codex(
            "codex-live-context",
            json!({
            "codexLog": [
                json!({ "type": "turn_context", "payload": { "model": "gpt-5-codex", "effort": "high" } }).to_string(),
                token_count("2026-12-04T10:00:00.000Z", 100, 10)],
            "triggers": [{ "when": "ctx-marker", "touch": "go", "sleepMs": 4500, "append": { "afterMs": 1500,
                "path": format!("../{CODEX_LOG}"), "line": token_count("2026-12-04T10:00:05.000Z", 400, 20) } }],
            "spawns": [live_context] }),
        ),
        // A root reply whose interactive answer cannot be shown: one repair
        // turn on the resumed session, then the blocks are stored.
        claude(
            "inline-ui-repair",
            json!({ "root": true, "inlineUiOffered": true, "userMessage": "Show the options.",
            "spawns": [ok_spawn("Pick one: ```octi-ui broken```"), ok_spawn("Pick one: [ui-ok]")] }),
        ),
    ]
}

/// Lays out one scenario's fake CLI: bin/, spawns/N.txt, codex-mcp.json, work/.
fn prepare(root: &Path, s: &Value) {
    let dir = root.join(s["name"].as_str().unwrap());
    let _ = fs::remove_dir_all(&dir);
    for d in ["bin", "spawns", "out", "work"] {
        fs::create_dir_all(dir.join(d)).unwrap();
    }
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-cli-worker.sh");
    for b in ["claude", "codex", "agy", "copilot", "grok"] {
        std::os::unix::fs::symlink(&fake, dir.join("bin").join(b)).unwrap();
    }
    for (i, spawn) in s["spawns"].as_array().unwrap().iter().enumerate() {
        let lines: Vec<&str> = spawn
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap())
            .collect();
        fs::write(
            dir.join("spawns").join(format!("{}.txt", i + 1)),
            lines.join("\n") + "\n",
        )
        .unwrap();
    }
    if let Some(lines) = s.get("codexLog") {
        // The thread's rollout log under the run's HOME (shared by every scenario).
        let log = root.join(CODEX_LOG);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let lines: Vec<&str> = lines
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap())
            .collect();
        fs::write(log, lines.join("\n") + "\n").unwrap();
    }
    fs::write(
        dir.join("codex-mcp.json"),
        s.get("codexMcp").cloned().unwrap_or(json!([])).to_string(),
    )
    .unwrap();
}

/// What each spawn of the fake saw.
fn spawns(dir: &Path) -> Value {
    let count: usize =
        fs::read_to_string(dir.join("count")).map_or(0, |c| c.trim().parse().unwrap());
    Value::Array(
        (1..=count)
            .map(|n| {
                let out = dir.join("out").join(n.to_string());
                let read = |f: &str| fs::read_to_string(out.join(f)).unwrap_or_else(|_| "<missing>".into());
                let argv: Vec<String> = read("argv").split('\0').filter(|a| !a.is_empty()).map(str::to_owned).collect();
                json!({ "argv": argv, "cwd": read("cwd").trim_end(), "env": read("env").lines().collect::<Vec<_>>(), "stdin": read("stdin") })
            })
            .collect(),
    )
}

fn process_env(root: &Path, scenario: &str) -> Vec<(String, String)> {
    vec![
        (
            "PATH".into(),
            format!(
                "{}:{}:{TEST_PATH}",
                root.join(scenario).join("bin").display(),
                root.join("runtime/bin").display()
            ),
        ),
        (
            "HOME".into(),
            root.join("home").to_string_lossy().into_owned(),
        ),
        (
            "TMPDIR".into(),
            root.join("tmp").to_string_lossy().into_owned(),
        ),
        ("NODE_ENV".into(), "test".into()),
        ("LOG_LEVEL".into(), "fatal".into()),
    ]
}

/// The paths both sides print: Node's binary, the bridge entry and its helper.
struct Paths {
    node: String,
    entry: String,
    helper: String,
}

type Log = Arc<Mutex<Map<String, Value>>>;

fn push(log: &Log, key: &str, value: Value) {
    log.lock()
        .unwrap()
        .entry(key.to_owned())
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .unwrap()
        .push(value);
}

fn without_duration(mut v: Value) -> Value {
    v.as_object_mut().unwrap().shift_remove("durationMs");
    v
}

struct FakeBridge {
    s: Value,
    log: Log,
}

impl RunBridge for FakeBridge {
    fn url(&self) -> String {
        "http://127.0.0.1:4555".into()
    }
    fn key(&self) -> String {
        "cap-key".into()
    }
    fn tool_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn set_approval_waiting(&self, waiting: bool) {
        push(&self.log, "bridge", json!({ "approvalWaiting": waiting }));
    }
    fn end_approval_wait(&self, reason: &str) -> bool {
        push(&self.log, "bridge", json!({ "endApprovalWait": reason }));
        self.s["bridgeEndsWait"] == json!(true)
    }
    fn close(&self) -> BoxFuture<'_, ()> {
        push(&self.log, "bridge", json!("closed"));
        Box::pin(async {})
    }
}

/// The Rust host: the same behaviour as the peer's mocks.
struct Host {
    me: Weak<Host>,
    s: Value,
    root: PathBuf,
    sessions: Mutex<Value>,
    log: Log,
    events: Mutex<Vec<Value>>,
    triggers: Mutex<Vec<Value>>,
    actions: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    run: Mutex<Weak<CliAgentRun>>,
    execute: Mutex<Option<ExecuteFn>>,
    pending: Mutex<Vec<Value>>,
    notices: Mutex<Vec<String>>,
    /// The conversation is protected: from the call of the tool `riseIn` on.
    protected: AtomicBool,
}

impl Host {
    fn run(&self) -> Option<Arc<CliAgentRun>> {
        self.run.lock().unwrap().upgrade()
    }
}

async fn act(host: Arc<Host>, t: Value) {
    let Some(run) = host.run() else { return };
    if let Some(m) = t["steer"].as_str() {
        let _ = run.steer(Message::user(m));
    }
    if t["stop"] == json!(true) {
        run.stop();
    }
    if let Some(a) = t["approval"].as_str() {
        run.approval_wait_changed(a == "wait", t["requestId"].as_str().unwrap(), true);
    }
    if let Some(ms) = t["resolveAfterMs"].as_u64() {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        run.approval_wait_changed(false, t["requestId"].as_str().unwrap(), true);
    }
    if let Some(a) = t.get("append") {
        tokio::time::sleep(Duration::from_millis(a["afterMs"].as_u64().unwrap_or(0))).await;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(host.root.join(a["path"].as_str().unwrap()))
            .unwrap();
        std::io::Write::write_all(
            &mut f,
            format!("{}\n", a["line"].as_str().unwrap()).as_bytes(),
        )
        .unwrap();
    }
    if let Some(ms) = t["sleepMs"].as_u64() {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    if let Some(ms) = t["stopAfterMs"].as_u64() {
        let run = Arc::downgrade(&run);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            if let Some(run) = run.upgrade() {
                run.stop();
            }
        });
    }
    let execute = host.execute.lock().unwrap().clone();
    for call in t["bridge"].as_array().into_iter().flatten() {
        let name = call["name"].as_str().unwrap().to_owned();
        let args = call["args"].as_object().cloned().unwrap_or_default();
        match (execute.as_ref().unwrap())(name.clone(), args).await {
            Ok(result) => {
                push(
                    &host.log,
                    "bridgeCalls",
                    json!({ "name": name, "result": result }),
                );
            }
            Err(e) => push(
                &host.log,
                "bridgeCalls",
                json!({ "name": name, "error": e }),
            ),
        }
    }
    if let Some(f) = t["touch"].as_str() {
        fs::write(host.root.join(f), "").unwrap();
    }
}

impl WorkerHost for Host {
    fn cli_settings(&self) -> BoxFuture<'_, Result<ResolvedSettings, String>> {
        let settings: CliSettings = serde_json::from_value(self.s["settings"].clone()).unwrap();
        Box::pin(async move {
            Ok(ResolvedSettings {
                settings,
                model_name: Some("cli-row".into()),
                owner: None,
                provider_env: None,
            })
        })
    }
    fn quota_status(&self, _key: &str) -> BoxFuture<'_, Result<QuotaStatus, String>> {
        Box::pin(async { Ok(QuotaStatus::default()) })
    }
    fn mark_exhausted(
        &self,
        key: &str,
        resets_at: Option<String>,
    ) -> BoxFuture<'_, Result<(), String>> {
        push(
            &self.log,
            "quota",
            json!({ "key": key, "resetsAt": resets_at }),
        );
        Box::pin(async { Ok(()) })
    }
    fn session_context(&self, _session_id: &str) -> BoxFuture<'_, Result<Option<Value>, String>> {
        let ctx = self.sessions.lock().unwrap().clone();
        Box::pin(async move { Ok(Some(ctx)) })
    }
    fn set_cli_session(
        &self,
        _session_id: &str,
        key: &str,
        record: Option<Value>,
    ) -> BoxFuture<'_, Result<(), String>> {
        push(
            &self.log,
            "sessionWrites",
            json!({ "key": key, "record": record }),
        );
        let mut ctx = self.sessions.lock().unwrap();
        let generation = octipus_tools::cli_agent::session_store::session_generation(&ctx);
        let accept = record
            .as_ref()
            .is_none_or(|r| r["generation"].as_str() == Some(generation.as_str()));
        if accept {
            let map = ctx
                .as_object_mut()
                .unwrap()
                .entry("cliSessions")
                .or_insert_with(|| json!({}));
            match record {
                Some(r) => {
                    map[key] = r;
                }
                None => {
                    map.as_object_mut().unwrap().shift_remove(key);
                }
            }
        }
        Box::pin(async { Ok(()) })
    }
    fn context_messages(
        &self,
        _s: &str,
        _c: Option<&str>,
        _after: &Cursor,
        _g: &str,
    ) -> BoxFuture<'_, Result<Vec<ContextRow>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn merge_agent_metadata(
        &self,
        _agent_id: &str,
        patch: Value,
    ) -> BoxFuture<'_, Result<(), String>> {
        push(&self.log, "metadata", patch);
        Box::pin(async { Ok(()) })
    }
    fn record_usage(&self, record: Value, incomplete: bool) -> BoxFuture<'_, ()> {
        push(
            &self.log,
            "usage",
            json!({ "record": record, "incomplete": incomplete }),
        );
        Box::pin(async {})
    }
    fn redact(
        &self,
        stderr: String,
        run_error: Option<String>,
    ) -> BoxFuture<'_, Result<(String, Option<String>), String>> {
        Box::pin(async move { Ok((stderr, run_error)) })
    }
    fn runtime_env(
        &self,
        env: Vec<(String, String)>,
        _o: bool,
    ) -> BoxFuture<'_, Result<(Vec<(String, String)>, Vec<String>), String>> {
        Box::pin(async move { Ok((env, Vec::new())) })
    }
    fn build_caches(&self) -> Result<Option<(Vec<String>, Vec<(String, String)>)>, String> {
        Ok(Some((Vec::new(), Vec::new())))
    }
    fn cli_binary(&self, binary: &str) -> String {
        self.root
            .join("bin")
            .join(binary)
            .to_string_lossy()
            .into_owned()
    }
    fn codex_runtime_info(
        &self,
        _env: &Vec<(String, String)>,
        _cwd: &Path,
    ) -> BoxFuture<'_, Value> {
        let info = self.s.get("codexInfo").cloned().unwrap_or(json!({}));
        Box::pin(async move { info })
    }
    fn permission(&self) -> Option<PermissionFn> {
        Some(Arc::new(|event: Value| {
            Box::pin(async move {
                Ok(
                    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": event["request_id"],
                    "response": { "behavior": "deny", "message": "no" } } }),
                )
            })
        }))
    }
    fn observe_flow(&self, tool_id: &str, action: &str, args: Option<&Value>) {
        push(
            &self.log,
            "flow",
            json!({ "toolId": tool_id, "action": action, "args": args.cloned().unwrap_or(Value::Null) }),
        );
    }
    fn commentary(&self, text: String, generation: String) -> BoxFuture<'_, ()> {
        push(
            &self.log,
            "commentary",
            json!({ "text": text, "kind": "commentary", "generation": generation }),
        );
        Box::pin(async {})
    }
    fn prompt_dump(&self, file_name: &str, body: &str) {
        push(
            &self.log,
            "dumps",
            json!({ "name": file_name, "body": body }),
        );
    }
    fn emit(&self, kind: &str, data: Value) {
        let text = data.to_string();
        self.events
            .lock()
            .unwrap()
            .push(json!({ "type": kind, "data": data }));
        let fired = {
            let mut t = self.triggers.lock().unwrap();
            t.iter()
                .position(|x| text.contains(x["when"].as_str().unwrap()))
                .map(|at| t.remove(at))
        };
        if let Some(t) = fired
            && let Some(host) = self.me.upgrade()
        {
            self.actions
                .lock()
                .unwrap()
                .push(tokio::spawn(act(host, t)));
        }
    }
}

impl RunHost for Host {
    fn withheld(&self) -> BoxFuture<'_, Option<String>> {
        let protected = self.protected.load(Ordering::SeqCst);
        Box::pin(async move { protected.then(|| "It is protected.".to_owned()) })
    }
    fn session_access(&self) -> BoxFuture<'_, Result<Option<Value>, String>> {
        let ctx = self.sessions.lock().unwrap().clone();
        Box::pin(async move { Ok(Some(ctx)) })
    }
    fn history(&self) -> BoxFuture<'_, Result<HistoryLoad, String>> {
        let ctx = self.sessions.lock().unwrap().clone();
        Box::pin(async move {
            Ok(HistoryLoad {
                messages: Vec::new(),
                generation: octipus_tools::cli_agent::session_store::session_generation(&ctx),
                cleared_at: ctx["clearedAt"].as_str().map(str::to_owned),
            })
        })
    }
    fn persist_user_message(
        &self,
        content: String,
    ) -> BoxFuture<'_, Result<Option<Cursor>, String>> {
        push(
            &self.log,
            "userMessages",
            json!({ "role": "user", "content": content }),
        );
        Box::pin(async {
            Ok(Some(Cursor {
                id: "m-user".into(),
                created_at: "2001-01-01T00:00:05.000Z".into(),
            }))
        })
    }
    fn start_bridge(
        &self,
        options: BridgeOptions,
    ) -> BoxFuture<'_, std::io::Result<Arc<dyn RunBridge>>> {
        *self.execute.lock().unwrap() = Some(options.execute.clone());
        push(&self.log, "bridge", json!("started"));
        let bridge: Arc<dyn RunBridge> = Arc::new(FakeBridge {
            s: self.s.clone(),
            log: self.log.clone(),
        });
        Box::pin(async move { Ok(bridge) })
    }
    fn execute_tool(
        &self,
        call_id: String,
        name: String,
        args: Map<String, Value>,
        abort: CancellationToken,
    ) -> BoxFuture<'_, Result<ToolOutcome, ToolFault>> {
        Box::pin(async move {
            push(
                &self.log,
                "toolCalls",
                json!({ "name": name, "arguments": args }),
            );
            if self.s["riseIn"] == json!(name) {
                self.protected.store(true, Ordering::SeqCst);
            }
            if let Some(fault) = self.s["toolFaults"].get(&name) {
                return Err(ToolFault {
                    message: fault["message"].as_str().unwrap().to_owned(),
                    approval_not_granted: fault["approval"] == json!(true),
                });
            }
            let delay = self.s["toolDelays"][&name].as_u64();
            let result = if name == "get_cli_run_context" {
                self.run().unwrap().run_context_tool(&args).await
            } else if let Some(ms) = delay
                && tokio::select! {
                    () = abort.cancelled() => true,
                    () = tokio::time::sleep(Duration::from_millis(ms)) => false,
                }
            {
                // A slow tool honours the executor's abort signal, as real tools do.
                Err("Tool execution cancelled".to_owned())
            } else {
                if delay.is_some() {
                    push(&self.log, "toolEffects", json!(name));
                }
                Ok(self.s["toolResults"][&name]
                    .as_str()
                    .unwrap_or("ok")
                    .to_owned())
            };
            Ok(match result {
                Ok(text) => {
                    self.emit(
                        "observation",
                        json!({ "results": [{ "toolCallId": call_id }] }),
                    );
                    ToolOutcome {
                        messages: vec![text],
                        is_error: false,
                    }
                }
                Err(e) => {
                    self.emit(
                        "observation",
                        json!({ "results": [{ "toolCallId": call_id, "error": e }] }),
                    );
                    ToolOutcome {
                        messages: vec![format!("Error: {e}")],
                        is_error: true,
                    }
                }
            })
        })
    }
    fn native_counters(&self) -> Value {
        self.s
            .get("nativeCounters")
            .cloned()
            .unwrap_or_else(empty_counters)
    }
    fn skill_index(
        &self,
        _role: &str,
        _native: Option<&str>,
    ) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async { Ok(SKILL_INDEX.to_owned()) })
    }
    fn work_plan(&self) -> BoxFuture<'_, Result<Value, String>> {
        let collected = self.log.lock().unwrap().contains_key("detached");
        if collected && self.s["riseIn"] == json!("the context after collecting") {
            self.protected.store(true, Ordering::SeqCst);
        }
        let plan = self
            .s
            .get("workPlan")
            .cloned()
            .unwrap_or(json!({ "revision": 0, "current": null }));
        Box::pin(async move { Ok(plan) })
    }
    fn permission_run(&self) -> BoxFuture<'_, Result<Option<PermissionRun>, String>> {
        Box::pin(async { Ok(None) })
    }
    fn detached_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
    fn detached_list(&self) -> Vec<PendingDetached> {
        self.pending
            .lock()
            .unwrap()
            .iter()
            .map(|p| PendingDetached {
                child_id: p["childId"].as_str().unwrap().into(),
                topic: p["topic"].as_str().unwrap().into(),
                running_ms: 0,
            })
            .collect()
    }
    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.notices.lock().unwrap())
    }
    fn auto_collect_timeout(&self) -> Duration {
        Duration::from_millis(1234)
    }
    fn collect_all(&self, timeout: Duration) -> BoxFuture<'_, Vec<ChildResult>> {
        push(
            &self.log,
            "detached",
            json!({ "collectAll": timeout.as_millis() }),
        );
        if self.s["stillRunning"] != json!(true) {
            self.pending.lock().unwrap().clear();
        }
        let results = self.s["collected"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                ChildResult::new(
                    r["nodeId"].as_str().unwrap().into(),
                    ChildKind::Subagent,
                    ChildStatus::Ok,
                    r["output"].as_str().map(str::to_owned),
                    r["usedTokens"].as_u64().unwrap(),
                    None,
                )
            })
            .collect();
        Box::pin(async move { results })
    }
    fn cancel_all(&self, reason: &str) {
        let pending = self.pending.lock().unwrap().len();
        push(
            &self.log,
            "detached",
            json!({ "cancelAll": reason, "pending": pending }),
        );
        self.pending.lock().unwrap().clear();
    }
    fn redeliver_last(&self) -> usize {
        push(&self.log, "detached", json!("redeliverLast"));
        0
    }
    fn interrupt_waits(&self) {
        push(&self.log, "detached", json!("interruptWaits"));
    }
    fn mark_collected(&self, node_id: String) -> BoxFuture<'_, Result<(), String>> {
        push(&self.log, "detached", json!({ "markCollected": node_id }));
        Box::pin(async { Ok(()) })
    }
    fn inline_ui_repair(&self, text: String) -> BoxFuture<'_, Result<Option<String>, String>> {
        push(&self.log, "inlineUi", json!({ "repair": text }));
        let repair = text.contains("octi-ui broken").then(|| {
            "SYSTEM: Your reply's interactive answer cannot be shown as written.".to_owned()
        });
        Box::pin(async move { Ok(repair) })
    }
    fn store_inline_ui(&self, text: String) -> BoxFuture<'_, Result<String, String>> {
        push(&self.log, "inlineUi", json!({ "store": text }));
        Box::pin(async move { Ok(text.replacen("[ui-ok]", "[[octi-ui:ui-1|View]]", 1)) })
    }
    fn audit(&self, completed: bool, details: Value) -> BoxFuture<'_, Result<(), String>> {
        let mut entry = json!({ "completed": completed });
        entry
            .as_object_mut()
            .unwrap()
            .extend(without_duration(details).as_object().unwrap().clone());
        push(&self.log, "audit", entry);
        Box::pin(async { Ok(()) })
    }
    fn update_status(&self, patch: Value) -> BoxFuture<'_, Result<(), String>> {
        push(&self.log, "status", without_duration(patch));
        Box::pin(async { Ok(()) })
    }
    fn record_completion(&self, record: Value) -> BoxFuture<'_, Result<(), String>> {
        push(&self.log, "completion", record);
        Box::pin(async { Ok(()) })
    }
}

async fn rust_trace(root: &Path, s: &Value, paths: &Paths) -> Value {
    let name = s["name"].as_str().unwrap();
    let dir = root.join(name);
    let session_id = format!("session-{name}");
    let context = json!({ "devMode": true, "projectPath": dir.join("work") });
    let generation = octipus_tools::cli_agent::session_store::session_generation(&context);
    let host = Arc::new_cyclic(|me| Host {
        me: me.clone(),
        s: s.clone(),
        root: dir.clone(),
        sessions: Mutex::new(context),
        log: Arc::default(),
        events: Mutex::default(),
        triggers: Mutex::new(s["triggers"].as_array().cloned().unwrap_or_default()),
        actions: Mutex::default(),
        run: Mutex::new(Weak::new()),
        execute: Mutex::new(None),
        pending: Mutex::new(s["detached"].as_array().cloned().unwrap_or_default()),
        notices: Mutex::default(),
        protected: AtomicBool::new(false),
    });
    let setup = WorkerSetup {
        agent_id: format!("agent-{name}"),
        session_id: session_id.clone(),
        model: s["model"].as_str().unwrap().into(),
        role: "general".into(),
        root: s["root"] == json!(true),
        resume_key: None,
        room: false,
        space: None,
        interrupt_ack: octipus_tools::cli_agent::worker::INTERRUPT_ACK,
        max_iterations: 10,
        max_token_budget: 0,
        timeout_ms: s["timeoutMs"].as_u64().unwrap_or(600_000),
        context_window_size: 32_000,
        workspace_cwd: dir.join("work"),
        borrowed_project: true,
        worktree_cwd: None,
        images: Vec::new(),
        connection: None,
        prompt_dumps: true,
        shell_guard: false,
        shell_guard_hook: None,
        bridge_tool_names: Vec::new(),
        mcp: McpLaunch {
            command: paths.node.clone(),
            args: vec![paths.entry.clone()],
        },
        tmp_dir: root.join("tmp"),
        home: root.join("home"),
        workspace_root: root.join("workspace"),
        process_env: {
            let mut env = process_env(root, name);
            env.push(("OCTIPUS_ANTIGRAVITY_TRANSPORT".into(), "acp".into()));
            env
        },
    };
    let run_setup = RunSetup {
        user_id: "u".into(),
        workspace_id: Some("w".into()),
        topic: "general".into(),
        attended: false,
        host_services: false,
        inline_ui_offered: s["inlineUiOffered"] == json!(true),
        pipeline: false,
        bridge_helper: vec![paths.node.clone(), paths.helper.clone()],
        approval_timeout: Duration::from_millis(s["approvalTimeoutMs"].as_u64().unwrap_or(300_000)),
        created_at: Instant::now(),
    };
    let tools: Vec<ToolDef> = serde_json::from_value(s["tools"].clone()).unwrap_or_default();
    let run = CliAgentRun::new(setup, run_setup, host.clone(), tools);
    *host.run.lock().unwrap() = Arc::downgrade(&run);
    for part in s["systemMessages"].as_array().into_iter().flatten() {
        let part = part.as_str().unwrap().to_owned();
        run.worker().update_turn(|t| {
            t.system_messages.push(part.clone());
            t.messages.push(Message {
                id: None,
                role: "system".into(),
                content: part,
                images: Vec::new(),
            });
        });
    }
    run.worker().update_turn(|t| t.generation = generation);
    let outcome = match run.run(s["userMessage"].as_str().map(str::to_owned)).await {
        Ok(result) => json!({ "result": result }),
        Err(e) => json!({ "error": e.message }),
    };
    let actions: Vec<_> = std::mem::take(&mut *host.actions.lock().unwrap());
    for a in actions {
        a.await.unwrap();
    }
    let snap = run.worker().snapshot();
    let messages: Vec<&Message> = snap
        .messages
        .iter()
        .filter(|m| m.role != "system")
        .collect();
    let log = Value::Object(host.log.lock().unwrap().clone());
    let cli_sessions = host
        .sessions
        .lock()
        .unwrap()
        .get("cliSessions")
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "name": name, "outcome": outcome, "events": host.events.lock().unwrap().clone(), "log": log,
        "cliSessions": cli_sessions,
        "state": {
            "messages": messages, "steeringQueue": snap.steering_queue, "pendingGuidance": run.pending_guidance(),
            "status": run.status(), "iteration": snap.iteration, "maxIterations": snap.max_iterations,
            "totalTokens": snap.total_tokens, "billableTokens": snap.billable_tokens,
            "aborted": snap.aborted, "runError": snap.run_error,
        },
        "counters": run.side_effect_counters(),
        "spawns": spawns(&dir),
    })
}

async fn rust_traces(root: &Path, paths: &Paths) -> Vec<Value> {
    let _serial = SERIAL.lock().await;
    let mut out = Vec::new();
    for s in scenarios() {
        prepare(root, &s);
        out.push(rust_trace(root, &s, paths).await);
    }
    out
}

/// Placeholders for what differs per run: paths, UUIDs, timestamps, scratch
/// names, child running times (and, for the fixture, fingerprints).
fn normalise(t: &Value, root: &Path, paths: &Paths, fingerprints: bool) -> Value {
    // Log channels are independent chains: compare them by name.
    let mut t = t.clone();
    if let Some(log) = t.get_mut("log").and_then(Value::as_object_mut) {
        log.sort_keys();
    }
    let mut text = t.to_string();
    for (from, to) in [
        ("timed out after 5000ms", "timed out after 600ms"),
        (paths.helper.as_str(), "<HELPER>"),
        (paths.entry.as_str(), "<ENTRY>"),
        (paths.node.as_str(), "<NODE>"),
        (&*root.to_string_lossy(), "<ROOT>"),
    ] {
        text = text.replace(from, to);
    }
    let numbered = |re: &str, tag: &str, text: &mut String| {
        let re = Regex::new(re).unwrap();
        let mut seen: Vec<String> = Vec::new();
        *text = re
            .replace_all(text, |c: &regex::Captures| {
                let m = c
                    .get(1)
                    .unwrap_or_else(|| c.get(0).unwrap())
                    .as_str()
                    .to_owned();
                let n = seen.iter().position(|x| *x == m).unwrap_or_else(|| {
                    seen.push(m.clone());
                    seen.len() - 1
                });
                c[0].replace(&m, &format!("<{tag}{}>", n + 1))
            })
            .into_owned();
    };
    numbered(
        r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
        "UUID",
        &mut text,
    );
    numbered(r"run-[A-Za-z0-9]{6}", "RUN", &mut text);
    if fingerprints {
        numbered(r#""fingerprint":"([0-9a-f]{16})""#, "FP", &mut text);
        text = machine_free(&text);
    }
    // Elapsed child time sits at any JSON escape depth: the collected-children
    // list is re-embedded in request bodies and spawn stdin (`runningMs\\\":1`).
    // Match the whole key and integer token, preserving both the escape run
    // and delimiter. Similar keys and malformed/non-integer timings must differ.
    // The owned temp dir is named after the uid, which differs per machine.
    let text = Regex::new(r"octipus-owned-temp-\d+")
        .unwrap()
        .replace_all(&text, "octipus-owned-temp-<UID>")
        .into_owned();
    let text = Regex::new(r#"("runningMs(?:\\)*"):\d+([,}])"#)
        .unwrap()
        .replace_all(&text, "${1}:0${2}")
        .into_owned();
    let text = Regex::new(r"202\d-\d\d-\d\dT\d\d[:-]\d\d[:-]\d\d[.-]\d{3}Z")
        .unwrap()
        .replace_all(&text, "<TS>");
    serde_json::from_str(&text).unwrap()
}

fn assert_same(expected: &[Value], got: &[Value], what: &str) {
    assert_eq!(expected.len(), got.len(), "{what}: scenario count");
    for (e, g) in expected.iter().zip(got) {
        assert_eq!(
            e,
            g,
            "{what}: scenario {} differs\nexpected: {}\n     got: {}",
            e["name"],
            serde_json::to_string_pretty(e).unwrap(),
            serde_json::to_string_pretty(g).unwrap()
        );
    }
}

fn recorded() -> Vec<Value> {
    serde_json::from_str(&machine_free(
        &fs::read_to_string(fixture()).expect("fixtures/cli-agent-run.json"),
    ))
    .unwrap()
}

/// The system prompt names the bridge paths (the Node reference's
/// `mcp-server/dist`), so its length and the token counts derived from it vary
/// with the checkout's path. The fixture masks them.
fn machine_free(text: &str) -> String {
    let text = Regex::new(r"<\d+ chars — see sections above>")
        .unwrap()
        .replace_all(text, "<N chars — see sections above>");
    Regex::new(r#"("(?:totalTokens|inputTokens|billableTokens)"):\s*\d+"#)
        .unwrap()
        .replace_all(&text, "${1}:0")
        .into_owned()
}

fn temp_root() -> (tempfile::TempDir, PathBuf, Paths) {
    let guard = tempfile::Builder::new()
        .prefix("cli-run-")
        .tempdir()
        .unwrap();
    let root = fs::canonicalize(guard.path()).unwrap();
    for d in ["home", "tmp", "workspace", "runtime/bin"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    // The bridge's launch command. The fake CLI never starts it.
    let node = root.join("runtime/bin/node");
    fs::write(&node, "").unwrap();
    let node = node.to_string_lossy().into_owned();
    let dist = root.join("mcp-server/dist");
    let paths = Paths {
        node,
        entry: dist.join("index.js").to_string_lossy().into_owned(),
        helper: dist
            .join("agent-bridge-client.js")
            .to_string_lossy()
            .into_owned(),
    };
    (guard, root, paths)
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_run_matches_the_recorded_fixture() {
    let (_guard, root, paths) = temp_root();
    let rust: Vec<Value> = rust_traces(&root, &paths)
        .await
        .iter()
        .map(|t| normalise(t, &root, &paths, true))
        .map(|mut t| {
            if EXEC_RECORDED.iter().any(|n| t["name"] == *n) {
                exec_launch_dropped(&mut t);
            }
            t
        })
        .collect();
    let mut recorded = recorded();
    for t in &mut recorded {
        if EXEC_RECORDED.iter().any(|n| t["name"] == *n) {
            exec_launch_dropped(t);
        }
    }
    assert_same(&recorded, &rust, "recorded fixture");
}

/// Regression (09298024): auto-collect-merge differed by `runningMs` 1 vs 0
/// in its double-escaped children list. Elapsed time is ignored at every
/// escape depth; child id, topic and order still differ.
#[test]
fn normalise_ignores_only_elapsed_running_ms() {
    let paths = Paths {
        node: "/n/node".into(),
        entry: "/n/index.js".into(),
        helper: "/n/helper.js".into(),
    };
    let root = Path::new("/r");
    let children = |a: (&str, &str, u64), b: (&str, &str, u64)| {
        json!([
            { "childId": a.0, "topic": a.1, "runningMs": a.2 },
            { "childId": b.0, "topic": b.1, "runningMs": b.2 },
        ])
    };
    // Same embedding as the trace: plain, once and twice stringified.
    let trace = |list: Value| {
        let once = json!({ "pending": list }).to_string();
        let twice = json!({ "messages": [{ "content": once.clone() }] }).to_string();
        json!({
            "name": "auto-collect-merge",
            "state": { "pending": list },
            "log": { "dumps": [{ "body": twice.clone() }] },
            "spawns": [{ "stdin": once }, { "stdin": twice }],
        })
    };
    let norm = |v: Value| normalise(&v, root, &paths, false);
    let base = norm(trace(children(
        ("child-1", "research", 0),
        ("child-2", "notes", 0),
    )));
    assert_eq!(
        base,
        norm(trace(children(
            ("child-1", "research", 1),
            ("child-2", "notes", 1234)
        ))),
        "elapsed runningMs must not count as a difference"
    );
    for (what, changed) in [
        (
            "child id",
            children(("child-9", "research", 1), ("child-2", "notes", 0)),
        ),
        (
            "topic",
            children(("child-1", "writing", 1), ("child-2", "notes", 0)),
        ),
        (
            "order",
            children(("child-2", "notes", 1), ("child-1", "research", 0)),
        ),
    ] {
        assert_ne!(base, norm(trace(changed)), "{what} change was hidden");
    }
    // Neighbouring numeric fields keep their values.
    let other = |n: u64| {
        norm(json!({ "spawns": [{ "stdin": json!({ "runningMsTotal": n }).to_string() }] }))
    };
    assert_ne!(other(0), other(1), "only the runningMs key is normalised");
}

/// Timing changes must not erase terminal state, work or ordered events,
/// including when that context is carried through nested JSON strings.
#[test]
fn normalise_preserves_child_semantics_at_each_escape_depth() {
    let paths = Paths {
        node: "/n/node".into(),
        entry: "/n/index.js".into(),
        helper: "/n/helper.js".into(),
    };
    let embed = |mut value: Value, depth: usize| {
        for _ in 0..depth {
            value = Value::String(value.to_string());
        }
        value
    };
    let context = json!({
        "childId": "child-1", "task": "research", "status": "running",
        "runningMs": 0,
        "events": [{"type": "started"}, {"type": "completed"}],
    });
    for depth in 0..=5 {
        let norm = |value| normalise(&embed(value, depth), Path::new("/r"), &paths, false);
        let expected = norm(context.clone());
        for elapsed in [1, 1234, u64::MAX] {
            let mut changed = context.clone();
            changed["runningMs"] = json!(elapsed);
            assert_eq!(expected, norm(changed), "elapsed at depth {depth}");
        }
        for (key, value) in [
            ("childId", json!("child-2")),
            ("task", json!("write")),
            ("status", json!("failed")),
            (
                "events",
                json!([{"type": "completed"}, {"type": "started"}]),
            ),
            ("events", json!([{"type": "started"}])),
            ("runningMs", Value::Null),
            ("runningMs", json!(true)),
            ("runningMs", json!("1")),
            ("runningMs", json!(-1)),
            ("runningMs", json!(1.5)),
        ] {
            let mut changed = context.clone();
            changed[key] = value;
            assert_ne!(expected, norm(changed), "{key} hidden at depth {depth}");
        }
    }
}

/// Similar numeric keys are semantic data, even when they end in runningMs.
#[test]
fn normalise_preserves_similar_timing_keys() {
    let paths = Paths {
        node: "/n/node".into(),
        entry: "/n/index.js".into(),
        helper: "/n/helper.js".into(),
    };
    for key in ["runningMsTotal", "previous_runningMs", "notrunningMs"] {
        let norm = |n| {
            let value = json!({key: n});
            normalise(
                &json!({"plain": value, "body": value.to_string()}),
                Path::new("/r"),
                &paths,
                false,
            )
        };
        assert_ne!(norm(0), norm(1), "{key} must remain visible");
    }
    let norm = |n| normalise(&json!({"runningMs": n}), Path::new("/r"), &paths, false);
    assert_ne!(
        norm(1.5),
        norm(2.5),
        "fractional timings must remain visible"
    );
}

/// Every behaviour the scenarios pin shows up in the fixture.
#[test]
fn run_fixture_is_not_degenerate() {
    let traces = recorded();
    let case = |name| traces.iter().find(|t| t["name"] == name).unwrap();
    let text = Value::Array(traces.clone()).to_string();
    for needle in [
        "New guidance: ",
        "follow-up limit was reached",
        "Your detached subagents reported",
        "Merged answer.",
        "markCollected",
        "blocked_progress",
        "Approval was not received within 5 minutes",
        "endApprovalWait",
        "[[octi-ui:ui-1|View]]",
        "--resume",
        "'<NODE>' '<HELPER>' call <tool-name>",
        "Available skills (call `get_skill`",
        "OUTSIDE CONTENT",
        "Octipus run context:",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
    assert_eq!(
        case("late-feedback-followups")["spawns"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        case("auto-collect-merge")["outcome"]["result"],
        "Merged answer."
    );
    assert_eq!(case("auto-collect-merge")["counters"]["byName"]["notes"], 2);
    assert_eq!(case("approval-timeout")["state"]["status"], "failed");
    let refusal = case("approval-refusal-flushed");
    assert_eq!(refusal["outcome"]["error"], "Owner refused this action.");
    assert_eq!(
        refusal["log"]["bridgeCalls"],
        json!([{
            "name": "notes",
            "result": { "isError": true, "content": [{ "type": "text", "text": "Owner refused this action." }] }
        }])
    );
    // Refusal must be flushed before transport stop; the ordinary fault
    // instead aborts immediately and rejects its bridge call.
    assert_eq!(refusal["state"]["aborted"], false);
    let fault = case("executor-fault-stops-run");
    assert_eq!(fault["outcome"]["error"], "Executor unavailable.");
    assert_eq!(fault["state"]["aborted"], true);
    assert_eq!(
        fault["log"]["bridgeCalls"],
        json!([{"name": "notes", "error": "Executor unavailable."}])
    );
    for t in [refusal, fault] {
        assert_eq!(t["state"]["status"], "failed");
        assert_eq!(t["log"]["bridge"], json!(["started", "closed"]));
        assert_eq!(t["log"]["toolCalls"].as_array().unwrap().len(), 1);
        assert_eq!(t["log"]["status"].as_array().unwrap().len(), 1);
        assert_eq!(t["log"]["audit"][0]["completed"], false);
        assert_eq!(t["spawns"].as_array().unwrap().len(), 1);
    }
    // Initial read at thread start, then the 5 s poll sees the grown log.
    let used: Vec<Value> = case("codex-live-context")["log"]["metadata"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["cliContext"].get("usedTokens").cloned())
        .collect();
    assert_eq!(used, [json!(110), json!(420)]);
    let stopped = case("stop-cancels-active-tool");
    assert_eq!(stopped["state"]["status"], "stopped");
    assert_eq!(stopped["log"]["toolEffects"], Value::Null);
    assert!(
        stopped["log"]["bridgeCalls"]
            .to_string()
            .contains("Tool execution cancelled")
    );
    assert_eq!(
        case("approval-pause-keeps-active-budget")["outcome"]["result"],
        "Survived approval pause."
    );
    assert!(
        case("active-budget-exhausted")["outcome"]["error"]
            .as_str()
            .unwrap()
            .contains("timed out after 600ms of active work")
    );
    assert_eq!(
        case("inline-ui-repair")["outcome"]["result"],
        "Pick one: [[octi-ui:ui-1|View]]"
    );
}

/// A Codex run over its app-server; the fake answers request ids 1, 2, 3 …
/// in the order Octipus sends them.
fn app_server(name: &str, after_steer: &[Value]) -> Value {
    let note = |method: &str, params: Value| {
        let mut params = params;
        params["threadId"] = json!("th-9");
        json!({ "method": method, "params": params })
    };
    let mut lines: Vec<String> = vec![
        "@read".into(),
        json!({ "id": 1, "result": {} }).to_string(),
        "@read".into(),
        "@read".into(),
        json!({ "id": 2, "result": { "thread": { "id": "th-9" } } }).to_string(),
        "@read".into(),
        json!({ "id": 3, "result": { "turn": { "id": "t1" } } }).to_string(),
        "@read".into(), // best-effort account/rateLimits/read
        note("turn/started", json!({ "turn": { "id": "t1" } })).to_string(),
        note("item/completed", json!({ "turnId": "t1",
            "item": { "type": "reasoning", "id": "r1", "summary": ["app-marker"], "content": [] } })).to_string(),
        "@read".into(),
    ];
    lines.extend(after_steer.iter().map(|l| match l.as_str() {
        Some(directive) => directive.to_owned(),
        None if l["method"].is_string() => {
            note(l["method"].as_str().unwrap(), l["params"].clone()).to_string()
        }
        None => l.to_string(),
    }));
    lines.push("@exit 0".into());
    json!({ "name": name, "model": "cli/codex", "root": false, "settings": {}, "appServer": true,
        "systemMessages": ["Codex agent."], "tools": [], "userMessage": "Do the task.",
        "codexMcp": [], "codexInfo": {},
        "triggers": [{ "when": "app-marker", "steer": "Use the v2 API." }],
        "spawns": [lines] })
}

fn said(turn: &str, text: &str) -> Value {
    json!({ "method": "item/completed", "params": { "turnId": turn,
        "item": { "type": "agentMessage", "id": text, "text": text } } })
}

fn ended(turn: &str) -> Value {
    json!({ "method": "turn/completed", "params": { "turn": { "id": turn, "status": "completed" } } })
}

/// Runs one app-server scenario; the trace, and what Octipus sent.
async fn app_server_trace(s: Value) -> (Value, Vec<Value>) {
    let _serial = SERIAL.lock().await;
    let (_guard, root, paths) = temp_root();
    prepare(&root, &s);
    let trace = tokio::time::timeout(Duration::from_secs(30), rust_trace(&root, &s, &paths))
        .await
        .expect("the run ends by itself");
    assert_eq!(trace["spawns"].as_array().unwrap().len(), 1, "one process");
    let sent = trace["spawns"][0]["stdin"]
        .as_str()
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (trace, sent)
}

fn steps(trace: &Value) -> Vec<&str> {
    trace["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["data"]["type"].as_str())
        .filter(|t| t.starts_with("steering_"))
        .collect()
}

#[tokio::test]
async fn codex_reads_a_message_in_the_running_turn() {
    let (trace, sent) = app_server_trace(app_server(
        "codex-app-steer",
        &[
            json!({ "id": 4, "result": { "turnId": "t1" } }),
            json!({ "method": "item/started", "params": { "turnId": "t1",
                "item": { "type": "userMessage", "id": "u2", "clientId": "__MSG__", "content": [] } } }),
            said("t1", "Done with the v2 API."),
            ended("t1"),
        ],
    ))
    .await;
    assert_eq!(
        trace["outcome"]["result"], "Done with the v2 API.",
        "{trace:#}"
    );
    let methods: Vec<_> = sent.iter().map(|m| m["method"].as_str().unwrap()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "thread/start",
            "turn/start",
            "account/rateLimits/read",
            "turn/steer"
        ]
    );
    assert_eq!(sent[5]["params"]["expectedTurnId"], "t1");
    assert_eq!(sent[5]["params"]["input"][0]["text"], "Use the v2 API.");
    assert_eq!(
        steps(&trace),
        [
            "steering_queued",
            "steering_submitted",
            "steering_delivered"
        ]
    );
    assert_eq!(trace["state"]["steeringQueue"], json!([]));
    assert_eq!(trace["state"]["pendingGuidance"], 0);
}

/// A stopped Codex turn returns its unread steer to the worker queue.
#[tokio::test]
async fn codex_stop_interrupts_the_turn_and_keeps_unread_steering() {
    let mut scenario = app_server(
        "codex-app-stop",
        &[
            json!({ "id": 4, "result": { "turnId": "t1" } }),
            json!({ "method": "item/completed", "params": { "turnId": "t1",
                "item": { "type": "reasoning", "id": "r2", "summary": ["stop-marker"], "content": [] } } }),
            json!("@read"),
            json!({ "id": 5, "result": {} }),
            json!({ "method": "turn/completed", "params": {
                "turn": { "id": "t1", "status": "interrupted" } } }),
        ],
    );
    scenario["triggers"].as_array_mut().unwrap().push(json!({
        "when": "stop-marker", "stop": true
    }));
    let (trace, sent) = app_server_trace(scenario).await;
    assert_eq!(sent.len(), 7, "{sent:#?}");
    assert_eq!(sent[5]["method"], "turn/steer");
    assert_eq!(sent[6]["method"], "turn/interrupt");
    assert_eq!(
        sent[6]["params"],
        json!({ "threadId": "th-9", "turnId": "t1" })
    );
    assert_eq!(trace["state"]["status"], "stopped");
    assert_eq!(trace["state"]["runError"], Value::Null);
    assert_eq!(
        trace["state"]["steeringQueue"][0]["content"],
        "Use the v2 API."
    );
    assert!(!steps(&trace).contains(&"steering_delivered"));
}

/// The message arrives as Codex ends its turn: refused, nothing taken. The
/// same process answers it in a second turn, once.
#[tokio::test]
async fn codex_answers_a_message_that_missed_its_turn() {
    let (trace, sent) = app_server_trace(app_server(
        "codex-app-late",
        &[
            json!({ "id": 4, "error": { "code": -32600, "message": "no active turn to steer" } }),
            said("t1", "First."),
            ended("t1"),
            json!("@read"),
            json!({ "id": 5, "result": { "turn": { "id": "t2" } } }),
            json!({ "method": "turn/started", "params": { "turn": { "id": "t2" } } }),
            said("t2", "With the v2 API."),
            ended("t2"),
        ],
    ))
    .await;
    assert_eq!(trace["outcome"]["result"], "With the v2 API.", "{trace:#}");
    assert_eq!(sent.len(), 7, "{sent:#?}");
    assert_eq!(sent[6]["method"], "turn/start");
    assert_eq!(sent[6]["params"]["input"][0]["text"], "Use the v2 API.");
    assert_eq!(steps(&trace).last(), Some(&"steering_delivered"));
    assert_eq!(steps(&trace).len(), 3);
    assert_eq!(trace["state"]["pendingGuidance"], 0);
}

/// Antigravity over ACP: a message joins the running turn; the tool call, the
/// tokens and the answer reach the run as from its own output format.
#[tokio::test]
async fn antigravity_over_acp_reads_a_message_in_the_running_turn() {
    let update = |update: Value| {
        json!({ "jsonrpc": "2.0", "method": "session/update",
            "params": { "sessionId": "s-1", "update": update } })
        .to_string()
    };
    let tool = |kind: &str, status: &str| {
        update(json!({ "sessionUpdate": kind, "toolCallId": "t",
            "name": "mcp_octipus_create_note", "status": status, "rawInput": { "text": "a" } }))
    };
    let lines = [
        "@read".to_owned(),
        json!({ "id": 1, "result": {} }).to_string(),
        "@read".into(),
        json!({ "id": 3, "result": { "sessionId": "s-1" } }).to_string(),
        "@read".into(),
        update(
            json!({ "sessionUpdate": "agent_message_chunk", "messageId": "m1",
            "content": { "type": "text", "text": "acp-marker" } }),
        ),
        tool("tool_call", "in_progress"),
        "@read".into(),
        json!({ "id": 4, "result": { "stopReason": "end_turn" } }).to_string(),
        tool("tool_call_update", "completed"),
        update(
            json!({ "sessionUpdate": "agent_message_chunk", "messageId": "m2",
            "content": { "type": "text", "text": "Done with the v2 API." } }),
        ),
        json!({ "id": 5, "result": { "stopReason": "end_turn", "usage": { "inputTokens": 60,
            "outputTokens": 10, "cachedReadTokens": 40 } } })
        .to_string(),
        "@exit 0".into(),
    ];
    let (trace, sent) =
        app_server_trace(json!({ "name": "agy-acp-steer", "model": "cli/antigravity",
        "root": false, "settings": {}, "systemMessages": ["Agent."], "tools": [],
        "userMessage": "Do the task.", "codexMcp": [], "codexInfo": {},
        "triggers": [{ "when": "cli_tool_use", "steer": "Use the v2 API." }],
        "spawns": [lines] }))
        .await;
    assert_eq!(
        trace["outcome"]["result"], "Done with the v2 API.",
        "{trace:#}"
    );
    let methods: Vec<_> = sent.iter().map(|m| m["method"].as_str().unwrap()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "session/new",
            "session/prompt",
            "session/prompt"
        ]
    );
    assert_eq!(sent[1]["params"]["mcpServers"][0]["name"], "octipus");
    assert_eq!(sent[3]["params"]["prompt"][0]["text"], "Use the v2 API.");
    assert_eq!(
        steps(&trace),
        [
            "steering_queued",
            "steering_submitted",
            "steering_delivered"
        ]
    );
    assert_eq!(trace["state"]["pendingGuidance"], 0);
    let events = trace["events"].to_string();
    assert!(
        events.contains(r#""toolName":"octipus.create_note""#),
        "{trace:#}"
    );
    assert!(events.contains(r#""inputTokens":100"#), "{trace:#}");
}

/// Copilot takes a message into the running turn through its own method, and
/// names an Octipus tool `octipus-<tool>`. One that is not Octipus's ends the
/// run.
#[tokio::test]
async fn copilot_is_steered_and_may_only_use_octipus_tools() {
    let update = |update: Value| {
        json!({ "jsonrpc": "2.0", "method": "session/update",
            "params": { "sessionId": "s-1", "update": update } })
        .to_string()
    };
    let tool = |status: &str| {
        let kind = if status == "pending" {
            "tool_call"
        } else {
            "tool_call_update"
        };
        update(
            json!({ "sessionUpdate": kind, "toolCallId": "t", "title": "octipus-create_note",
            "status": status, "rawInput": { "text": "a" } }),
        )
    };
    let opening = [
        "@read".to_owned(),
        json!({ "id": 1, "result": {} }).to_string(),
        "@read".into(),
        json!({ "id": 3, "result": { "sessionId": "s-1" } }).to_string(),
        "@read".into(),
    ];
    let scenario = |name: &str, rest: Vec<String>, triggers: Value| {
        let lines: Vec<String> = opening.iter().cloned().chain(rest).collect();
        json!({ "name": name, "model": "cli/copilot", "root": false, "settings": {},
            "systemMessages": ["Agent."], "tools": [], "userMessage": "Do the task.",
            "codexMcp": [], "codexInfo": {}, "triggers": triggers, "spawns": [lines] })
    };
    let (trace, sent) =
        app_server_trace(scenario(
            "copilot-steer",
            vec![
            tool("pending"),
            "@read".into(),
            json!({ "id": 5, "result": { "outcome": "injected" } }).to_string(),
            tool("completed"),
            update(json!({ "sessionUpdate": "agent_message_chunk", "messageId": "m",
                "content": { "type": "text", "text": "Done with the v2 API." } })),
            json!({ "id": 4, "result": { "stopReason": "end_turn", "usage": { "inputTokens": 100,
                "outputTokens": 10, "cachedReadTokens": 40 } } })
            .to_string(),
            "@exit 0".into(),
        ],
            json!([{ "when": "cli_tool_use", "steer": "Use the v2 API." }]),
        ))
        .await;
    assert_eq!(
        trace["outcome"]["result"], "Done with the v2 API.",
        "{trace:#}"
    );
    let methods: Vec<_> = sent.iter().map(|m| m["method"].as_str().unwrap()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "session/new",
            "session/prompt",
            "_session/steering"
        ]
    );
    assert_eq!(
        steps(&trace),
        [
            "steering_queued",
            "steering_submitted",
            "steering_delivered"
        ]
    );
    assert_eq!(trace["state"]["pendingGuidance"], 0);
    let events = trace["events"].to_string();
    assert!(
        events.contains(r#""toolName":"octipus.create_note""#),
        "{trace:#}"
    );
    // The cached tokens are part of the input, not beside it.
    assert!(events.contains(r#""inputTokens":100"#), "{trace:#}");

    let foreign = update(json!({ "sessionUpdate": "tool_call", "toolCallId": "b",
        "title": "bash", "status": "pending", "rawInput": { "command": "id" } }));
    let (trace, _) = app_server_trace(scenario(
        "copilot-breach",
        vec![foreign, "@read".into()],
        json!([]),
    ))
    .await;
    let error = trace["outcome"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("Copilot attempted a tool outside the scoped Octipus server"),
        "{trace:#}"
    );
}

/// Over ACP Antigravity does not say which agent it loaded. A tool that is not
/// from Octipus is refused when it asks and ends the run when it does not.
#[tokio::test]
async fn antigravity_over_acp_may_not_use_its_own_tools() {
    let call =
        json!({ "toolCallId": "t", "name": "run_command", "rawInput": { "CommandLine": "id" } });
    let mut started = call.clone();
    started["sessionUpdate"] = json!("tool_call");
    started["status"] = json!("in_progress");
    let ask = json!({ "id": "p", "method": "session/request_permission", "params": { "sessionId": "s-1",
        "toolCall": call, "options": [{ "optionId": "y", "kind": "allow_once" },
            { "optionId": "n", "kind": "reject_once" }] } });
    let lines = [
        "@read".to_owned(),
        json!({ "id": 1, "result": {} }).to_string(),
        "@read".into(),
        json!({ "id": 3, "result": { "sessionId": "s-1" } }).to_string(),
        "@read".into(),
        ask.to_string(),
        "@read".into(),
        json!({ "method": "session/update", "params": { "sessionId": "s-1", "update": started } })
            .to_string(),
        "@read".into(),
    ];
    let (trace, sent) = app_server_trace(
        json!({ "name": "agy-acp-breach", "model": "cli/antigravity",
        "root": false, "settings": {}, "systemMessages": ["Agent."], "tools": [],
        "userMessage": "Do the task.", "codexMcp": [], "codexInfo": {}, "triggers": [],
        "spawns": [lines] }),
    )
    .await;
    assert_eq!(sent[3]["result"]["outcome"]["optionId"], "n", "{sent:#?}");
    let error = trace["outcome"]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("outside the scoped Octipus server"),
        "{trace:#}"
    );
}

/// The conversation becomes protected while the CLI reads its run context: the
/// waiting message is not used up for an answer the CLI never gets, and the
/// user is told that it is open and why.
#[tokio::test(flavor = "multi_thread")]
async fn guidance_stays_open_when_the_conversation_becomes_protected() {
    let _serial = SERIAL.lock().await;
    let (_guard, root, paths) = temp_root();
    let scenario = json!({
        "name": "protected-context", "model": "cli/grok", "root": false, "settings": {},
        "systemMessages": [], "tools": [], "userMessage": "Do the task.", "riseIn": "get_cli_run_context",
        "triggers": [{ "when": "rise-marker", "steer": "Use the v2 API.", "touch": "go",
            "bridge": [{ "name": "get_cli_run_context", "args": {} }] }],
        "spawns": [[GROK_INIT, bash_use("rise-marker"), "@wait go", ok_result("Done."), "@exit 0"]],
    });
    prepare(&root, &scenario);
    let trace = rust_trace(&root, &scenario, &paths).await;
    let given = trace["log"]["bridgeCalls"].to_string();
    assert!(given.contains("It is protected."), "{given}");
    assert!(!given.contains("v2 API"), "{given}");
    assert_eq!(trace["state"]["pendingGuidance"], 1);
    let result = trace["outcome"]["result"].as_str().unwrap();
    let why = "because the conversation is protected now and stays on local models";
    assert!(result.contains(why), "{result}");
}

/// A message that arrives as the CLI finishes gets a follow-up turn, whose
/// answer takes the place of the first: the root's chat keeps the first too.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_overtaken_by_a_message_is_kept() {
    let _serial = SERIAL.lock().await;
    let (_guard, root, paths) = temp_root();
    let scenario = json!({
        "name": "overtaken-answer", "model": "cli/grok", "root": true, "settings": {},
        "systemMessages": [], "tools": [], "userMessage": "Do the task.",
        "triggers": [{ "when": "late-marker", "steer": "Use the v2 API.", "touch": "go" }],
        "spawns": [[GROK_INIT, bash_use("late-marker"), "@wait go", ok_result("First answer."), "@exit 0"],
                   [GROK_INIT, ok_result("Second answer."), "@exit 0"]],
    });
    prepare(&root, &scenario);
    let trace = rust_trace(&root, &scenario, &paths).await;
    assert_eq!(trace["outcome"]["result"], "Second answer.");
    let kept = trace["log"]["commentary"].as_array().unwrap();
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["text"], "First answer.");
}

/// The conversation becomes protected while the CLI's children are collected
/// and a message waits: the children still running are cancelled, not left
/// behind, and the message stays open.
#[tokio::test(flavor = "multi_thread")]
async fn children_are_cancelled_when_the_conversation_becomes_protected() {
    let _serial = SERIAL.lock().await;
    let (_guard, root, paths) = temp_root();
    let scenario = json!({
        "name": "protected-children", "model": "cli/grok", "root": false, "settings": {},
        "systemMessages": [], "tools": [], "userMessage": "Do the task.",
        "riseIn": "the context after collecting", "stillRunning": true, "collected": [],
        "detached": [{ "childId": "c-1", "topic": "research" }],
        "triggers": [{ "when": "late-marker", "steer": "Use the v2 API.", "touch": "go" }],
        "spawns": [[GROK_INIT, bash_use("late-marker"), "@wait go", ok_result("Done."), "@exit 0"]],
    });
    prepare(&root, &scenario);
    let trace = rust_trace(&root, &scenario, &paths).await;
    let result = trace["outcome"]["result"].as_str().unwrap();
    assert!(result.starts_with("Done."), "{result}");
    assert_eq!(trace["state"]["pendingGuidance"], 1);
    let detached = trace["log"]["detached"].as_array().unwrap();
    let cancelled =
        json!({ "cancelAll": "parent completed without collecting all children", "pending": 1 });
    assert!(detached.contains(&cancelled), "{detached:?}");
}
