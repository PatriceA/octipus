//! CLI tool bridge parity: every scenario starts a bridge with the same tools
//! and scripted executor, once through Node (`tests/cli-tool-bridge-peer.ts`:
//! Node's own `startCliToolBridge`) and once through
//! [`octipus_tools::cli_agent::bridge`], and drives both with the same HTTP
//! request sequence and the same commands (gate releases, run deactivation,
//! approval waits, close). The traces must be equal: every response's status
//! and body, transport errors, command replies, the executor's calls in order
//! and the `abandoned` / `undelivered` / `delivered` hooks.
//!
//! `fixtures/cli-tool-bridge.json` is Node's trace, recorded with
//! `RECORD_CLI_TOOL_BRIDGE_FIXTURE=1`, so the check outlives src/. The live
//! comparison needs the repository's `node_modules`.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::large_enum_variant
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::FutureExt as _;
use octipus_tools::cli_agent::bridge::{self, BridgeOptions, BridgeTool, CliToolBridge};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-tool-bridge.json")
}

fn tool(name: &str) -> Value {
    json!({ "name": name, "parameters": { "type": "object" } })
}

fn tools(names: &[&str]) -> Value {
    Value::Array(names.iter().map(|n| tool(n)).collect())
}

fn text(t: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": t }] })
}

/// A body of exactly `size` bytes calling `ok`.
fn sized_body(size: usize) -> String {
    let base = json!({ "name": "ok", "arguments": { "value": "" } }).to_string();
    json!({ "name": "ok", "arguments": { "value": "x".repeat(size - base.len()) } }).to_string()
}

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({ "req": id, "call": { "name": name, "arguments": args } })
}

