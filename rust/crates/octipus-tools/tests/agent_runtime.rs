//! The filesystem tools inside the Rust agent loop: the conformance fake
//! provider (octipus-models' tests/fake-provider-peer.ts) scripts the model's
//! calls, `format::agent_tools` hands the group to `octipus_agent::Agent`,
//! and the tool messages carry the text Node's executor builds (work-stream
//! metadata stripped, errors verbatim). Needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use octipus_agent::{Agent, LoopConfig, RunEnd};
use octipus_models::{Dialect, Provider, Role};
use octipus_tools::format::agent_tools;
use octipus_tools::{Filesystem, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

const USER: &str = "11111111-1111-4111-8111-111111111111";

#[tokio::test]
async fn filesystem_calls_run_through_the_agent_loop() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = node_reference();
    let rules = json!([
        { "match": { "lastUser": "^save it$", "afterTool": false },
          "reply": { "toolCalls": [{ "name": "filesystem__write_file", "arguments": { "path": "hello.txt", "content": "hi\n" } }] } },
        { "match": { "afterTool": true, "lastCall": "filesystem__write_file" },
          "reply": { "toolCalls": [{ "name": "filesystem__read_file", "arguments": { "path": "/etc/hostname" } }] } },
        { "match": { "afterTool": true, "lastCall": "filesystem__read_file" },
          "reply": { "text": "Saved hello.txt." } },
    ]);
    let mut child = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &dir.join("../octipus-models/tests/fake-provider-peer.ts"),
        ))
        .arg(json!({ "rules": rules }).to_string())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("the repository's node_modules (tsx) is required");
    let mut url = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut url)
        .await
        .unwrap();
    let provider = Provider::new(
        "openai",
        Dialect::OpenAi,
        format!("{}/v1", url.trim()),
        Some("k".into()),
    )
    .unwrap();

    let data = tempfile::tempdir().unwrap();
    let group: Arc<dyn ToolGroup> = Arc::new(Filesystem::new(WorkspaceConfig {
        root_path: data.path().to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    }));
    let ctx = ToolContext {
        agent_id: "a".into(),
        user_id: USER.into(),
        role: "general".into(),
        ..ToolContext::default()
    };
    let tools = agent_tools(&group, &ctx);
    assert_eq!(tools.len(), 11);
    let config = LoopConfig {
        model: "fake-model".into(),
        max_iterations: 5,
        context_window: 100_000,
        max_token_budget: 0,
        tool_output_soft_cap: 10,
        retry_backoff: Duration::from_millis(1),
    };
    let mut agent = Agent::new(provider, config, "sys", tools);
    let out = agent.run("save it").await.unwrap();
    assert_eq!(
        (out.text.as_str(), out.end),
        ("Saved hello.txt.", RunEnd::Answered)
    );

    let files = std::fs::canonicalize(data.path())
        .unwrap()
        .join(format!("users/{USER}/workspaces/default/files"));
    assert_eq!(
        std::fs::read_to_string(files.join("hello.txt")).unwrap(),
        "hi\n"
    );
    let tool_texts: Vec<&str> = agent
        .messages()
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| m.content.as_str())
        .collect();
    let written = json!({ "success": true, "path": files.join("hello.txt"), "bytesWritten": 3 });
    assert_eq!(
        tool_texts,
        [
            written.to_string().as_str(),
            "Path '/etc/hostname' is outside allowed workspace directories"
        ]
    );

    drop(child.stdin.take());
    let mut report = String::new();
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_to_string(&mut report)
        .await
        .unwrap();
    let report: Value = serde_json::from_str(report.lines().last().unwrap()).unwrap();
    assert_eq!(
        report["unmatched"],
        json!([]),
        "unmatched requests: {report}"
    );
    assert_eq!(report["log"].as_array().unwrap().len(), 3);
}
