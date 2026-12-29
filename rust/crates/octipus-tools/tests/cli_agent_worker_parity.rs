//! CLI agent worker parity: each scenario, recorded from Node's own
//! `CLIAgentWorker.executeCLI` (the real worker with its repositories and
//! services mocked), runs through [`octipus_tools::cli_agent::CliWorker`] with
//! a host that mirrors those mocks, both against the fake vendor CLI
//! (`tests/fake-cli-worker.sh`). The traces must be equal: every agent event in
//! order, each turn's result or error (message, kind, `cliDiagnostics`), what
//! each spawned CLI saw (argv, cwd, chosen environment, stdin incl. steering
//! and permission answers), the stored vendor sessions and every session-store
//! write, usage records, quota marks, metadata patches, flow observations,
//! commentary, prompt dumps and the worker's final state.
//!
//! The recorded fixture (`fixtures/cli-agent-worker.json`) numbers
//! fingerprints, UUIDs, timestamps and scratch names. Raw fingerprints are
//! pinned in `cli_agent::session_store`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::cli_agent_run_parity::{codex_app_spawn, exec_launch_dropped};
use crate::saved;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use futures_util::future::BoxFuture;
use octipus_tools::cli_agent::args::{CliConnection, CliSettings, McpLaunch};
use octipus_tools::cli_agent::worker::INTERRUPT_ACK;
use octipus_tools::cli_agent::worker::{
    ContextRow, Cursor, Message, QuotaStatus, ResolvedSettings, ToolDef, TurnState,
};
use octipus_tools::cli_agent::{
    CliErrorKind, CliWorker, ExecOpts, PermissionFn, WorkerHost, WorkerSetup,
};
use octipus_tools::environment::{GitAuthor, Secret, SpaceRun};
use regex::Regex;
use serde_json::{Map, Value, json};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-agent-worker.json")
}

/// Rust scenario runs share the process-wide session claims.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const INIT: &str =
    r#"{"type":"system","subtype":"init","session_id":"vendor-1","model":"claude-x"}"#;

// Keep recorded launch environments independent of the invoking shell.
const TEST_PATH: &str = "/usr/bin:/bin";

fn ok_result(text: &str) -> String {
    json!({ "type": "result", "subtype": "success", "result": text, "num_turns": 1,
        "usage": { "input_tokens": 12, "output_tokens": 5, "cache_read_input_tokens": 3 } })
    .to_string()
}

fn assistant(id: &str, text: &str) -> String {
    json!({ "type": "assistant", "message": { "id": id, "content": [{ "type": "text", "text": text }],
        "usage": { "input_tokens": 12, "output_tokens": 5, "cache_read_input_tokens": 3 } } }).to_string()
}

fn user(text: &str, id: &str, at: u32) -> Value {
    json!({ "messages": [{ "role": "user", "content": text }],
        "userCursor": { "id": id, "createdAt": format!("2001-01-01T00:00:{at:02}.000Z") } })
}