fn scenarios() -> Vec<Value> {
    let not_executed_queue = json!({ "timeoutMs": 200,
        "tools": tools(&["wait", "monitor__list", "mutation"]), "behaviours": { "wait": [{ "gate": "g" }] } });
    vec![
        json!({ "name": "auth-and-routes", "options": { "tools": tools(&["read_context"]) }, "steps": [
            { "req": "wrong", "auth": "wrong", "call": { "name": "read_context" } }, { "await": "wrong" },
            { "req": "none", "auth": "none", "call": { "name": "read_context" } }, { "await": "none" },
            { "req": "origin", "method": "GET", "path": "/tools", "origin": "https://example.com" }, { "await": "origin" },
            { "req": "empty-origin", "method": "GET", "path": "/tools", "origin": "" }, { "await": "empty-origin" },
            { "req": "nf", "method": "GET", "path": "/x" }, { "await": "nf" },
            { "req": "post-tools", "method": "POST", "path": "/tools" }, { "await": "post-tools" },
            { "req": "query", "method": "GET", "path": "/tools?x=1" }, { "await": "query" },
            { "req": "put", "method": "PUT", "path": "/call", "call": { "name": "read_context" } }, { "await": "put" },
            { "req": "get-call", "method": "GET", "path": "/call" }, { "await": "get-call" },
            call("ok", "read_context", json!({ "a": 1 })), { "await": "ok" },
        ] }),
        json!({ "name": "listing-and-retry-key-schemas", "options": { "unqueued": ["custom_unq"], "tools": [
            { "name": "create_task", "description": "Create", "parameters": { "type": "object", "properties": { "title": { "type": "string" } }, "required": ["title"] } },
            { "name": "read_file", "parameters": { "type": "object" }, "replaySafety": "read_only" },
            { "name": "search", "parameters": { "type": "object" }, "permissionAction": "search" },
            { "name": "write_note", "parameters": { "type": "object" }, "permissionAction": "write" },
            { "name": "plain", "parameters": {} },
            { "name": "keeps", "parameters": { "type": "object", "properties": { "clientRequestId": { "type": "string", "description": "own" } } } },
            { "name": "falsy_key", "parameters": { "type": "object", "properties": { "clientRequestId": null, "b": 1 } } },
            { "name": "get_pipeline_status", "parameters": { "type": "object" } },
            { "name": "custom_unq", "parameters": { "type": "object" } },
            { "name": "notype", "parameters": { "properties": { "a": 1 } } },
        ] }, "steps": [
            { "req": "list", "method": "GET", "path": "/tools" }, { "await": "list" },
            { "cmd": { "cmd": "toolNames" } },
        ] }),
        json!({ "name": "discovered-tools", "options": { "tools": tools(&["core", "long_tail"]), "advertised": ["core"] }, "steps": [
            { "req": "list", "method": "GET", "path": "/tools" }, { "await": "list" },
            { "cmd": { "cmd": "toolNames" } },
            call("hit", "call_discovered_tool", json!({ "name": "long_tail", "arguments": { "value": 1 } })), { "await": "hit" },
            call("typo", "call_discovered_tool", json!({ "name": "long_tai", "arguments": { "value": 1 } })), { "await": "typo" },
            call("bad", "call_discovered_tool", json!({ "arguments": [] })), { "await": "bad" },
            call("extra", "call_discovered_tool", json!({ "name": "core", "clientRequestId": "k" })), { "await": "extra" },
            call("direct", "long_tail", json!({})), { "await": "direct" },
            { "cmd": { "cmd": "disable" } },
            call("gone", "call_discovered_tool", json!({ "name": "long_tail" })), { "await": "gone" },
            { "req": "empty", "method": "GET", "path": "/tools" }, { "await": "empty" },
        ] }),
        json!({ "name": "refusals-and-faults", "options": {
            "tools": tools(&["ok", "boom", "errres"]), "blocked": ["shell__run"], "registered": ["admin_tool"],
            "behaviours": { "ok": [{ "result": text("ok") }], "boom": [{ "throw": "ENOENT: /srv/secret/path line 42" }],
                "errres": [{ "result": { "isError": true, "content": [{ "type": "text", "text": "tool failed" }] } }] } }, "steps": [
            call("unknown", "not_mine", json!({})), { "await": "unknown" },
            call("blocked", "shell__run", json!({})), { "await": "blocked" },
            call("denied", "admin_tool", json!({})), { "await": "denied" },
            { "req": "broken", "raw": "{broken json" }, { "await": "broken" },
            { "req": "empty", "raw": "" }, { "await": "empty" },
            { "req": "null", "raw": "null" }, { "await": "null" },
            { "req": "array", "raw": "[]" }, { "await": "array" },
            { "req": "blank-name", "call": { "name": "" } }, { "await": "blank-name" },
            { "req": "forged", "call": { "name": "ok", "userId": "admin" } }, { "await": "forged" },
            { "req": "multi", "call": { "x": 1, "name": 2, "arguments": 3, "y": 4 } }, { "await": "multi" },
            { "req": "args-array", "call": { "name": "ok", "arguments": [] } }, { "await": "args-array" },
            { "req": "no-args", "call": { "name": "ok" } }, { "await": "no-args" },
            call("boom", "boom", json!({})), { "await": "boom" },
            call("errres", "errres", json!({})), { "await": "errres" },
            { "req": "exact", "raw": sized_body(1024 * 1024) }, { "await": "exact" },
            { "req": "over", "raw": sized_body(1024 * 1024 + 1) }, { "await": "over" },
            call("after", "ok", json!({})), { "await": "after" },
        ] }),
        json!({ "name": "inactive-run", "options": { "tools": tools(&["read_context"]) }, "steps": [
            { "cmd": { "cmd": "inactive" } },
            { "req": "list", "method": "GET", "path": "/tools" }, { "await": "list" },
            call("call", "read_context", json!({})), { "await": "call" },
            { "req": "wrong", "auth": "wrong", "call": { "name": "read_context" } }, { "await": "wrong" },
        ] }),
        json!({ "name": "inactive-while-queued", "options": { "tools": tools(&["wait", "write"]), "behaviours": { "wait": [{ "gate": "g" }] } }, "steps": [
            call("w", "wait", json!({})), { "waitExec": 1 },
            call("q", "write", json!({})), { "sleep": 50 },
            { "cmd": { "cmd": "inactive" } },
            { "cmd": { "cmd": "release", "gate": "g" } },
            { "await": "w" }, { "await": "q" },
        ] }),
        json!({ "name": "retry-replays-lost-response", "options": { "tools": tools(&["create_task"]), "behaviours": { "create_task": [{ "gate": "g" }, {}] } }, "steps": [
            call("a", "create_task", json!({ "title": "a", "clientRequestId": "r1" })), { "waitExec": 1 },
            { "abort": "a" }, { "sleep": 50 },
            call("b", "create_task", json!({ "title": "a", "clientRequestId": "r1" })), { "sleep": 50 },
            { "cmd": { "cmd": "release", "gate": "g" } }, { "await": "b" },
            call("c", "create_task", json!({ "title": "a", "clientRequestId": "r1" })), { "await": "c" },
            call("d", "create_task", json!({ "title": "a", "clientRequestId": "r2" })), { "await": "d" },
        ] }),
        json!({ "name": "retry-key-empty-conflict-and-order", "options": { "tools": tools(&["create_task"]) }, "steps": [
            call("blank", "create_task", json!({ "title": "a", "clientRequestId": "  " })), { "await": "blank" },
            call("empty", "create_task", json!({ "title": "b", "clientRequestId": "" })), { "await": "empty" },
            call("nonstring", "create_task", json!({ "title": "n", "clientRequestId": 7 })), { "await": "nonstring" },
            call("first", "create_task", json!({ "title": "a", "priority": 1, "clientRequestId": "k" })), { "await": "first" },
            call("same", "create_task", json!({ "priority": 1, "title": "a", "clientRequestId": " k " })), { "await": "same" },
            call("other", "create_task", json!({ "title": "c", "clientRequestId": "k" })), { "await": "other" },
        ] }),
        json!({ "name": "retry-key-failed-call-not-kept", "options": { "tools": tools(&["create_task"]), "behaviours": { "create_task": [
            { "result": { "isError": true, "content": [{ "type": "text", "text": "boom" }] } }, { "result": text("ok") }] } }, "steps": [
            call("a", "create_task", json!({ "clientRequestId": "r" })), { "await": "a" },
            call("b", "create_task", json!({ "clientRequestId": "r" })), { "await": "b" },
            call("c", "create_task", json!({ "clientRequestId": "r" })), { "await": "c" },
        ] }),
        json!({ "name": "retry-joins-dropped-queued-call", "options": { "tools": tools(&["slow", "create_task"]), "behaviours": { "slow": [{ "gate": "g" }] } }, "steps": [
            call("slow", "slow", json!({})), { "waitExec": 1 },
            call("first", "create_task", json!({ "clientRequestId": "q" })), { "sleep": 30 },
            call("retry", "create_task", json!({ "clientRequestId": "q" })), { "sleep": 30 },
            { "abort": "first" }, { "sleep": 30 },
            { "cmd": { "cmd": "release", "gate": "g" } },
            { "await": "slow" }, { "await": "retry" },
        ] }),
        json!({ "name": "retry-key-ownership", "options": { "tools": [
            { "name": "create_pipeline", "parameters": { "type": "object", "properties": { "clientRequestId": { "type": "string" } } } },
            { "name": "read_file", "parameters": { "type": "object" }, "replaySafety": "read_only" },
            { "name": "monitor__list", "parameters": { "type": "object" } },
        ] }, "steps": [
            call("p1", "create_pipeline", json!({ "goal": "x", "clientRequestId": "k" })), { "await": "p1" },
            call("p2", "create_pipeline", json!({ "goal": "x", "clientRequestId": "k" })), { "await": "p2" },
            call("r1", "read_file", json!({ "path": "a", "clientRequestId": "k" })), { "await": "r1" },
            call("r2", "read_file", json!({ "path": "a", "clientRequestId": "k" })), { "await": "r2" },
            call("m1", "monitor__list", json!({ "clientRequestId": "k" })), { "await": "m1" },
            call("m2", "monitor__list", json!({ "clientRequestId": "k" })), { "await": "m2" },
            call("u", "unknown_tool", json!({ "clientRequestId": "k" })), { "await": "u" },
        ] }),
        json!({ "name": "queue-bound-and-unqueued-reads", "options": not_executed_queue, "steps": [
            call("w", "wait", json!({})), { "waitExec": 1 },
            call("m", "mutation", json!({})),
            call("l", "monitor__list", json!({})), { "await": "l" },
            { "await": "m" }, { "await": "w" },
            { "cmd": { "cmd": "release", "gate": "g" } }, { "sleep": 50 },
        ] }),
        json!({ "name": "unqueued-option-skips-queue", "options": { "unqueued": ["get_context"],
            "tools": tools(&["slow_delegation", "get_context", "write"]), "behaviours": { "slow_delegation": [{ "gate": "g" }] } }, "steps": [
            call("slow", "slow_delegation", json!({})), { "waitExec": 1 },
            call("write", "write", json!({})),
            call("ctx", "get_context", json!({})), { "await": "ctx" },
            { "cmd": { "cmd": "release", "gate": "g" } },
            { "await": "slow" }, { "await": "write" },
        ] }),
        json!({ "name": "execution-timeout", "options": { "timeoutMs": 100, "tools": tools(&["slowplain", "next"]),
            "behaviours": { "slowplain": [{ "delayMs": 300 }] } }, "steps": [
            call("s", "slowplain", json!({})), { "waitExec": 1 },
            call("n", "next", json!({})),
            { "await": "s" }, { "await": "n" }, { "sleep": 300 },
        ] }),
        json!({ "name": "own-timeout-and-default", "options": { "timeoutMs": 100, "tools": [
            { "name": "shell__run", "parameters": { "type": "object", "properties": { "timeout": { "type": "number", "default": 300 } } } },
            { "name": "next", "parameters": {} },
        ], "behaviours": { "shell__run": [{ "delayMs": 250 }] } }, "steps": [
            call("gate", "shell__run", json!({ "timeout": 300 })), { "waitExec": 1 },
            call("queued", "next", json!({})),
            { "await": "gate" }, { "await": "queued" },
            call("default", "shell__run", json!({})), { "await": "default" },
            call("nullt", "shell__run", json!({ "timeout": null })), { "await": "nullt" },
        ] }),
        json!({ "name": "tool-timeout-floor", "options": { "timeoutMs": 50, "toolTimeoutFloorMs": 300, "tools": [
            { "name": "shell__run", "parameters": { "type": "object", "properties": { "timeout": { "type": "number", "default": 30 } } } },
        ], "behaviours": { "shell__run": [{ "delayMs": 200 }] } }, "steps": [
            call("s", "shell__run", json!({ "timeout": 10 })), { "await": "s" },
        ] }),
        json!({ "name": "long-wait-delegation", "options": { "timeoutMs": 100, "longWait": ["spawn_child"],
            "tools": tools(&["spawn_child", "next"]), "behaviours": { "spawn_child": [{ "delayMs": 300 }] } }, "steps": [
            call("child", "spawn_child", json!({})), { "waitExec": 1 },
            call("next", "next", json!({})),
            { "await": "child" }, { "await": "next" },
        ] }),
        json!({ "name": "execution-timeout-metadata", "options": { "timeoutMs": 50, "tools": [
            { "name": "mcp_call_tool", "parameters": { "type": "object" }, "executionTimeoutMs": 400 },
        ], "behaviours": { "mcp_call_tool": [{ "delayMs": 200, "result": text("completed") }] } }, "steps": [
            call("m", "mcp_call_tool", json!({})), { "await": "m" },
        ] }),
        json!({ "name": "approval-approved-beyond-deadline", "options": { "timeoutMs": 150, "tools": tools(&["mcp_call_tool"]),
            "behaviours": { "mcp_call_tool": [{ "approval": "decide", "delayMs": 100, "result": text("remote result") }] } }, "steps": [
            call("m", "mcp_call_tool", json!({})), { "waitExec": 1 }, { "sleep": 300 },
            { "cmd": { "cmd": "release", "gate": "decide" } }, { "await": "m" },
        ] }),
        json!({ "name": "approval-denied", "options": { "timeoutMs": 150, "tools": tools(&["mcp_call_tool"]),
            "behaviours": { "mcp_call_tool": [{ "approval": "decide", "result": { "isError": true, "content": [{ "type": "text", "text": "Approval denied. The command was not run." }] } }] } }, "steps": [
            call("m", "mcp_call_tool", json!({})), { "waitExec": 1 }, { "sleep": 300 },
            { "cmd": { "cmd": "release", "gate": "decide" } }, { "await": "m" },
        ] }),
        json!({ "name": "approval-timeout", "options": { "timeoutMs": 150, "tools": tools(&["mcp_call_tool", "get_pipeline_status"]),
            "behaviours": { "mcp_call_tool": [{ "approval": "decide" }] } }, "steps": [
            { "cmd": { "cmd": "endApproval", "reason": "nothing waits" } },
            call("m", "mcp_call_tool", json!({})), { "waitExec": 1 },
            call("s", "get_pipeline_status", json!({})), { "await": "s" },
            { "cmd": { "cmd": "endApproval", "reason": "Approval timed out. The command was not run." } },
            { "await": "m" },
            { "cmd": { "cmd": "endApproval", "reason": "again" } },
            { "cmd": { "cmd": "release", "gate": "decide" } }, { "sleep": 50 },
        ] }),
        json!({ "name": "undelivered-result", "options": { "tools": tools(&["collect_children"]),
            "behaviours": { "collect_children": [{ "gate": "g1" }, { "gate": "g2" }] } }, "steps": [
            call("a", "collect_children", json!({})), { "waitExec": 1 },
            { "abort": "a" }, { "sleep": 50 },
            { "cmd": { "cmd": "release", "gate": "g1" } }, { "sleep": 50 },
            call("b", "collect_children", json!({})), { "waitExec": 2 },
            { "cmd": { "cmd": "release", "gate": "g2" } }, { "await": "b" },
        ] }),
        json!({ "name": "queued-write-dropped-never-runs", "options": { "tools": tools(&["wait", "write"]), "behaviours": { "wait": [{ "gate": "g" }] } }, "steps": [
            call("w", "wait", json!({})), { "waitExec": 1 },
            call("q", "write", json!({})), { "sleep": 30 },
            { "abort": "q" }, { "sleep": 30 },
            { "cmd": { "cmd": "release", "gate": "g" } }, { "await": "w" }, { "sleep": 30 },
        ] }),
        json!({ "name": "close-cuts-in-flight-calls", "options": { "tools": tools(&["slow"]), "behaviours": { "slow": [{ "gate": "g" }] } }, "steps": [
            call("a", "slow", json!({})), { "waitExec": 1 },
            { "cmd": { "cmd": "close" } },
            { "await": "a" },
            call("b", "slow", json!({})), { "await": "b" },
            { "cmd": { "cmd": "close" } },
            { "cmd": { "cmd": "release", "gate": "g" } }, { "sleep": 50 },
        ] }),
    ]
}

