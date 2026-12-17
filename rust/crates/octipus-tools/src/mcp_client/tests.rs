//! The bridge against a stdio MCP server written in `sh`.

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::config::ConfigError;
use super::{Bridge, Status, Storage};

/// A paginated `tools/list`, one tool call, `shutdown` exits.
const SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{}},"instructions":"hi"}}\n' "$id" ;;
    *'"method":"tools/list"'*'"cursor":"c1"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"b","inputSchema":{}}]}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"a","description":"A","inputSchema":{}}],"nextCursor":"c1"}}\n' "$id" ;;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok"}]}}\n' "$id" ;;
    *'"method":"shutdown"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; exit 0 ;;
  esac
done
"#;

#[derive(Default)]
struct Mem(Mutex<Value>);

impl Storage for Mem {
    fn file_path(&self) -> BoxFuture<'_, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }
    fn auto_start(&self) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }
    fn read(&self) -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async { Ok(self.0.lock().unwrap().clone()) })
    }
    fn update(
        &self,
        change: Box<dyn FnOnce(Value) -> Result<Value, ConfigError> + Send>,
    ) -> BoxFuture<'_, Result<Result<Value, ConfigError>, String>> {
        Box::pin(async move {
            let mut v = self.0.lock().unwrap();
            Ok(change(v.clone()).inspect(|next| next.clone_into(&mut v)))
        })
    }
}

#[tokio::test]
async fn stdio_server_lifecycle() {
    let bridge = Arc::new(Bridge::default());
    let store = Mem::default();
    let server = json!({"id": "fake", "name": "Fake", "command": "sh", "args": ["-c", SERVER], "isEnabled": true});
    bridge.add_server(&store, server.clone()).await.unwrap();
    assert_eq!(*store.0.lock().unwrap(), json!([server]));

    let conn = bridge
        .connect(server.as_object().cloned().unwrap())
        .await
        .unwrap();
    let catalog = conn.catalog();
    assert_eq!(catalog.status, Status::Connected);
    assert_eq!(catalog.instructions.as_deref(), Some("hi"));
    assert_eq!(
        bridge.all_tools(),
        vec![
            json!({"serverId": "fake", "name": "a", "description": "A", "inputSchema": {}, "exposure": "codemode"}),
            json!({"serverId": "fake", "name": "b", "inputSchema": {}, "exposure": "codemode"}),
        ]
    );
    assert_eq!(
        bridge.call_tool("fake", "a", json!({})).await.unwrap(),
        json!({"content": [{"type": "text", "text": "ok"}]})
    );

    assert!(
        bridge
            .set_tool_exposure(&store, "fake", "a", Some(json!("hidden")))
            .await
            .unwrap()
    );
    assert_eq!(bridge.all_tools()[0]["exposure"], "hidden");
    assert_eq!(
        bridge.call_tool("fake", "a", json!({})).await.unwrap_err(),
        "MCP tool 'a' on server 'fake' is hidden by the server's exposure setting."
    );
    assert_eq!(
        store.0.lock().unwrap()[0]["toolExposure"],
        json!({"a": "hidden"})
    );

    bridge.disconnect("fake").await;
    assert!(bridge.connection("fake").is_none());
    assert!(bridge.remove_server(&store, "fake").await.unwrap());
    assert_eq!(*store.0.lock().unwrap(), json!([]));

    let missing =
        json!({"id": "gone", "name": "G", "command": "/nonexistent/mcp", "isEnabled": true});
    assert_eq!(
        bridge
            .connect(missing.as_object().cloned().unwrap())
            .await
            .err()
            .as_deref(),
        Some("spawn /nonexistent/mcp ENOENT")
    );
}

#[tokio::test]
async fn stderr_during_initialize_fails_the_connect() {
    let bridge = Arc::new(Bridge::default());
    let server = json!({"id": "noisy", "name": "N", "command": "sh", "args": ["-c", "sleep 0.3; echo boom >&2; sleep 5"], "isEnabled": true});
    let err = bridge
        .connect(server.as_object().cloned().unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err, "boom\n");
    assert!(bridge.connection("noisy").is_none());
}