fn scenarios() -> Vec<Value> {
    let claude = |name: &str| {
        json!({ "name": name, "model": "cli/claude-code", "connection": true,
        "settings": {}, "systemMessages": ["You are a test agent.", "Rules.\n\nCURRENT DATE/TIME: 2026-11-29"],
        "tools": [{ "name": "notes", "description": "Take notes.", "parameters": { "type": "object", "properties": { "text": { "type": "string" } } } }],
        "maxIterations": 10, "maxTokenBudget": 0, "timeoutMs": 60_000 })
    };
    let with = |mut base: Value, extra: Value| {
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    };
    let ok_spawn = |text: &str| {
        json!([
            "@read",
            INIT,
            assistant("m1", text),
            ok_result(text),
            "@exit 0"
        ])
    };
    let mut cases = vec![
        // Two turns: the first records the minted vendor session with its
        // cursor, the second resumes it and sends only the delta.
        with(
            claude("claude-resume"),
            json!({
            "turns": [user("hello", "m-1", 1), user("again", "m-3", 3)],
            "contextRows": [
                { "id": "m-2", "role": "assistant", "content": "First answer.", "createdAt": "2001-01-01T00:00:02.000Z" },
                { "id": "m-3", "role": "user", "content": "again", "createdAt": "2001-01-01T00:00:03.000Z" }],
            "spawns": [ok_spawn("First answer."), ok_spawn("Second answer.")] }),
        ),
        // The stored vendor session is gone: dropped, then one cold retry.
        with(
            claude("claude-dead-session"),
            json!({
            "turns": [user("hello", "m-1", 1), user("again", "m-3", 3)],
            "spawns": [ok_spawn("First answer."),
                ["@read", "@stderr No conversation found with session ID: abc", "@quit 1"],
                ok_spawn("Recovered.")] }),
        ),
        // The vendor says the prompt is too long: one tightened cold retry.
        with(
            claude("claude-prompt-too-long"),
            json!({
            "turns": [user("big", "m-1", 1)],
            "spawns": [["@read", INIT, json!({ "type": "result", "subtype": "error_during_execution", "is_error": true,
                    "result": "Prompt is too long" }).to_string(), "@exit 1"],
                ok_spawn("Short enough.")] }),
        ),
        // Billable tokens cross the cap: the CLI is killed, BudgetExceededError.
        with(
            claude("claude-budget-kill"),
            json!({ "maxTokenBudget": 50,
            "turns": [user("spend", "m-1", 1)],
            "spawns": [["@read", INIT, json!({ "type": "assistant", "message": { "id": "b1", "content": [{ "type": "text", "text": "Thinking hard." }],
                "usage": { "input_tokens": 100, "output_tokens": 10, "cache_read_input_tokens": 20 } } }).to_string(), "@hang"]] }),
        ),
        // A keyed child over its turn limit: stopped, its confirmed session kept without a cursor.
        with(
            claude("claude-child-turn-limit"),
            json!({ "root": false, "resumeKey": "task-7", "role": "coder", "maxIterations": 1,
            "turns": [user("work", "m-1", 1)],
            "spawns": [["@read", INIT, assistant("t1", "Step one."), assistant("t2", "Step two."), "@hang"]] }),
        ),
        // Claude's stdio permission tool: the host's answer goes back over stdin.
        with(
            claude("claude-permission-relay"),
            json!({ "permission": { "behavior": "allow", "updatedInput": { "command": "ls" } },
            "turns": [user("list", "m-1", 1)],
            "spawns": [["@read", INIT,
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}"#,
                "@read", ok_result("Listed."), "@exit 0"]] }),
        ),
        with(
            claude("claude-permission-failure"),
            json!({ "permissionError": "approval service down",
            "turns": [user("list", "m-1", 1)],
            "spawns": [["@read", INIT,
                r#"{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}"#,
                "@hang"]] }),
        ),
        // Live steering: guidance queued during a tool interrupts at the tool
        // boundary, is submitted as one user turn and acknowledged by the CLI.
        with(
            claude("claude-steering"),
            json!({
            "triggers": [{ "when": "steer-marker", "steer": "Also update the README." }],
            "turns": [user("fix it", "m-1", 1)],
            "spawns": [["@read", INIT,
                json!({ "type": "assistant", "message": { "id": "s1", "content": [
                    { "type": "text", "text": "Checking the tests." },
                    { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "echo steer-marker" } }] } }).to_string(),
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
                "@ack-interrupt",
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["[Request interrupted by user]"]}"#,
                "@ack-user",
                assistant("s2", "README updated too."),
                ok_result("Fixed and README updated."),
                "@exit 0"]] }),
        ),
        // The user stops the worker mid-run.
        with(
            claude("claude-user-stop"),
            json!({
            "triggers": [{ "when": "stop-marker", "stop": true }],
            "turns": [user("go", "m-1", 1)],
            "spawns": [["@read", INIT, json!({ "type": "assistant", "message": { "id": "u1", "content": [
                    { "type": "tool_use", "id": "t9", "name": "Bash", "input": { "command": "echo stop-marker" } }] } }).to_string(),
                "@hang"]] }),
        ),
        // A failed run whose stderr names a quota: marked exhausted until the reset.
        with(
            claude("claude-quota"),
            json!({
            "turns": [user("go", "m-1", 1)],
            "spawns": [["@read", "@stderr Usage limit: rate limit exceeded. Try again at 2030-12-01T00:00:00Z", "@quit 1"]] }),
        ),
        with(
            claude("claude-quota-precheck"),
            json!({ "quotaExhausted": true, "quotaResetsAt": "2030-12-01T00:00:00.000Z",
            "turns": [user("go", "m-1", 1)], "spawns": [] }),
        ),
        // No bridge, no usage report: character estimate; credential values masked.
        with(
            claude("claude-masked-estimate"),
            json!({ "connection": false, "secrets": ["s3cr3t-value-123"],
            "turns": [user("show", "m-1", 1)],
            "spawns": [["@stderr warn s3cr3t-value-123",
                json!({ "type": "result", "subtype": "success", "result": "token s3cr3t-value-123 here" }).to_string(),
                "@exit 0"]] }),
        ),
        // Codex: MCP discovery, runtime info, the announced thread recorded early.
        json!({ "name": "codex-thread", "model": "cli/codex", "connection": true, "settings": { "effort": "high" },
            "systemMessages": ["Codex agent."], "maxIterations": 10, "maxTokenBudget": 0, "timeoutMs": 60_000,
            "codexMcp": [{ "name": "github" }], "codexInfo": { "model": "gpt-5", "contextWindow": 272_000 },
            "turns": [user("do it", "m-1", 1)],
            "spawns": [codex_app_spawn("th-1", &[json!({ "method": "item/completed", "params": { "turnId": "t1",
                "item": { "id": "i1", "type": "agentMessage", "text": "Done." } } })])] }),
    ];
    for (name, cap, finish) in [
        ("claude-budget-exact", 17, "@hang"),
        ("claude-budget-one-below", 18, "@exit 0"),
    ] {
        cases.push(with(
            claude(name),
            json!({ "maxTokenBudget": cap, "turns": [user("spend", "m-1", 1)],
                "spawns": [["@read", INIT, assistant("b1", "At boundary."),
                    if cap == 18 { ok_result("At boundary.") } else { String::new() }, finish]] }),
        ));
    }
    let mut denied = cases[5].clone();
    denied["name"] = json!("claude-permission-denied");
    denied["permission"] = json!({ "behavior": "deny", "message": "Policy refused" });
    cases.push(denied);

    let mut exhausted = cases[2].clone();
    exhausted["name"] = json!("claude-prompt-retry-exhausted");
    exhausted["spawns"][1] = exhausted["spawns"][0].clone();
    cases.push(exhausted);

    // Tool-use and tool-result arrive in one atomic stdout write. Steering
    // must still cross the boundary and be acknowledged exactly once.
    let mut burst = cases[7].clone();
    burst["name"] = json!("claude-steering-burst");
    burst["spawns"][0]
        .as_array_mut()
        .unwrap()
        .insert(2, json!("@burst 2"));
    cases.push(burst);
    // A space run: a fresh tool home (the space's token, the member as
    // author) replaces HOME and the git/gh config; the vendor's own config
    // directory stays at the server's HOME. No build caches.
    let space = json!({ "workspaceId": "0b5e1f7a-1c2d-4e3f-8a9b-0c1d2e3f4a5b", "token": "ghp_spaceToken123",
        "mayWrite": true, "author": { "name": "ada", "email": "ada@example.test" } });
    cases.push(with(
        claude("claude-space-run"),
        json!({ "space": space.clone(), "turns": [user("hello", "m-1", 1)], "spawns": [ok_spawn("In the space.")] }),
    ));
    // A commenter's run: the tool home holds no token.
    cases.push(with(
        claude("claude-space-read-only"),
        json!({ "space": with(space.clone(), json!({ "mayWrite": false })),
            "turns": [user("hello", "m-1", 1)], "spawns": [ok_spawn("Read only.")] }),
    ));
    cases.push(with(
        claude("claude-space-no-bridge"),
        json!({ "space": space.clone(), "connection": false, "turns": [user("hello", "m-1", 1)], "spawns": [] }),
    ));
    cases.push(with(
        claude("claude-space-bad-id"),
        json!({ "space": with(space.clone(), json!({ "workspaceId": "not-a-space" })),
            "turns": [user("hello", "m-1", 1)], "spawns": [] }),
    ));
    // The CLI never acknowledges the steering interrupt: after the (shortened)
    // timeout the guidance goes through its input stream.
    let mut unacked = cases[7].clone();
    unacked["name"] = json!("claude-interrupt-timeout");
    unacked["interruptAckMs"] = json!(400);
    unacked["spawns"][0] = json!(["@read", INIT,
        json!({ "type": "assistant", "message": { "id": "s1", "content": [
            { "type": "text", "text": "Checking the tests." },
            { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "echo steer-marker" } }] } }).to_string(),
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
        "@read",
        "@ack-user",
        // The tool turn ends, then the submitted guidance runs as its own turn.
        ok_result("Checked the tests."),
        assistant("s2", "README updated too."),
        ok_result("Fixed and README updated."),
        "@exit 0"]);
    cases.push(unacked);
    // The CLI reports a cancellation but never acknowledges the interrupt:
    // the timeout fails the run instead of submitting the guidance.
    let mut cancelled = cases[7].clone();
    cancelled["name"] = json!("claude-interrupt-timeout-cancelled");
    cancelled["interruptAckMs"] = json!(400);
    cancelled["spawns"][0] = json!(["@read", INIT,
        json!({ "type": "assistant", "message": { "id": "s1", "content": [
            { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "echo steer-marker" } }] } }).to_string(),
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
        "@read",
        r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["[Request interrupted by user]"]}"#,
        "@exit 0"]);
    cases.push(cancelled);
    let mut legacy = cases[0].clone();
    legacy["name"] = json!("claude-null-generation-resume");
    legacy["sessionContext"] = json!({ "conversationGeneration": null,
        "clearedAt": "2001-01-01T00:00:00.000Z" });
    cases.push(legacy);
    cases.extend(vendor_scenarios());
    cases
}