// ---- the two sides ---------------------------------------------------------

type Events = Arc<Mutex<Vec<Value>>>;

#[derive(Clone, Default)]
struct Gates(Arc<Mutex<HashMap<String, watch::Sender<bool>>>>);

impl Gates {
    fn get(&self, name: &str) -> watch::Sender<bool> {
        self.0
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert_with(|| watch::Sender::new(false))
            .clone()
    }

    async fn wait(&self, name: &str) {
        let _ = self.get(name).subscribe().wait_for(|open| *open).await;
    }

    fn open(&self, name: &str) {
        self.get(name).send_replace(true);
    }
}

enum Side {
    Node {
        child: Child,
        stdin: ChildStdin,
        replies: mpsc::UnboundedReceiver<Value>,
    },
    Rust {
        bridge: Arc<CliToolBridge>,
        gates: Gates,
        active: Arc<AtomicBool>,
        disabled: Arc<AtomicBool>,
    },
}

struct Target {
    side: Side,
    url: String,
    key: String,
    events: Events,
}

impl Target {
    async fn node(options: &Value) -> Self {
        let root = node_reference();
        let mut child = Command::new(root.join("node_modules/.bin/tsx"))
            .arg(root.join("rust/crates/octipus-tools/tests/cli-tool-bridge-peer.ts"))
            .arg(options.to_string())
            .current_dir(&root)
            .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
            .env("NODE_ENV", "test")
            .env("LOG_LEVEL", "fatal")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the repository's node_modules (tsx) is required");
        let stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        let events: Events = Arc::default();
        let (tx, replies) = mpsc::unbounded_channel();
        let sink = events.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(mut event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if event["ev"] == "reply" {
                    let _ = tx.send(event["value"].take());
                } else {
                    sink.lock().unwrap().push(event);
                }
            }
        });
        Self {
            url: first["url"].as_str().unwrap().to_owned(),
            key: first["key"].as_str().unwrap().to_owned(),
            side: Side::Node {
                child,
                stdin,
                replies,
            },
            events,
        }
    }

    async fn rust(spec: &Value) -> Self {
        let events: Events = Arc::default();
        let gates = Gates::default();
        let active = Arc::new(AtomicBool::new(true));
        let disabled = Arc::new(AtomicBool::new(false));
        let handlers: Vec<BridgeTool> = spec["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                let mut tool = BridgeTool::new(
                    t["name"].as_str().unwrap(),
                    t["description"].as_str().unwrap_or_default(),
                    t["parameters"].clone(),
                );
                tool.read_only = t["replaySafety"] == "read_only";
                tool.permission_action = t["permissionAction"].as_str().map(str::to_owned);
                if let Some(ms) = t["executionTimeoutMs"].as_f64() {
                    tool.execution_timeout_ms = Some(Arc::new(move |_| Some(ms)));
                }
                tool
            })
            .collect();
        let advertised: Option<Vec<String>> = spec["advertised"]
            .as_array()
            .map(|a| a.iter().map(|n| n.as_str().unwrap().to_owned()).collect());
        let names = |key: &str| -> HashSet<String> {
            spec[key]
                .as_array()
                .map(|a| a.iter().map(|n| n.as_str().unwrap().to_owned()).collect())
                .unwrap_or_default()
        };
        let all = {
            let (handlers, disabled) = (handlers.clone(), disabled.clone());
            Arc::new(move || {
                if disabled.load(Ordering::SeqCst) {
                    Vec::new()
                } else {
                    handlers.clone()
                }
            })
        };
        let bridge_cell: Arc<OnceLock<Arc<CliToolBridge>>> = Arc::default();
        let execute = {
            let (events, gates, cell) = (events.clone(), gates.clone(), bridge_cell.clone());
            let behaviours = spec["behaviours"].clone();
            let used: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
            Arc::new(move |name: String, args: Map<String, Value>| {
                events
                    .lock()
                    .unwrap()
                    .push(json!({ "ev": "execute", "name": name, "args": args }));
                let steps = behaviours[&name].as_array().cloned().unwrap_or_default();
                let index = {
                    let mut used = used.lock().unwrap();
                    let n = used.entry(name.clone()).or_default();
                    *n += 1;
                    *n - 1
                };
                let step = steps
                    .get(index.min(steps.len().saturating_sub(1)))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let (gates, cell) = (gates.clone(), cell.clone());
                async move {
                    if let Some(g) = step["approval"].as_str() {
                        let bridge: &Arc<CliToolBridge> = cell.get().unwrap();
                        bridge.set_approval_waiting(true);
                        gates.wait(g).await;
                        bridge.set_approval_waiting(false);
                    }
                    if let Some(g) = step["gate"].as_str() {
                        gates.wait(g).await;
                    }
                    if let Some(ms) = step["delayMs"].as_u64() {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                    }
                    if let Some(message) = step["throw"].as_str() {
                        return Err(message.to_owned());
                    }
                    Ok(if step["result"].is_null() {
                        json!({ "content": [{ "type": "text", "text": json!({ "name": name, "args": args }).to_string() }] })
                    } else {
                        step["result"].clone()
                    })
                }
                .boxed()
            })
        };
        let is_active = active.clone();
        let mut options = BridgeOptions::new(
            all,
            execute,
            Arc::new(move || is_active.load(Ordering::SeqCst)),
        );
        if let Some(advertised) = advertised {
            let (handlers, disabled) = (handlers.clone(), disabled.clone());
            options.advertised_tools = Some(Arc::new(move || {
                if disabled.load(Ordering::SeqCst) {
                    return Vec::new();
                }
                handlers
                    .iter()
                    .filter(|h| advertised.contains(&h.name))
                    .cloned()
                    .collect()
            }));
        }
        for (key, slot) in [
            ("blocked", &mut options.blocked),
            ("registered", &mut options.registered),
        ] {
            if spec[key].is_array() {
                let set = names(key);
                *slot = Some(Arc::new(move |n: &str| set.contains(n)));
            }
        }
        if let Some(ms) = spec["timeoutMs"].as_f64() {
            options.timeout_ms = ms;
        }
        if let Some(ms) = spec["toolTimeoutFloorMs"].as_f64() {
            options.tool_timeout_floor_ms = ms;
        }
        options.unqueued = names("unqueued");
        options.long_wait = names("longWait");
        let hook = |ev: &'static str| {
            let events = events.clone();
            Arc::new(move |name: &str| {
                events
                    .lock()
                    .unwrap()
                    .push(json!({ "ev": ev, "name": name }));
            })
        };
        options.abandoned = Some(hook("abandoned"));
        options.undelivered = Some(hook("undelivered"));
        let sink = events.clone();
        options.delivered = Some(Arc::new(move || {
            sink.lock().unwrap().push(json!({ "ev": "delivered" }));
        }));
        let bridge = Arc::new(bridge::start(options).await.unwrap());
        let _ = bridge_cell.set(bridge.clone());
        Self {
            url: bridge.url.clone(),
            key: bridge.key.clone(),
            side: Side::Rust {
                bridge,
                gates,
                active,
                disabled,
            },
            events,
        }
    }

    async fn command(&mut self, cmd: &Value) -> Option<Value> {
        let name = cmd["cmd"].as_str().unwrap();
        let replies = matches!(name, "endApproval" | "toolNames" | "close");
        match &mut self.side {
            Side::Node {
                stdin, replies: rx, ..
            } => {
                stdin
                    .write_all(format!("{cmd}\n").as_bytes())
                    .await
                    .unwrap();
                stdin.flush().await.unwrap();
                if replies {
                    return Some(
                        tokio::time::timeout(Duration::from_secs(10), rx.recv())
                            .await
                            .unwrap()
                            .unwrap(),
                    );
                }
                None
            }
            Side::Rust {
                bridge,
                gates,
                active,
                disabled,
            } => match name {
                "release" => {
                    gates.open(cmd["gate"].as_str().unwrap());
                    None
                }
                "inactive" => {
                    active.store(false, Ordering::SeqCst);
                    None
                }
                "disable" => {
                    disabled.store(true, Ordering::SeqCst);
                    None
                }
                "endApproval" => Some(Value::from(
                    bridge.end_approval_wait(cmd["reason"].as_str().unwrap()),
                )),
                "toolNames" => Some(json!(bridge.tool_names())),
                "close" => {
                    bridge.close().await;
                    Some(Value::from("closed"))
                }
                other => panic!("unknown command {other}"),
            },
        }
    }

    fn executes(&self) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["ev"] == "execute")
            .count()
    }

    async fn shutdown(self) {
        match self.side {
            Side::Node {
                mut child, stdin, ..
            } => {
                drop(stdin);
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                let _ = child.kill().await;
            }
            Side::Rust { bridge, .. } => bridge.close().await,
        }
    }
}

