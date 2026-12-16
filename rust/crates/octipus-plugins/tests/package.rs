//! Runtime `package` in the OS sandbox: the Node Reader (`plugins/reader`,
//! `node server.mjs`) answers MCP under bwrap, sees its package read-only and
//! has no network (no egress proxy is given here: fully offline; with one,
//! see tests/registry.rs).
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use std::path::Path;

use octipus_plugins::package::Launch;
use serde_json::{Value, json};

fn reader() -> Launch {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../plugins/reader")
        .canonicalize()
        .unwrap();
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("octipus-plugin.json")).unwrap())
            .unwrap();
    Launch::from_manifest(&dir, &manifest).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_node_reader_answers_mcp_inside_the_sandbox_and_is_offline() {
    let launch = reader();
    assert!(
        octipus_tools::shell::sandbox::detect_runner().is_some(),
        "this test needs bwrap or firejail"
    );
    let tools = launch.list_tools().await.unwrap();
    let mut names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["create_tasks", "read_url", "reader_action", "save_note"]
    );
    // No egress proxy is given: the host API is unreachable, and says so.
    let meta = json!({ "octipus/host": { "url": "http://127.0.0.1:9", "token": "t", "scopes": ["web:read"] } });
    let r = launch
        .call_tool(
            "read_url",
            &json!({ "url": "https://example.com" }),
            Some(&meta),
        )
        .await
        .unwrap();
    assert_eq!(r["isError"], true);
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not reachable"),
        "{r}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_runner_is_refused_when_required() {
    let mut launch = reader();
    launch.command = "/nonexistent/server".into();
    let err = launch.list_tools().await.unwrap_err();
    assert!(
        err.to_string().contains("cannot start") || err.to_string().contains("did not answer"),
        "{err}"
    );
}
