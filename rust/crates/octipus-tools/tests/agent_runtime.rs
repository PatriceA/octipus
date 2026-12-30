//! The filesystem tools inside the Rust agent loop: the scripted
//! provider (octipus-models/tests/common/fake_provider.rs) scripts the model's
//! calls, `format::agent_tools` hands the group to `octipus_agent::Agent`,
//! and the tool messages carry the text Node's executor builds (work-stream
//! metadata stripped, errors verbatim).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::fake_provider;
use fake_provider::FakeProvider;
use std::sync::Arc;
use std::time::Duration;

use octipus_agent::{Agent, LoopConfig, RunEnd, Tool};
use octipus_models::{Dialect, Provider, Role, ToolSpec};
use octipus_tools::format::agent_tools;
use octipus_tools::mcp_client::Bridge;
use octipus_tools::{Filesystem, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::json;

const USER: &str = "11111111-1111-4111-8111-111111111111";

#[tokio::test]
async fn filesystem_calls_run_through_the_agent_loop() {
    let rules = json!([
        { "match": { "lastUser": "^save it$", "afterTool": false },
          "reply": { "toolCalls": [{ "name": "filesystem__write_file", "arguments": { "path": "hello.txt", "content": "hi\n" } }] } },
        { "match": { "afterTool": true, "lastCall": "filesystem__write_file" },
          "reply": { "toolCalls": [{ "name": "filesystem__read_file", "arguments": { "path": "/etc/hostname" } }] } },
        { "match": { "afterTool": true, "lastCall": "filesystem__read_file" },
          "reply": { "text": "Saved hello.txt." } },
    ]);
    let fake = FakeProvider::start(json!({ "rules": rules })).await;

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
    let mut agent = Agent::new(fake.provider(), config, "sys", tools);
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

    assert_eq!(fake.finish().len(), 3);
}

/// The id a model wrote reaches an MCP server as it is, and the server's own
/// reaches the model: from the provider's answer to the bytes on the pipe.
#[tokio::test]
async fn a_large_id_goes_from_the_model_to_an_mcp_server_and_back() {
    const SERVER: &str = r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$1"
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"next":9007199254740995}}\n' "$id" ;;
    *'"shutdown"'*) exit 0 ;;
  esac
done"#;
    let rules = json!([
        { "match": { "afterTool": false },
          "reply": { "toolCalls": [{ "name": "get", "arguments": { "id": 9_007_199_254_740_993_i64 } }] } },
        { "match": { "afterTool": true, "anyText": "\\{\"next\":9007199254740995\\}" }, "reply": { "text": "Done." } },
    ]);
    for (name, dialect, path) in [
        ("openai", Dialect::OpenAi, "/v1"),
        ("anthropic", Dialect::Anthropic, "/v1"),
        ("ollama", Dialect::Ollama, ""),
    ] {
        let fake = FakeProvider::start(json!({ "rules": rules })).await;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let server = json!({"id": "ids", "command": "sh", "args": ["-c", SERVER, "sh", log]});
        let bridge = Arc::new(Bridge::default());
        bridge
            .connect(server.as_object().unwrap().clone())
            .await
            .unwrap();
        let caller = Arc::clone(&bridge);
        let spec = ToolSpec {
            name: "get".into(),
            description: "Get a thing.".into(),
            parameters: json!({ "type": "object", "properties": {} }),
            strict: false,
        };
        let get = Tool::new(spec, move |args| {
            let bridge = Arc::clone(&caller);
            async move {
                let result = bridge.call_tool("ids", "get", args).await?;
                Ok(octipus_tools::format::sanitize_tool_output(&result))
            }
        });
        let config = LoopConfig {
            model: "fake-model".into(),
            max_iterations: 3,
            context_window: 100_000,
            max_token_budget: 0,
            tool_output_soft_cap: 1_000,
            retry_backoff: Duration::from_millis(1),
        };
        let base = format!("{}{path}", fake.url);
        let provider = Provider::new(name, dialect, base, Some("k".into())).unwrap();
        let mut agent = Agent::new(provider, config, "sys", vec![get]);
        let out = agent.run("get it").await.unwrap();
        assert_eq!(out.text, "Done.", "{name}");
        bridge.disconnect_all().await;
        let raw = std::fs::read_to_string(&log).unwrap();
        assert!(
            raw.contains(
                r#""method":"tools/call","params":{"name":"get","arguments":{"id":9007199254740993}}}"#
            ),
            "{name}: {raw}"
        );
        assert_eq!(fake.finish().len(), 2, "{name}");
    }
}