fn request(target: &Target, step: &Value) -> JoinHandle<Value> {
    // One connection per request, so an abort closes exactly that call's socket.
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let method =
        reqwest::Method::from_bytes(step["method"].as_str().unwrap_or("POST").as_bytes()).unwrap();
    let path = step["path"].as_str().unwrap_or("/call");
    let mut req = http.request(method, format!("{}{path}", target.url));
    match step["auth"].as_str() {
        Some("none") => {}
        Some("wrong") => {
            req = req.header(
                "Authorization",
                format!("Bearer {}", "0".repeat(target.key.len())),
            );
        }
        _ => req = req.header("Authorization", format!("Bearer {}", target.key)),
    }
    if let Some(origin) = step["origin"].as_str() {
        req = req.header("Origin", origin);
    }
    if let Some(raw) = step["raw"].as_str() {
        req = req.body(raw.to_owned());
    } else if !step["call"].is_null() {
        req = req
            .header("Content-Type", "application/json")
            .body(step["call"].to_string());
    }
    tokio::spawn(async move {
        match req.send().await {
            Ok(res) => {
                let status = res.status().as_u16();
                let text = res.text().await.unwrap_or_default();
                json!({ "status": status, "body": serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)) })
            }
            Err(_) => json!({ "error": true }),
        }
    })
}

