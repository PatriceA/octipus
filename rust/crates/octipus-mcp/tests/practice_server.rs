//! `octipus-mcp practice-server` as Octipus runs it for a shared project.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use octipus_tools::mcp_client::Bridge;
use serde_json::{Value, json};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn octipus_reads_and_changes_the_practice_entries() {
    let dir = std::env::temp_dir().join(format!("octipus-practice-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("plants.json");
    let bridge = Arc::new(Bridge::default());
    let server = json!({
        "id": "practice", "transport": "stdio", "command": env!("CARGO_BIN_EXE_octipus-mcp"),
        "args": ["practice-server", "--data", file], "isolatedEnv": true, "stderrAsError": false,
        "requestTimeoutMs": 2_000,
    });
    let open = bridge
        .connect(server.as_object().unwrap().clone())
        .await
        .unwrap();
    let tools = open.catalog().tools;
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "list_entries",
            "get_entry",
            "create_entry",
            "update_entry",
            "slow_update",
            "delete_entry"
        ]
    );
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[3]["inputSchema"]["required"], json!(["id"]));

    let call = |tool: &'static str, args: Value| {
        let bridge = Arc::clone(&bridge);
        async move { bridge.call_tool("practice", tool, args).await.unwrap() }
    };
    call("update_entry", json!({"id": "2", "note": "Watered"})).await;
    let read = call("get_entry", json!({"id": "2"})).await;
    let text = read["content"][0]["text"].as_str().unwrap();
    let entry: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        (&entry["plant"], &entry["note"]),
        (&json!("Basil"), &json!("Watered"))
    );
    assert_eq!(call("get_entry", json!({"id": "9"})).await["isError"], true);

    // One that changes the entry and does not say so.
    let slow = json!({"id": "2", "note": "Dry"});
    let err = bridge.call_tool("practice", "slow_update", slow).await;
    assert!(err.unwrap_err().contains("timeout"));
    let ended = std::time::Instant::now();
    bridge.disconnect_all().await;
    assert!(ended.elapsed() < std::time::Duration::from_secs(10));
    assert!(std::fs::read_to_string(&file).unwrap().contains("Dry"));
    let log = std::fs::read_to_string(dir.join("plants.json.log")).unwrap();
    let calls: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let names: Vec<_> = calls.iter().map(|c| c["tool"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["update_entry", "get_entry", "get_entry", "slow_update"]
    );
    assert_eq!(calls[3]["arguments"], json!({"id": "2", "note": "Dry"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn it_says_what_it_needs() {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_octipus-mcp"))
        .arg("practice-server")
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--data <file>"));
}