/// Muse Code, Mistral Vibe and Grok Build through the worker: muse's per-run
/// home and session-log check, its allowance quota, vibe's buffered output and
/// per-launch `VIBE_HOME`, and each vendor's quota wording.
fn vendor_scenarios() -> Vec<Value> {
    let vendor = |name: &str, model: &str, extra: Value| {
        let mut s = json!({ "name": name, "model": model, "connection": true, "settings": {},
            "systemMessages": ["You are a test agent."], "maxIterations": 10, "maxTokenBudget": 0, "timeoutMs": 60_000 });
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    };
    // `muse serve`: initialize, initialized and the session open, then the turn.
    let muse_turn = |events: &[&str]| {
        let mut lines = vec![
            "@read".to_owned(),
            "@read".into(),
            "@read".into(),
            r#"{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"muse"}}}"#.into(),
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"__SID__"}}"#.into(),
            "@read".into(),
            r#"{"jsonrpc":"2.0","id":3,"result":{"turnId":"t1"}}"#.into(),
        ];
        lines.extend(events.iter().map(|&e| e.to_owned()));
        lines.push("@exit 0".into());
        json!(lines)
    };
    let answer = |text: &str| {
        json!({ "jsonrpc": "2.0", "method": "item/completed",
            "params": { "item": { "itemId": "a1", "kind": "agentMessage", "text": text } } })
        .to_string()
    };
    let completed =
        r#"{"jsonrpc":"2.0","method":"turn/completed","params":{"terminal":"completed"}}"#;
    let muse = |name: &str, extra: Value| {
        let mut s = vendor(
            name,
            "cli/muse",
            json!({ "bridgeTools": ["notes", "web_search"] }),
        );
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    };
    let a1 = answer("Muse one.");
    let a2 = answer("Muse two.");
    let grok_init = r#"{"type":"system","subtype":"init","session_id":"g-1","model":"grok-code-fast","tools":["search_tool","use_tool","octipus__notes"],"mcp_servers":[{"name":"octipus","status":"connected"}]}"#;
    vec![
        // muse keeps the session log: the second turn resumes it.
        muse(
            "muse-resume",
            json!({ "turns": [user("hello", "m-1", 1), user("again", "m-3", 3)],
            "spawns": [muse_turn(&["@muse-log", &a1, completed]), muse_turn(&[&a2, completed])] }),
        ),
        // muse no longer holds the session: the second turn starts cold.
        muse(
            "muse-session-log-gone",
            json!({ "turns": [user("hello", "m-1", 1), user("again", "m-3", 3)],
            "spawns": [muse_turn(&[&a1, completed]), muse_turn(&[&a2, completed])] }),
        ),
        // The vendor reports its allowance spent and the turn fails: quota
        // marked until the vendor's reset, QUOTA_EXHAUSTED.
        muse(
            "muse-allowance-spent",
            json!({ "turns": [user("go", "m-1", 1)],
            "spawns": [muse_turn(&[
                r#"{"jsonrpc":"2.0","method":"usage/changed","params":{"window":{"usedPercent":100,"resetsAtMs":1922313600000}}}"#,
                r#"{"jsonrpc":"2.0","method":"turn/completed","params":{"terminal":"failed","error":{"message":"allowance spent"}}}"#])] }),
        ),
        muse(
            "muse-quota-stderr",
            json!({ "turns": [user("go", "m-1", 1)],
            "spawns": [["@read", "@stderr You have reached your subscription limit.", "@quit 1"]] }),
        ),
        // Buffered JSON at exit, no usage: character estimate; VIBE_HOME removed.
        vendor(
            "vibe-buffered",
            "cli/vibe",
            json!({ "turns": [user("vibe it", "m-1", 1)],
            "spawns": [[r#"[{"role":"user","content":"vibe it"},"#,
                r#"{"role":"assistant","content":"Vibe answer."}]"#, "@exit 0"]] }),
        ),
        vendor(
            "vibe-quota",
            "cli/vibe",
            json!({ "turns": [user("go", "m-1", 1)],
            "spawns": [["@stderr Error: rate limit reached", "@quit 2"]] }),
        ),
        vendor(
            "grok-run",
            "cli/grok",
            json!({ "settings": { "model": "grok-code-fast" }, "turns": [user("grok it", "m-1", 1)],
            "spawns": [[grok_init,
                r#"{"type":"assistant","message":{"id":"g1","content":[{"type":"text","text":"Grok done."}],"usage":{"input_tokens":8,"output_tokens":2}}}"#,
                r#"{"type":"result","subtype":"success","result":"Grok done.","num_turns":1,"usage":{"input_tokens":8,"output_tokens":5}}"#,
                "@exit 0"]] }),
        ),
        vendor(
            "grok-quota",
            "cli/grok",
            json!({ "turns": [user("go", "m-1", 1)],
            "spawns": [["@stderr Error: 429 rate limit exceeded for this API key", "@quit 1"]] }),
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
    for b in ["claude", "codex", "grok", "vibe", "muse"] {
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
                let mut spawn = json!({ "argv": argv, "cwd": read("cwd").trim_end(), "env": read("env").lines().collect::<Vec<_>>(), "stdin": read("stdin") });
                // The muse settings / vibe config as launched, when the vendor has one.
                for (file, key) in [("muse-settings", "museSettings"), ("vibe-config", "vibeConfig")] {
                    if let Ok(text) = fs::read_to_string(out.join(file)) {
                        spawn[key] = json!(text);
                    }
                }
                spawn
            })
            .collect(),
    )
}

/// The server environment of both sides; the scenario's fake `bin/` leads
/// PATH (Codex MCP discovery runs `codex` from it).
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

/// The Rust host: the same behaviour as the peer's mocks.
struct Host {
    s: Value,
    root: PathBuf,
    sessions: Mutex<Value>,
    log: Log,
    events: Mutex<Vec<Value>>,
    triggers: Mutex<Vec<Value>>,
    worker: Mutex<Weak<CliWorker>>,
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
        let st = QuotaStatus {
            exhausted: self.s["quotaExhausted"] == json!(true),
            resets_at: self.s["quotaResetsAt"].as_str().map(str::to_owned),
        };
        Box::pin(async move { Ok(st) })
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
        after: &Cursor,
        _g: &str,
    ) -> BoxFuture<'_, Result<Vec<ContextRow>, String>> {
        let rows: Vec<ContextRow> = self.s["contextRows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r["createdAt"].as_str().unwrap() > after.created_at.as_str())
            .map(|r| serde_json::from_value(r).unwrap())
            .collect();
        Box::pin(async move { Ok(rows) })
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
        skip_native: bool,
    ) -> BoxFuture<'_, Result<(Vec<(String, String)>, Vec<String>), String>> {
        if self.s["assertSpaceIsolation"] == true {
            assert!(skip_native, "space run enabled the native host environment");
            let home = env.iter().find(|(k, _)| k == "HOME").unwrap().1.clone();
            assert!(Path::new(&home).is_dir());
            push(&self.log, "runtimeHomes", json!(home));
        }
        if self.s["runtimeEnvError"] == true {
            return Box::pin(async { Err("runtime environment unavailable".into()) });
        }
        let secrets: Vec<String> = self.s["secrets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        Box::pin(async move { Ok((env, secrets)) })
    }
    fn build_caches(&self) -> Result<Option<(Vec<String>, Vec<(String, String)>)>, String> {
        assert_ne!(
            self.s["assertSpaceIsolation"], true,
            "space run requested personal build caches"
        );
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
        let (answer, error) = (
            self.s
                .get("permission")
                .cloned()
                .unwrap_or(json!({ "behavior": "deny", "message": "no" })),
            self.s["permissionError"].as_str().map(str::to_owned),
        );
        let delay = self.s["permissionDelayMs"].as_u64().unwrap_or(0);
        Some(Arc::new(move |event: Value| {
            let (answer, error) = (answer.clone(), error.clone());
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                if let Some(e) = error {
                    return Err(e);
                }
                Ok(
                    json!({ "type": "control_response", "response": { "subtype": "success", "request_id": event["request_id"], "response": answer } }),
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
            && let Some(w) = self.worker.lock().unwrap().upgrade()
        {
            if let Some(m) = t["steer"].as_str() {
                let mut message = Message::user(m);
                // A steer's images (S4 step 5): `{ mimeType, data }`.
                if let Some(images) = t["images"].as_array() {
                    message.images = images
                        .iter()
                        .map(|i| octipus_tools::cli_agent::args::CliImage {
                            path: "shot.png".into(),
                            mime_type: i["mimeType"].as_str().unwrap().into(),
                            data: i["data"].as_str().unwrap().into(),
                        })
                        .collect();
                }
                let _ = w.steer(message);
            }
            if t["stop"] == json!(true) {
                w.stop();
            }
        }
    }
}

async fn rust_trace(root: &Path, s: &Value) -> Value {
    let name = s["name"].as_str().unwrap();
    let dir = root.join(name);
    let session_id = format!("session-{name}");
    let mut context = json!({ "devMode": true, "projectPath": dir.join("work") });
    if let Some(extra) = s["sessionContext"].as_object() {
        context.as_object_mut().unwrap().extend(extra.clone());
    }
    let generation = octipus_tools::cli_agent::session_store::session_generation(&context);
    let host = Arc::new(Host {
        s: s.clone(),
        root: dir.clone(),
        sessions: Mutex::new(context),
        log: Arc::default(),
        events: Mutex::default(),
        triggers: Mutex::new(s["triggers"].as_array().cloned().unwrap_or_default()),
        worker: Mutex::new(Weak::new()),
    });
    let env = process_env(root, name);
    let setup = WorkerSetup {
        agent_id: format!("agent-{name}"),
        session_id: session_id.clone(),
        model: s["model"].as_str().unwrap().into(),
        role: s["role"].as_str().unwrap_or("general").into(),
        root: s["root"] != json!(false),
        resume_key: s["resumeKey"].as_str().map(str::to_owned),
        room: false,
        space: s.get("space").map(|sp| SpaceRun {
            workspace_id: sp["workspaceId"].as_str().unwrap().into(),
            github_token: sp["token"].as_str().map(|t| Secret(t.into())),
            may_write: sp["mayWrite"] == json!(true),
            author: sp.get("author").map(|a| GitAuthor {
                name: a["name"].as_str().unwrap().into(),
                email: a["email"].as_str().unwrap().into(),
            }),
            guest_folders: None,
        }),
        interrupt_ack: s["interruptAckMs"]
            .as_u64()
            .map_or(INTERRUPT_ACK, std::time::Duration::from_millis),
        max_iterations: u32::try_from(s["maxIterations"].as_u64().unwrap_or(10)).unwrap(),
        max_token_budget: s["maxTokenBudget"].as_u64().unwrap_or(0),
        timeout_ms: s["timeoutMs"].as_u64().unwrap_or(60_000),
        context_window_size: 32_000,
        workspace_cwd: dir.join("work"),
        borrowed_project: true,
        worktree_cwd: None,
        images: Vec::new(),
        connection: (s["connection"] == json!(true)).then(|| CliConnection {
            url: "http://127.0.0.1:4555".into(),
            key: "cap-key".into(),
            conversation_id: Some(session_id.clone()),
            plan_mode: false,
            max_iterations: Some(10.0),
            ..CliConnection::default()
        }),
        prompt_dumps: true,
        shell_guard: false,
        shell_guard_hook: None,
        bridge_tool_names: serde_json::from_value(s["bridgeTools"].clone()).unwrap_or_default(),
        mcp: McpLaunch {
            command: "<NODE>".into(),
            args: vec!["<ENTRY>".into()],
        },
        tmp_dir: root.join("tmp"),
        home: root.join("home"),
        workspace_root: root.join("workspace"),
        process_env: env,
    };
    let tools: Vec<ToolDef> = serde_json::from_value(s["tools"].clone()).unwrap_or_default();
    let worker = Arc::new(CliWorker::new(setup, host.clone(), tools));
    *host.worker.lock().unwrap() = Arc::downgrade(&worker);
    let system: Vec<String> =
        serde_json::from_value(s["systemMessages"].clone()).unwrap_or_default();
    worker.update_turn(|t| {
        *t = TurnState {
            system_messages: system,
            generation,
            ..TurnState::default()
        }
    });
    let mut turns = Vec::new();
    for turn in s["turns"].as_array().unwrap() {
        let added: Vec<Message> = serde_json::from_value(turn["messages"].clone()).unwrap();
        let cursor: Option<Cursor> = serde_json::from_value(turn["userCursor"].clone()).ok();
        worker.update_turn(|t| {
            t.turn_start = t.messages.len();
            t.messages.extend(added);
            t.user_cursor = cursor;
        });
        match worker.execute_cli(ExecOpts::default()).await {
            Ok(result) => {
                worker.update_turn(|t| {
                    t.messages.push(Message {
                        id: None,
                        role: "assistant".into(),
                        content: result.clone(),
                        images: Vec::new(),
                    });
                });
                turns.push(json!({ "result": result }));
            }
            Err(e) => {
                let mut err = json!({ "name": match e.kind { CliErrorKind::Budget { .. } => "BudgetExceededError", CliErrorKind::Quota { .. } => "ClassifiedError", _ => "Error" },
                    "message": e.message });
                if let CliErrorKind::Quota { resets_at, .. } = &e.kind
                    && e.diagnostics.is_some()
                {
                    // Node's post-run ClassifiedError carries metadata.resetsAt (undefined is dropped).
                    if let Some(r) = resets_at {
                        err["resetsAt"] = json!(r);
                    }
                }
                if let Some(d) = e.diagnostics {
                    err["diagnostics"] = d;
                }
                turns.push(json!({ "error": err }));
            }
        }
    }
    worker.finish();
    let snap = worker.snapshot();
    let log = Value::Object(host.log.lock().unwrap().clone());
    let cli_sessions = host
        .sessions
        .lock()
        .unwrap()
        .get("cliSessions")
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "name": name, "turns": turns, "events": host.events.lock().unwrap().clone(), "log": log,
        "cliSessions": cli_sessions,
        "state": {
            "messages": snap.messages, "steeringQueue": snap.steering_queue, "iteration": snap.iteration,
            "maxIterations": snap.max_iterations, "totalTokens": snap.total_tokens, "billableTokens": snap.billable_tokens,
            "aborted": snap.aborted, "budgetExceeded": snap.budget_exceeded, "abortReason": snap.abort_reason,
            "runError": snap.run_error,
            "metadata": { "cliRun": snap.metadata.get("cliRun").cloned().unwrap_or(Value::Null),
                "cliContext": snap.metadata.get("cliContext").cloned().unwrap_or(Value::Null) },
            "diagnostics": snap.diagnostics,
        },
        "counters": worker.side_effect_counters(),
        "tmpLeft": tmp_left(root),
        "spawns": spawns(&dir),
    })
}

/// Per-launch vendor scratch (muse home, `VIBE_HOME`, grok home) left in `<tmp>/octipus-cli`.
fn tmp_left(root: &Path) -> Vec<String> {
    let mut left: Vec<String> = fs::read_dir(root.join("tmp/octipus-cli"))
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| {
            ["muse-home-", "vibe-home-", "grok-"]
                .iter()
                .any(|p| n.starts_with(p))
        })
        .collect();
    left.sort();
    left
}

async fn rust_traces(root: &Path) -> Vec<Value> {
    let _serial = SERIAL.lock().await;
    let mut out = Vec::new();
    for s in scenarios() {
        prepare(root, &s);
        out.push(rust_trace(root, &s).await);
    }
    out
}

/// Placeholders for what differs per run: paths, UUIDs, timestamps, scratch
/// names (and, for the fixture, fingerprints), numbered in order of appearance.
fn normalise(t: &Value, root: &Path, fingerprints: bool) -> Value {
    // Log channels are independent chains: compare them by name, not first-write order.
    let mut t = t.clone();
    if let Some(log) = t.get_mut("log").and_then(Value::as_object_mut) {
        log.sort_keys();
    }
    // Each side's os temp dir holds its space tool homes.
    let text = Regex::new(r#"(?:/[^/\s"'=\\]+)*/octipus-space-home-[A-Za-z0-9_]+"#)
        .unwrap()
        .replace_all(&t.to_string(), "<SPACE_HOME>")
        .into_owned();
    let mut text = text.replace(&root.to_string_lossy().into_owned(), "<ROOT>");
    let numbered = |re: &str, tag: &str, text: &mut String| {
        let re = Regex::new(re).unwrap();
        let mut seen: Vec<String> = Vec::new();
        *text = re
            .replace_all(text, |c: &regex::Captures| {
                // The first group, when there is one, is the part replaced.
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
    numbered(
        r"octipus-cli/((?:muse-home|vibe-home|grok)-[A-Za-z0-9_]+)",
        "SCRATCH",
        &mut text,
    );
    // muse's workspace root is a hash of the (per-run) working directory.
    numbered(r"muse-ws/([0-9a-f]{16})", "MUSE_WS", &mut text);
    // Grok's state directory is a hash of its login path and workspace.
    numbered(r"grok-build/([0-9a-f]{64})", "GROK_STATE", &mut text);
    if fingerprints {
        numbered(r#""fingerprint":"([0-9a-f]{16})""#, "FP", &mut text);
    }
    // The owned temp dir is named after the uid, which differs per machine.
    let text = Regex::new(r"octipus-owned-temp-\d+")
        .unwrap()
        .replace_all(&text, "octipus-owned-temp-<UID>")
        .into_owned();
    let text = Regex::new(r"202\d-\d\d-\d\dT\d\d[:-]\d\d[:-]\d\d[.-]\d{3}Z")
        .unwrap()
        .replace_all(&text, "<TS>");
    // Inputs use 2001 and 2030, so only clock readings (202x) are replaced.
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

/// Node recorded this Codex case over `codex exec`, which was removed on
/// 2026-12-29. It now runs over the app-server; everything but the launch is
/// still compared with Node's trace (see `cli_agent_run_parity`).
const EXEC_RECORDED: [&str; 1] = ["codex-thread"];

fn recorded() -> Vec<Value> {
    serde_json::from_str(&fs::read_to_string(fixture()).expect("fixtures/cli-agent-worker.json"))
        .unwrap()
}

fn temp_root() -> (tempfile::TempDir, PathBuf) {
    let guard = tempfile::Builder::new()
        .prefix("cli-worker-")
        .tempdir()
        .unwrap();
    let parent = fs::canonicalize(guard.path()).unwrap();
    // Muse's prompt includes the workspace path, even when usage is estimated.
    // Keep its UTF-16 length fixed across checkout and TMPDIR locations so the
    // fixture pins actual token counts without normalising away accounting bugs.
    let padding = 256_usize
        .checked_sub(parent.to_string_lossy().encode_utf16().count() + 1)
        .expect("test temporary directory must leave room for a 256-character root");
    assert!(padding > 0);
    let root = parent.join("x".repeat(padding));
    fs::create_dir(&root).unwrap();
    for d in ["home", "tmp", "workspace", "runtime/bin"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    (guard, root)
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_worker_matches_the_recorded_fixture() {
    let (_guard, root) = temp_root();
    let rust: Vec<Value> = rust_traces(&root)
        .await
        .iter()
        .map(|t| normalise(t, &root, true))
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

/// Every behaviour the scenarios pin shows up in the fixture.
#[test]
fn worker_fixture_is_not_degenerate() {
    let text = Value::Array(recorded()).to_string();
    for needle in [
        "--resume",
        "[assistant] First answer.",
        "\"record\":null",
        "Recovered.",
        "Short enough.",
        "Token budget exceeded for agent-claude-budget-kill",
        "CLI agent exceeded its turn limit",
        "Claude Code::task-7",
        "updatedInput",
        "CLI permission protocol failed: approval service down",
        "steering_wakeup",
        "steering_submitted",
        "steering_delivered",
        "Also update the README.",
        "\"stopped\":true",
        "Quota exhausted for Claude Code",
        "2030-12-01T00:00:00.000Z",
        "[REDACTED_CREDENTIAL]",
        "\"estimated\":true",
        "th-1",
        "CLI configuration",
        "cli-native:Bash",
        "Checking the tests.",
        "## CLI args",
        "HOME=<SPACE_HOME>",
        "GIT_CONFIG_KEY_1=credential.https://github.com.helper",
        "CLAUDE_CONFIG_DIR=<ROOT>/home/.claude",
        "needs the Octipus bridge, which did not start",
        "space tool home: not a space id: not-a-space",
        "did not finish the steering interrupt within 30 seconds",
        "interrupt acknowledgement timed out; queued steering was not delivered",
        "session/resume",
        "mcp__octipus__notes",
        "Quota exhausted for Muse Code",
        "Quota exhausted for Mistral Vibe",
        "Quota exhausted for Grok Build",
        "VIBE_HOME=<ROOT>/tmp/octipus-cli/<SCRATCH",
        "GROK_HOME=",
        "Vibe answer.",
        "Grok done.",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

#[test]
fn boundary_scenarios_pin_outcomes() {
    let traces = recorded();
    let case = |name| traces.iter().find(|t| t["name"] == name).unwrap();
    let exact = case("claude-budget-exact");
    assert_eq!(exact["state"]["budgetExceeded"], true);
    assert_eq!(exact["turns"][0]["error"]["name"], "BudgetExceededError");
    assert_eq!(exact["spawns"].as_array().unwrap().len(), 1);
    let below = case("claude-budget-one-below");
    assert_eq!(below["state"]["billableTokens"], 17);
    assert_eq!(below["state"]["budgetExceeded"], false);
    assert_eq!(below["turns"][0]["result"], "At boundary.");
    let denied = case("claude-permission-denied");
    let stdin = denied["spawns"][0]["stdin"].as_str().unwrap();
    let answer: Value = serde_json::from_str(stdin.lines().nth(1).unwrap()).unwrap();
    assert_eq!(answer["response"]["response"]["behavior"], "deny");
    assert_eq!(answer["response"]["response"]["message"], "Policy refused");
    let exhausted = case("claude-prompt-retry-exhausted");
    assert_eq!(exhausted["spawns"].as_array().unwrap().len(), 2);
    assert!(
        exhausted["turns"][0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Prompt is too long")
    );
    let burst = case("claude-steering-burst");
    assert_eq!(burst["state"]["steeringQueue"], json!([]));
    assert_eq!(burst["turns"][0]["result"], "Fixed and README updated.");
    let input = burst["spawns"][0]["stdin"].as_str().unwrap();
    assert_eq!(input.matches("Also update the README.").count(), 1);
    assert_eq!(input.matches("\"subtype\":\"interrupt\"").count(), 1);
    let legacy = case("claude-null-generation-resume");
    assert!(
        legacy["spawns"][1]["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("--resume"))
    );
    assert_eq!(
        legacy["cliSessions"]["Claude Code"]["generation"],
        "2001-01-01T00:00:00.000Z"
    );
}

#[test]
fn vendor_scenarios_pin_worker_outcomes() {
    let traces = recorded();
    let case = |name| traces.iter().find(|t| t["name"] == name).unwrap();
    let open = |t: &Value, n: usize| {
        t["spawns"][n]["stdin"]
            .as_str()
            .unwrap()
            .lines()
            .nth(2)
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .unwrap()
    };
    // Session log kept: the second launch resumes the first one's session.
    let resumed = case("muse-resume");
    assert_eq!(open(resumed, 1)["method"], "session/resume");
    assert_eq!(
        open(resumed, 0)["params"]["sessionId"],
        open(resumed, 1)["params"]["sessionId"]
    );
    // Session log gone: the second launch starts cold under a new id.
    let cold = case("muse-session-log-gone");
    assert_eq!(open(cold, 1)["method"], "session/start");
    assert_ne!(
        open(cold, 0)["params"]["sessionId"],
        open(cold, 1)["params"]["sessionId"]
    );
    // Allowance spent: one quota mark with the vendor's reset, QUOTA_EXHAUSTED.
    let spent = case("muse-allowance-spent");
    assert_eq!(
        spent["log"]["quota"],
        json!([{ "key": "muse-code", "resetsAt": "2030-12-01T00:00:00.000Z" }])
    );
    assert_eq!(spent["turns"][0]["error"]["name"], "ClassifiedError");
    assert_eq!(
        spent["turns"][0]["error"]["resetsAt"],
        "2030-12-01T00:00:00.000Z"
    );
    // Vibe: the buffered answer, a character estimate, its VIBE_HOME seen and removed.
    let vibe = case("vibe-buffered");
    assert_eq!(vibe["turns"][0]["result"], "Vibe answer.");
    assert_eq!(
        vibe["log"]["usage"][0]["record"]["usage"]["estimated"],
        true
    );
    assert!(
        vibe["spawns"][0]["vibeConfig"]
            .as_str()
            .unwrap()
            .contains("name = \"octipus\"")
    );
    for t in &traces {
        assert_eq!(t["tmpLeft"], json!([]), "{} left scratch behind", t["name"]);
    }
    for (name, key) in [
        ("muse-quota-stderr", "muse-code"),
        ("vibe-quota", "mistral-vibe"),
        ("grok-quota", "grok-build"),
    ] {
        let t = case(name);
        assert_eq!(t["log"]["quota"][0]["key"], key, "{name}");
        assert_eq!(t["turns"][0]["error"]["name"], "ClassifiedError", "{name}");
    }
    assert_eq!(case("grok-run")["turns"][0]["result"], "Grok done.");
}

/// A failed Muse turn is a quota error only for a numeric allowance >= 100.
/// Exercise the parser, worker classification, quota host and cleanup together,
/// with the same inputs sent through Node's real worker.
#[tokio::test(flavor = "multi_thread")]
async fn muse_allowance_boundaries_match_node() {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    assert_eq!(root.to_string_lossy().encode_utf16().count(), 256);
    let template = vendor_scenarios()
        .into_iter()
        .find(|s| s["name"] == "muse-allowance-spent")
        .unwrap();
    let cases: Vec<Value> = [
        ("below", json!(99.999)),
        ("exact", json!(100)),
        ("above", json!(100.001)),
        ("negative", json!(-1)),
        ("null", Value::Null),
        ("string", json!("100")),
    ]
    .into_iter()
    .map(|(name, used)| {
        let mut s = template.clone();
        s["name"] = json!(format!("muse-boundary-{name}"));
        s["spawns"][0][7] = json!(
            json!({ "jsonrpc": "2.0", "method": "usage/changed",
                "params": { "window": { "usedPercent": used, "resetsAtMs": 1_922_313_600_000_i64 } } })
            .to_string()
        );
        // Avoid quota keywords: only the allowance can classify this failure.
        s["spawns"][0][8] = json!(
            json!({ "jsonrpc": "2.0", "method": "turn/completed",
                "params": { "terminal": "failed", "error": { "message": "turn failed" } } })
            .to_string()
        );
        s
    })
    .collect();
    for s in &cases {
        prepare(&root, s);
    }
    let node = saved::saved("cli-agent-worker", "muse allowance");
    for (s, expected) in cases.iter().zip(node.as_array().unwrap()) {
        prepare(&root, s);
        let actual = rust_trace(&root, s).await;
        assert_same(
            std::slice::from_ref(expected),
            &[normalise(&actual, &root, true)],
            "Muse allowance boundary vs Node",
        );
        let exhausted = matches!(
            s["name"].as_str().unwrap(),
            "muse-boundary-exact" | "muse-boundary-above"
        );
        assert_eq!(
            actual["log"]["quota"]
                .as_array()
                .is_some_and(|q| !q.is_empty()),
            exhausted,
            "{}",
            s["name"]
        );
        assert_eq!(
            actual["turns"][0]["error"]["name"] == "ClassifiedError",
            exhausted,
            "{}",
            s["name"]
        );
        if exhausted {
            assert_eq!(
                actual["turns"][0]["error"]["resetsAt"],
                "2030-12-01T00:00:00.000Z"
            );
        }
        assert!(actual["turns"][0].get("error").is_some());
        assert_eq!(actual["tmpLeft"], json!([]));
        assert_eq!(actual["spawns"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn space_vendor_config_defaults_and_overrides() {
    use octipus_tools::cli_agent::worker::cli_space_env;
    use octipus_tools::environment::create_space_tool_home;

    let home = create_space_tool_home("0b5e1f7a-1c2d-4e3f-8a9b-0c1d2e3f4a5b", None, None).unwrap();
    for (server_home, overrides, expected) in [
        (
            Some("/server home"),
            None,
            Some(("/server home/.claude", "/server home/.codex")),
        ),
        (
            Some("/server home"),
            Some(("/vendor/claude", "/vendor/codex")),
            Some(("/vendor/claude", "/vendor/codex")),
        ),
        (Some("/server home"), Some(("", "")), Some(("", ""))),
        (Some(""), None, None),
        (None, None, None),
    ] {
        let mut env = vec![
            ("PATH".into(), TEST_PATH.into()),
            ("SSH_AUTH_SOCK".into(), "/host/agent.sock".into()),
            ("GIT_CONFIG_KEY_99".into(), "user.name".into()),
            ("GIT_CONFIG_VALUE_99".into(), "host user".into()),
        ];
        if let Some(value) = server_home {
            env.push(("HOME".into(), value.into()));
        }
        if let Some((claude, codex)) = overrides {
            env.push(("CLAUDE_CONFIG_DIR".into(), claude.into()));
            env.push(("CODEX_HOME".into(), codex.into()));
        }
        let env = cli_space_env(env, &home);
        let get = |key| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("HOME"), home.dir.to_str());
        assert_eq!(get("PATH"), Some(TEST_PATH));
        assert_eq!(get("SSH_AUTH_SOCK"), None);
        assert_eq!(get("GIT_CONFIG_KEY_99"), None);
        assert_eq!(get("GIT_CONFIG_VALUE_99"), None);
        assert_eq!(get("CLAUDE_CONFIG_DIR"), expected.map(|e| e.0));
        assert_eq!(get("CODEX_HOME"), expected.map(|e| e.1));
    }
    assert_eq!(INTERRUPT_ACK, std::time::Duration::from_secs(30));
}

#[tokio::test(flavor = "multi_thread")]
async fn space_invocations_use_fresh_homes_and_remove_them_on_exit() {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    for fail_second in [false, true] {
        let mut scenario = scenarios()
            .into_iter()
            .find(|s| s["name"] == "claude-space-read-only")
            .unwrap();
        scenario["assertSpaceIsolation"] = json!(true);
        scenario["turns"]
            .as_array_mut()
            .unwrap()
            .push(user("again", "m-2", 2));
        let second = if fail_second {
            json!(["@read", INIT, "@quit 1"])
        } else {
            scenario["spawns"][0].clone()
        };
        scenario["spawns"].as_array_mut().unwrap().push(second);
        prepare(&root, &scenario);
        let trace = rust_trace(&root, &scenario).await;
        assert_eq!(trace["spawns"].as_array().unwrap().len(), 2);
        assert_eq!(trace["turns"][0]["result"], "Read only.");
        assert_eq!(trace["turns"][1].get("error").is_some(), fail_second);
        let homes: Vec<_> = trace["spawns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|spawn| {
                let home = spawn["env"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .find_map(|e| e.strip_prefix("HOME="))
                    .unwrap();
                assert!(Path::new(home).is_absolute());
                assert!(
                    Path::new(home)
                        .file_name()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .starts_with("octipus-space-home-")
                );
                assert!(
                    !Path::new(home).exists(),
                    "tool home survived invocation: {home}"
                );
                home
            })
            .collect();
        assert_ne!(
            homes[0], homes[1],
            "vendor resume must not reuse a tool home"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn space_home_is_removed_when_runtime_setup_fails_before_spawn() {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    let mut scenario = scenarios()
        .into_iter()
        .find(|s| s["name"] == "claude-space-read-only")
        .unwrap();
    scenario["assertSpaceIsolation"] = json!(true);
    scenario["runtimeEnvError"] = json!(true);
    prepare(&root, &scenario);
    let trace = rust_trace(&root, &scenario).await;
    assert_eq!(trace["spawns"], json!([]));
    assert_eq!(
        trace["turns"][0]["error"]["message"],
        "runtime environment unavailable"
    );
    let homes = trace["log"]["runtimeHomes"].as_array().unwrap();
    assert_eq!(homes.len(), 1);
    assert!(!Path::new(homes[0].as_str().unwrap()).exists());
}

#[test]
fn space_and_interrupt_scenarios_pin_delivery_and_refusal() {
    let traces = recorded();
    let case = |name| traces.iter().find(|t| t["name"] == name).unwrap();
    for name in ["claude-space-no-bridge", "claude-space-bad-id"] {
        let trace = case(name);
        assert_eq!(trace["spawns"], json!([]));
        assert_eq!(trace["state"]["iteration"], 0);
        assert!(trace["turns"][0].get("error").is_some());
    }
    let delivered = case("claude-interrupt-timeout");
    let cancelled = case("claude-interrupt-timeout-cancelled");
    for (trace, delivered_count) in [(delivered, 1), (cancelled, 0)] {
        let input = trace["spawns"][0]["stdin"].as_str().unwrap();
        assert_eq!(input.matches("\"subtype\":\"interrupt\"").count(), 1);
        assert_eq!(
            input.matches("Also update the README.").count(),
            delivered_count
        );
        let messages = trace["state"]["messages"].as_array().unwrap();
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["role"] == "user" && m["content"] == "Also update the README.")
                .count(),
            delivered_count
        );
    }
    assert_eq!(delivered["state"]["steeringQueue"], json!([]));
    assert_eq!(delivered["turns"][0]["result"], "Fixed and README updated.");
    assert_eq!(
        cancelled["state"]["steeringQueue"],
        json!([{"role":"user", "content":"Also update the README."}])
    );
    assert_eq!(
        cancelled["turns"][0]["error"]["message"],
        "Claude Code failed during execution: interrupt acknowledgement timed out; queued steering was not delivered"
    );
}

/// A Claude Code that takes live input, busy with one long command. `steps`
/// follow its `Bash` call; the fixture's Claude names no version and keeps the
/// interrupt.
async fn live_claude(name: &str, extra: &Value, steps: Vec<String>) -> (Value, Vec<Value>) {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    let mut lines = vec![
        "@read".to_owned(),
        r#"{"type":"system","subtype":"init","session_id":"vendor-1","claude_code_version":"2.1.286"}"#.to_owned(),
        json!({ "type": "assistant", "message": { "id": "s1", "content": [
            { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "make steer-marker" } }] } })
        .to_string(),
    ];
    lines.extend(steps);
    let mut scenario = scenarios()[7].clone();
    let fields = scenario.as_object_mut().unwrap();
    // No turn limit, the default: a message must not wrap it to 0.
    fields.extend(
        json!({ "name": name, "spawns": [lines], "maxIterations": u32::MAX })
            .as_object()
            .unwrap()
            .clone(),
    );
    fields.extend(extra.as_object().unwrap().clone());
    prepare(&root, &scenario);
    let trace = rust_trace(&root, &scenario).await;
    // The prompt first, then what the run added.
    let sent = trace["spawns"][0]["stdin"]
        .as_str()
        .unwrap()
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (trace, sent)
}

fn background(tasks: &[&str]) -> String {
    let tasks: Vec<Value> = tasks.iter().map(|t| json!({ "task_id": t })).collect();
    json!({ "type": "system", "subtype": "background_tasks_changed", "tasks": tasks }).to_string()
}

const READ: &str =
    r#"{"type":"user","uuid":"__UUID__","message":{"role":"user","content":"read"}}"#;
const MOVED: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Command was moved to the background"}]}}"#;

/// A person's message does not wait for a long command: Claude moves it to the
/// background and reads the message. The input stays open for the next message
/// until Claude has reported on the command.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_message_does_not_wait_for_a_long_command() {
    let (trace, sent) = live_claude(
        "claude-live-person",
        &json!({ "triggers": [
            { "when": "steer-marker", "steer": "How far are you?" },
            { "when": "\"status\":\"completed\"", "steer": "And the tests?" }] }),
        vec![
            "@read".into(),
            background(&["b1"]),
            MOVED.into(),
            READ.into(),
            assistant("s2", "The build runs."),
            ok_result("The build runs."),
            "@ack-user".into(),
            assistant("s3", "Next."),
            ok_result("Next."),
            background(&[]),
            assistant("s4", "Built and tested."),
            ok_result("Built and tested."),
            "@exit 0".into(),
        ],
    )
    .await;
    assert_eq!(
        trace["turns"][0]["result"], "Built and tested.",
        "{trace:#}"
    );
    assert_eq!(sent.len(), 2, "{sent:?}");
    for (frame, text) in sent.iter().zip(["How far are you?", "And the tests?"]) {
        assert_eq!(frame["message"]["content"], text);
        assert_eq!(frame["priority"], "now");
        assert_eq!(frame["origin"], json!({ "kind": "human" }));
    }
    assert_eq!(trace["state"]["steeringQueue"], json!([]));
}

/// A person's steer with an image goes in as the text and the image (S4 step 5).
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_steer_carries_its_images() {
    let (trace, sent) = live_claude(
        "claude-live-image",
        &json!({ "triggers": [
            { "when": "steer-marker", "steer": "Like this one.", "images": [{ "mimeType": "image/png", "data": "iVBORw0K" }] }] }),
        vec![
            "@read".into(),
            READ.into(),
            assistant("s2", "Done like the picture."),
            ok_result("Done like the picture."),
            "@exit 0".into(),
        ],
    )
    .await;
    assert_eq!(
        trace["turns"][0]["result"], "Done like the picture.",
        "{trace:#}"
    );
    assert_eq!(
        sent[0]["message"]["content"],
        json!([
            { "type": "text", "text": "Like this one." },
            { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "iVBORw0K" } }
        ]),
        "{sent:?}"
    );
    assert_eq!(sent[0]["priority"], "now");
}

/// An urgent message would withdraw an open permission request, so it waits for
/// the answer to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_persons_message_leaves_an_open_permission_request_alone() {
    let (trace, sent) = live_claude(
        "claude-live-permission",
        &json!({ "permission": { "behavior": "allow", "updatedInput": {} }, "permissionDelayMs": 4500 }),
        vec![
            r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{}}}"#.into(),
            "@read".into(),
            "@read".into(),
            MOVED.into(),
            READ.into(),
            ok_result("Read."),
            "@exit 0".into(),
        ],
    )
    .await;
    assert_eq!(trace["turns"][0]["result"], "Read.", "{trace:#}");
    assert_eq!(sent[0]["type"], "control_response", "{sent:?}");
    assert_eq!(sent[1]["message"]["content"], "Also update the README.");
}

/// A parent agent's message is an ordinary one. When it is still unread after
/// a few seconds, the command moves to the background.
#[tokio::test(flavor = "multi_thread")]
async fn a_parents_message_moves_a_long_command_without_posing_as_a_person() {
    let (trace, sent) = live_claude(
        "claude-live-parent",
        // Sent before the command starts.
        &json!({ "root": false, "triggers": [
            { "when": "\"status\":\"running\"", "steer": "Also update the README." }] }),
        vec![
            "@read".into(),
            "@read".into(),
            background(&["b1"]),
            MOVED.into(),
            READ.into(),
            ok_result("Read."),
            background(&[]),
            ok_result("Built."),
            "@exit 0".into(),
        ],
    )
    .await;
    assert_eq!(trace["turns"][0]["result"], "Built.", "{trace:#}");
    assert_eq!(sent[0]["message"]["content"], "Also update the README.");
    assert_eq!(sent[0].get("priority"), None);
    assert_eq!(sent[0].get("origin"), None);
    assert_eq!(sent[1]["request"]["subtype"], "background_tasks");
}

/// Includes fake CLI spawn, permission stdin/stdout relay and teardown.
/// Timing is diagnostic: host load must not turn this into a flaky gate.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual worker permission round-trip benchmark"]
async fn permission_round_trip_benchmark() {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    let scenario = scenarios()
        .into_iter()
        .find(|s| s["name"] == "claude-permission-relay")
        .unwrap();
    let mut samples = Vec::new();
    for n in 0..21 {
        prepare(&root, &scenario);
        let start = std::time::Instant::now();
        let trace = rust_trace(&root, &scenario).await;
        let elapsed = start.elapsed();
        assert_eq!(trace["turns"][0]["result"], "Listed.");
        assert_eq!(trace["spawns"].as_array().unwrap().len(), 1);
        if n > 0 {
            samples.push(elapsed);
        }
    }
    samples.sort_unstable();
    println!(
        "permission round-trip: 20 samples after warm-up; p50={:?}; p95={:?}; max={:?}",
        samples[9], samples[18], samples[19]
    );
}

/// Known issue #31: an interrupted Claude turn is classified by the worker's
/// own interrupt state, not by the vendor's diagnostic text. A cancellation
/// result with `stop_reason=null` (not on Node's list) or `tool_use`, and no
/// content, delivers the queued steering and finishes the turn without an
/// error.
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_turn_with_any_stop_reason_delivers_steering_issue31() {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    let base = scenarios()
        .into_iter()
        .find(|s| s["name"] == "claude-steering")
        .unwrap();
    for reason in ["null", "tool_use"] {
        let mut s = base.clone();
        s["name"] = json!(format!("claude-steering-stop-{reason}"));
        let diagnostic =
            format!("[ede_diagnostic] result_type=user last_content_type=n/a stop_reason={reason}");
        let mut lines = s["spawns"][0].as_array().unwrap().clone();
        let at = lines
            .iter()
            .position(|l| {
                l.as_str()
                    .is_some_and(|l| l.contains("error_during_execution"))
            })
            .unwrap();
        lines[at] = json!(
            json!({ "type": "result", "subtype": "error_during_execution", "is_error": true,
                "errors": [diagnostic] })
            .to_string()
        );
        s["spawns"][0] = Value::Array(lines);
        prepare(&root, &s);
        let trace = rust_trace(&root, &s).await;
        assert!(
            trace["turns"][0].get("error").is_none(),
            "{reason}: {}",
            trace["turns"][0]
        );
        assert_eq!(trace["turns"][0]["result"], "Fixed and README updated.");
        assert_eq!(trace["state"]["steeringQueue"], json!([]), "{reason}");
        let delivered = trace["state"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user" && m["content"] == "Also update the README.")
            .count();
        assert_eq!(delivered, 1, "{reason}");
    }
}

/// A Codex root session stored while Codex acknowledged guidance by id (an
/// extra `get_cli_run_context` parameter, until 2026-12-29) still resumes, as
/// does one stored with the plain tool (before that, and from now on); one
/// stored with other tools does not.
#[tokio::test]
async fn a_codex_session_from_before_the_ack_removal_resumes() {
    let _serial = SERIAL.lock().await;
    let (_guard, root) = temp_root();
    let base = scenarios()
        .into_iter()
        .find(|s| s["name"] == "codex-thread")
        .unwrap();
    let current = octipus_tools::cli_agent::worker::cli_run_context_tool();
    let stored_with = |parameters: Value| {
        let mut s = base.clone();
        s["tools"] = json!([{ "name": current.name, "description": current.description,
            "parameters": parameters }]);
        s
    };
    let ack = json!({ "type": "object", "properties": {
        "acknowledgeGuidanceIds": { "type": "array", "items": { "type": "string" },
            "description": "IDs of owner guidance handled or explicitly reported as blocked." } } });
    let other = json!({ "type": "object", "properties": { "x": { "type": "string" } } });
    let plain = current.parameters.clone();
    for (parameters, resumes) in [(ack, true), (plain, true), (other, false)] {
        let old = stored_with(parameters);
        prepare(&root, &old);
        let first = rust_trace(&root, &old).await;
        let stored = first["cliSessions"].clone();
        assert_eq!(stored["Codex CLI"]["id"], "th-1", "{first}");

        let mut now = base.clone();
        now["sessionContext"] = json!({ "cliSessions": stored });
        prepare(&root, &now);
        let second = rust_trace(&root, &now).await;
        let stdin = second["spawns"][0]["stdin"].as_str().unwrap();
        assert_eq!(
            stdin.contains(r#""method":"thread/resume""#),
            resumes,
            "{stdin}"
        );
        assert_eq!(
            stdin.contains(r#""method":"thread/start""#),
            !resumes,
            "{stdin}"
        );
    }
}