async fn run(mut target: Target, steps: &[Value]) -> Value {
    let mut pending: HashMap<String, JoinHandle<Value>> = HashMap::new();
    let mut trace = Vec::new();
    for step in steps {
        if let Some(id) = step["req"].as_str() {
            pending.insert(id.to_owned(), request(&target, step));
            // Let the request reach the bridge before the next step, as the
            // Node tests' awaits do.
            tokio::time::sleep(Duration::from_millis(15)).await;
        } else if let Some(id) = step["await"].as_str() {
            let handle = pending.remove(id).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .unwrap()
                .unwrap();
            trace.push(json!({ "id": id, "response": result }));
        } else if let Some(id) = step["abort"].as_str() {
            pending.remove(id).unwrap().abort();
        } else if let Some(ms) = step["sleep"].as_u64() {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        } else if let Some(n) = step["waitExec"].as_u64() {
            let n = usize::try_from(n).unwrap();
            for _ in 0..1000 {
                if target.executes() >= n {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(target.executes() >= n, "executor never reached {n} calls");
        } else if !step["cmd"].is_null() {
            if let Some(reply) = target.command(&step["cmd"]).await {
                trace.push(json!({ "cmd": step["cmd"]["cmd"], "reply": reply }));
            }
        } else {
            panic!("unknown step {step}");
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let events = target.events.lock().unwrap().clone();
    let pick = |ev: &str| -> Vec<Value> {
        events
            .iter()
            .filter(|e| e["ev"] == ev)
            .map(|e| {
                let mut e = e.clone();
                e.as_object_mut().unwrap().remove("ev");
                // The 1 MiB boundary call's argument, by length.
                if let Some(Value::Object(args)) = e.get_mut("args") {
                    for v in args.values_mut() {
                        if let Value::String(s) = v
                            && s.len() > 1000
                        {
                            *v = Value::from(format!("<{} chars>", s.len()));
                        }
                    }
                }
                e
            })
            .collect()
    };
    let delivered = events.iter().filter(|e| e["ev"] == "delivered").count();
    let out = json!({ "responses": trace, "executes": pick("execute"), "abandoned": pick("abandoned"),
        "undelivered": pick("undelivered"), "delivered": delivered });
    target.shutdown().await;
    out
}

async fn traces(node: bool) -> Vec<Value> {
    let mut out = Vec::new();
    for scenario in scenarios() {
        let target = if node {
            Target::node(&scenario["options"]).await
        } else {
            Target::rust(&scenario["options"]).await
        };
        let trace = run(target, scenario["steps"].as_array().unwrap()).await;
        out.push(json!({ "name": scenario["name"], "trace": trace }));
    }
    out
}

fn diff(node: &[Value], rust: &[Value]) -> Vec<String> {
    assert_eq!(node.len(), rust.len(), "trace counts must match");
    node.iter()
        .zip(rust)
        .filter(|(n, r)| n != r)
        .map(|(n, r)| {
            format!(
                "{}:\n  node: {}\n  rust: {}",
                n["name"], n["trace"], r["trace"]
            )
        })
        .collect()
}

/// Independent QA cases deliberately use raw JSON where insertion order matters.
/// Every case gets a fresh bridge and executor on each side.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retry_keys_and_validation_boundaries_match_node() {
    let cases = vec![
        json!({ "name": "nested-fingerprint-and-tool-scope", "options": { "tools": tools(&["write", "other"]) }, "steps": [
            { "req": "first", "raw": r#"{"name":"write","arguments":{"clientRequestId":"same","obj":{"z":1,"a":2},"arr":[1,2]}}"# }, { "await": "first" },
            { "req": "replay", "raw": r#"{"name":"write","arguments":{"arr":[1,2],"obj":{"a":2,"z":1},"clientRequestId":"same"}}"# }, { "await": "replay" },
            call("conflict", "write", json!({ "clientRequestId": "same", "obj": { "a": 2, "z": 1 }, "arr": [2, 1] })), { "await": "conflict" },
            call("other", "other", json!({ "clientRequestId": "same" })), { "await": "other" },
            call("again", "write", json!({ "clientRequestId": "new" })), { "await": "again" },
        ] }),
        json!({ "name": "throwing-call-does-not-poison-key", "options": { "tools": tools(&["write"]), "behaviours": { "write": [{ "throw": "private executor failure" }, { "result": text("recovered") }] } }, "steps": [
            call("first", "write", json!({ "clientRequestId": "k" })), { "await": "first" },
            call("retry", "write", json!({ "clientRequestId": "k" })), { "await": "retry" },
            call("replay", "write", json!({ "clientRequestId": "k" })), { "await": "replay" },
        ] }),
        json!({ "name": "raw-validation-key-order", "options": { "tools": tools(&["ok"]) }, "steps": [
            { "req": "invalid", "raw": r#"{"name":"ok","z":1,"a":2}"# }, { "await": "invalid" },
            { "req": "null-args", "raw": r#"{"name":"ok","arguments":null}"# }, { "await": "null-args" },
            call("valid", "ok", json!({})), { "await": "valid" },
        ] }),
    ];
    for case in cases {
        let steps = case["steps"].as_array().unwrap();
        let node = run(Target::node(&case["options"]).await, steps).await;
        let rust = run(Target::rust(&case["options"]).await, steps).await;
        assert_eq!(rust, node, "QA scenario {}", case["name"]);
        let responses = node["responses"].as_array().unwrap();
        match case["name"].as_str().unwrap() {
            "nested-fingerprint-and-tool-scope" => {
                assert_eq!(node["executes"].as_array().unwrap().len(), 3);
                assert_eq!(
                    responses[2]["response"]["body"]["code"],
                    "CLIENT_REQUEST_ID_REUSED"
                );
                assert_eq!(responses[2]["response"]["body"]["executed"], false);
            }
            "throwing-call-does-not-poison-key" => {
                assert_eq!(node["executes"].as_array().unwrap().len(), 2);
                assert_eq!(responses[0]["response"]["status"], 500);
                assert_eq!(
                    responses[0]["response"]["body"],
                    json!({ "error": "Tool call failed" })
                );
                assert_eq!(responses[1]["response"]["status"], 200);
            }
            "raw-validation-key-order" => {
                assert_eq!(node["executes"].as_array().unwrap().len(), 1);
                assert_eq!(responses[0]["response"]["status"], 400);
                assert_eq!(responses[1]["response"]["status"], 400);
                assert_eq!(responses[2]["response"]["status"], 200);
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_bridge_answers_like_node() {
    let rust = traces(false).await;
    let node = traces(true).await;
    if std::env::var_os("RECORD_CLI_TOOL_BRIDGE_FIXTURE").is_some() {
        std::fs::write(
            fixture(),
            serde_json::to_string_pretty(&node).unwrap() + "\n",
        )
        .unwrap();
    }
    assert_eq!(node.len(), rust.len());
    let differences = diff(&node, &rust);
    assert!(
        differences.is_empty(),
        "Node and Rust differ:\n{}",
        differences.join("\n")
    );
    let recorded: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(fixture()).unwrap()).unwrap();
    let differences = diff(&recorded, &rust);
    assert!(
        differences.is_empty(),
        "Rust differs from the recorded Node fixture:\n{}",
        differences.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retry_cache_evicts_oldest_at_500_entries() {
    let options = json!({ "tools": tools(&["write"]) });
    let mut counts = Vec::new();
    for node in [true, false] {
        let target = if node {
            Target::node(&options).await
        } else {
            Target::rust(&options).await
        };
        for n in 0..501 {
            let response = request(
                &target,
                &call(
                    "fill",
                    "write",
                    json!({ "clientRequestId": format!("k{n}") }),
                ),
            )
            .await
            .unwrap();
            assert_eq!(response["status"], 200);
            assert_eq!(response["body"]["content"].as_array().unwrap().len(), 1);
        }
        // k1 is the oldest surviving entry, k500 the newest. Replaying k1
        // must not refresh its insertion position or grow the cache.
        for key in ["k1", "k500"] {
            let response = request(
                &target,
                &call("replay", "write", json!({ "clientRequestId": key })),
            )
            .await
            .unwrap();
            assert_eq!(response["status"], 200);
            assert_eq!(response["body"]["content"].as_array().unwrap().len(), 2);
        }
        for key in ["k0", "k1"] {
            let response = request(
                &target,
                &call("evicted", "write", json!({ "clientRequestId": key })),
            )
            .await
            .unwrap();
            assert_eq!(response["status"], 200);
            assert_eq!(response["body"]["content"].as_array().unwrap().len(), 1);
        }
        // Let the Node peer's event reader drain before inspecting call count.
        tokio::time::sleep(Duration::from_millis(100)).await;
        counts.push(target.executes());
        target.shutdown().await;
    }
    assert_eq!(counts, [503, 503]);
}

/// Diagnostic benchmark, excluded from normal gates: no wall-clock threshold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "explicit loopback HTTP latency benchmark"]
async fn benchmark_bridge_round_trips() {
    let options =
        json!({ "tools": tools(&["read"]), "behaviours": { "read": [{ "result": text("ok") }] } });
    for node in [true, false] {
        let target = if node {
            Target::node(&options).await
        } else {
            Target::rust(&options).await
        };
        let mut times = Vec::new();
        for n in 0..220 {
            let start = std::time::Instant::now();
            let response = request(&target, &call("bench", "read", json!({})))
                .await
                .unwrap();
            assert_eq!(response["status"], 200);
            assert_eq!(response["body"], text("ok"));
            if n >= 20 {
                times.push(start.elapsed());
            }
        }
        times.sort_unstable();
        eprintln!(
            "bridge benchmark node={node} samples=200 median={:?} p95={:?}",
            times[100], times[189]
        );
        target.shutdown().await;
    }
}
