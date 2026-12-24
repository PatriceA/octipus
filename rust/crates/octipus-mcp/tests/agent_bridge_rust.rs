//! The run-scoped bridge mode of `octipus-mcp` (the `agent-bridge-client`
//! shell fallback and the stdio MCP server with `OCTIPUS_AGENT_URL` /
//! `OCTIPUS_AGENT_KEY`) against the Rust CLI tool bridge
//! (`octipus_tools::cli_agent::bridge`), end to end over loopback HTTP.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::FutureExt as _;
use octipus_tools::cli_agent::bridge::{self, BridgeOptions, BridgeTool, CliToolBridge};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

async fn start(calls: Arc<AtomicUsize>) -> CliToolBridge {
    let tools = Arc::new(|| {
        vec![
            BridgeTool::new(
                "create_note",
                "Create a note",
                json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
            ),
            BridgeTool::new("fail", "Always fails", json!({ "type": "object" })),
        ]
    });
    let execute = Arc::new(move |name: String, args: serde_json::Map<String, Value>| {
        calls.fetch_add(1, Ordering::SeqCst);
        async move {
            if args.contains_key("slow") {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
            Ok(if name == "fail" {
                json!({ "isError": true, "content": [{ "type": "text", "text": "failed" }] })
            } else {
                json!({ "content": [{ "type": "text", "text": format!("{name} {}", Value::Object(args)) }] })
            })
        }
        .boxed()
    });
    bridge::start(BridgeOptions::new(tools, execute, Arc::new(|| true)))
        .await
        .unwrap()
}

fn mcp(bridge: &CliToolBridge, key: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_octipus-mcp"));
    cmd.env("OCTIPUS_AGENT_URL", &bridge.url)
        .env("OCTIPUS_AGENT_KEY", key)
        .env_remove("OCTIPUS_API_KEY")
        .kill_on_drop(true);
    cmd
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_bridge_client_talks_to_the_rust_bridge() {
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = start(calls.clone()).await;

    let out = mcp(&bridge, &bridge.key)
        .args(["agent-bridge-client", "tools"])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(listed["tools"][0]["name"], "create_note");
    assert_eq!(
        listed["tools"][0]["inputSchema"]["properties"]["clientRequestId"]["type"],
        "string"
    );

    let out = mcp(&bridge, &bridge.key)
        .args([
            "agent-bridge-client",
            "call",
            "create_note",
            r#"{"text":"hi","clientRequestId":"r1"}"#,
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["content"][0]["text"], r#"create_note {"text":"hi"}"#);
    // The same retry key replays instead of running again.
    let out = mcp(&bridge, &bridge.key)
        .args([
            "agent-bridge-client",
            "call",
            "create_note",
            r#"{"text":"hi","clientRequestId":"r1"}"#,
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("the tool was not run again"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let out = mcp(&bridge, &bridge.key)
        .args(["agent-bridge-client", "call", "fail", "{}"])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success(), "an isError result exits 1");

    let out = mcp(&bridge, &bridge.key)
        .args(["agent-bridge-client", "call", "missing", "{}"])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Agent bridge rejected request (400)")
            && stderr.contains("TOOL_NOT_REGISTERED_FOR_AGENT"),
        "{stderr}"
    );

    let wrong = "0".repeat(bridge.key.len());
    let out = mcp(&bridge, &wrong)
        .args(["agent-bridge-client", "tools"])
        .output()
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("Agent bridge rejected request (401)"));
    bridge.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_bridge_lists_and_calls_through_the_rust_bridge() {
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = start(calls.clone()).await;
    let mut child = mcp(&bridge, &bridge.key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = async |msg: Value| {
        stdin
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
    };
    send(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } } })).await;
    send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).await;
    send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).await;
    send(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "create_note", "arguments": { "text": "x" } } })).await;
    send(json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "missing", "arguments": {} } })).await;
    let mut replies = std::collections::HashMap::new();
    while replies.len() < 4 {
        let line = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let msg: Value = serde_json::from_str(&line).unwrap();
        if let Some(id) = msg["id"].as_u64() {
            replies.insert(id, msg);
        }
    }
    assert_eq!(replies[&1]["result"]["serverInfo"]["name"], "octipus-agent");
    let names: Vec<&str> = replies[&2]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["create_note", "fail"]);
    assert_eq!(
        replies[&2]["result"]["tools"][0]["_meta"],
        json!({ "antigravity/alwaysLoad": true })
    );
    assert_eq!(
        replies[&3]["result"]["content"][0]["text"],
        r#"create_note {"text":"x"}"#
    );
    assert_eq!(replies[&4]["result"]["isError"], true);
    assert!(
        replies[&4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("TOOL_NOT_REGISTERED_FOR_AGENT")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let _ = child.kill().await;
    bridge.close().await;
}

/// A client that ends long calls by itself gets "still running" in time, and
/// then the result. The tool runs once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_call_is_collected_after_the_limit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = start(calls.clone()).await;
    let mut child = mcp(&bridge, &bridge.key)
        .env("OCTIPUS_AGENT_CALL_LIMIT_SECONDS", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut ask = async |id: u64, method: &str, params: Value| -> Value {
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        stdin
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(20), lines.next_line());
            let line = line.await.unwrap().unwrap().unwrap();
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == id {
                return msg["result"].clone();
            }
        }
    };
    ask(
        1,
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": { "name": "test", "version": "1" } }),
    )
    .await;
    let listed = ask(2, "tools/list", json!({})).await;
    assert_eq!(listed["tools"][0]["name"], "wait_for_tool");
    let text = |r: &Value| r["content"][0]["text"].as_str().unwrap().to_owned();
    let call = json!({ "name": "create_note", "arguments": { "slow": true } });
    let pending = text(&ask(3, "tools/call", call).await);
    assert!(pending.starts_with("Still running"), "{pending}");
    let id = pending.split('"').nth(3).unwrap();
    let wait = json!({ "name": "wait_for_tool", "arguments": { "call": id } });
    let done = ask(4, "tools/call", wait.clone()).await;
    assert_eq!(text(&done), r#"create_note {"slow":true}"#);
    let again = ask(5, "tools/call", wait).await;
    assert_eq!(again["isError"], true, "collected once");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let _ = child.kill().await;
    bridge.close().await;
}
