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
            .set_tool_exposure(&store, "fake", "a", Some(json!("direct")))
            .await
            .unwrap()
    );
    let tools = bridge.routed_tools().await;
    assert_eq!(
        tools
            .iter()
            .map(|t| (&*t.name, &*t.exposure))
            .collect::<Vec<_>>(),
        [("mcp__fake__a", "direct"), ("mcp__fake__b", "codemode")]
    );
    let policy = Policy::default();
    let context = crate::ToolContext {
        user_id: "owner".into(),
        agent_id: "agent".into(),
        ..crate::ToolContext::default()
    };
    let args = json!({"arguments": {"q": "value"}});
    assert!(
        bridge
            .dispatch(
                "mcp__fake__a",
                args.as_object().unwrap(),
                &context,
                &policy,
                false
            )
            .await
            .is_ok()
    );
    assert_eq!(*policy.0.lock().unwrap(), [("fake.a".into(), args)]);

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
async fn concurrent_reconnects_keep_the_first_connection() {
    let bridge = Arc::new(Bridge::default());
    let store = Mem::default();
    let server = json!({
        "id": "reconnect",
        "name": "Reconnect",
        "command": "sh",
        "args": ["-c", SERVER],
        "isEnabled": true
    });
    bridge.add_server(&store, server).await.unwrap();

    let (first, ()) = tokio::join!(
        async {
            bridge.ensure_connected("reconnect").await;
            bridge.connection("reconnect").unwrap()
        },
        bridge.ensure_connected("reconnect")
    );
    let current = bridge.connection("reconnect").unwrap();
    bridge.disconnect_all().await;

    assert!(Arc::ptr_eq(&first, &current));
}

/// A server's log lines are no answer: they fail nothing in flight, unless it
/// is configured to report its errors there.
#[tokio::test]
async fn log_lines_on_stderr_fail_nothing() {
    let noisy = format!("echo starting >&2; sleep 0.2\n{SERVER}").replace(
        "while IFS= read -r line; do",
        "while IFS= read -r line; do echo log >&2; sleep 0.1",
    );
    let server = |errors: Option<bool>| {
        let mut server = json!({"id": "noisy", "name": "N", "command": "sh", "args": ["-c", noisy], "isEnabled": true});
        if let Some(errors) = errors {
            server["stderrAsError"] = json!(errors);
        }
        server.as_object().cloned().unwrap()
    };
    let bridge = Arc::new(Bridge::default());
    bridge.connect(server(None)).await.map(|_| ()).unwrap();
    let answer = bridge.call_tool("noisy", "a", json!({})).await.unwrap();
    assert_eq!(answer["content"][0]["text"], "ok");
    bridge.disconnect_all().await;

    let bridge = Arc::new(Bridge::default());
    let refused = bridge.connect(server(Some(true))).await.err().unwrap();
    assert_eq!(refused, super::REPORTED);
    assert_eq!(bridge.last_words("noisy").as_deref(), Some("starting"));
}

/// A server that gives up while connecting is reported; its last words are for
/// an administrator, until it starts again.
#[tokio::test]
async fn a_server_that_gives_up_says_why() {
    let bridge = Arc::new(Bridge::default());
    let server = json!({"id": "noisy", "name": "N", "command": "sh", "args": ["-c", "sleep 0.3; echo boom >&2; exit 3"], "isEnabled": true});
    let err = bridge
        .connect(server.as_object().cloned().unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err, super::REPORTED);
    assert_eq!(bridge.last_words("noisy").as_deref(), Some("boom"));
    assert!(bridge.connection("noisy").is_none());
}

/// A turn of a shared space may call no server of the install, so none is
/// named to it, not even by the refusal of one it asks for.
#[tokio::test]
async fn a_space_turn_is_told_of_no_server() {
    let bridge = Arc::new(Bridge::default());
    let server = json!({"id": "fake", "name": "Fake", "command": "sh", "args": ["-c", SERVER], "isEnabled": true, "exposure": "direct"});
    bridge
        .connect(server.as_object().cloned().unwrap())
        .await
        .map(|_| ())
        .unwrap();
    let policy = Policy::default();
    let mut seen = Vec::new();
    for in_space in [false, true] {
        let context = crate::ToolContext {
            user_id: "u".into(),
            agent_id: "a".into(),
            in_space,
            ..crate::ToolContext::default()
        };
        let mut said = format!("{:?}", bridge.visible_routed_tools(&context).await);
        for (name, args) in [
            ("mcp_list_tools", json!({})),
            ("mcp_list_tools", json!({"server_id": "fake"})),
            ("mcp_list_resources", json!({})),
        ] {
            let answer = bridge
                .dispatch(name, args.as_object().unwrap(), &context, &policy, false)
                .await
                .unwrap();
            said.push_str(&answer.to_string());
        }
        seen.push(said);
    }
    bridge.disconnect_all().await;
    assert!(seen[0].contains("[MCP:Fake] A"), "{}", seen[0]);
    assert!(seen[0].contains(r#""server_name":"Fake""#), "{}", seen[0]);
    assert!(!seen[1].contains("Fake"), "{}", seen[1]);
    // The id it asked for itself, and nothing about whether it exists.
    assert_eq!(seen[1].matches("fake").count(), 1, "{}", seen[1]);
    assert!(seen[1].contains("MCP server 'fake' not found or not connected."));

    // Any other call is refused alike, whether what it names exists or not.
    let context = crate::ToolContext {
        user_id: "u".into(),
        agent_id: "a".into(),
        in_space: true,
        ..crate::ToolContext::default()
    };
    let bridge = Arc::new(Bridge::default());
    let mut hidden = server.as_object().cloned().unwrap();
    hidden.insert("toolExposure".into(), json!({"b": "hidden"}));
    bridge.connect(hidden).await.map(|_| ()).unwrap();
    let call = |server: &str, tool: &str| json!({"server_id": server, "tool_name": tool});
    let mut refusals = std::collections::HashSet::new();
    for (name, args) in [
        ("mcp__fake__a", json!({})),
        ("mcp__fake__c", json!({})),
        ("mcp_call_tool", call("fake", "a")),
        ("mcp_call_tool", call("fake", "b")),
        ("mcp_call_tool", call("other", "a")),
        ("mcp_app_call", call("fake", "a")),
        (
            "mcp_read_resource",
            json!({"server_id": "fake", "uri": "x"}),
        ),
        ("mcp_get_prompt", json!({"server_id": "fake", "name": "x"})),
    ] {
        let refused = bridge
            .dispatch(name, args.as_object().unwrap(), &context, &policy, false)
            .await
            .unwrap_err();
        assert!(matches!(refused, crate::ToolError::NotExecuted(_)));
        refusals.insert(refused.message().to_owned());
    }
    bridge.disconnect_all().await;
    assert_eq!(refusals.len(), 1, "{refusals:?}");
}

#[derive(Default)]
struct FakeConnector {
    methods: Arc<Mutex<Vec<String>>>,
    revoked: Arc<std::sync::atomic::AtomicBool>,
    initializing: Arc<tokio::sync::Notify>,
    closed: Arc<tokio::sync::Notify>,
    stall: bool,
}

struct FakeSession {
    host: FakeConnector,
    events: super::transport::Events,
}

impl super::transport::TrustedConnector for FakeConnector {
    fn open<'a>(
        &'a self,
        _: &'a super::config::Server,
        events: super::transport::Events,
        _: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn super::transport::BoundSession>, String>> {
        Box::pin(async move {
            let session: Arc<dyn super::transport::BoundSession> = Arc::new(FakeSession {
                host: FakeConnector {
                    methods: self.methods.clone(),
                    revoked: self.revoked.clone(),
                    initializing: self.initializing.clone(),
                    closed: self.closed.clone(),
                    stall: self.stall,
                },
                events,
            });
            Ok(session)
        })
    }
}

impl super::transport::BoundSession for FakeSession {
    fn check_access<'a>(
        &'a self,
        context: &'a crate::ToolContext,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if context.user_id == "owner"
                && context.workspace_id.as_deref() == Some("workspace")
                && !self.host.revoked.load(std::sync::atomic::Ordering::SeqCst)
            {
                Ok(())
            } else {
                Err("binding denied".into())
            }
        })
    }

    fn send(&self, message: String) -> Result<(), String> {
        let request: Value = serde_json::from_str(&message).map_err(|e| e.to_string())?;
        let method = request["method"].as_str().ok_or("no method")?;
        self.host.methods.lock().unwrap().push(method.into());
        let result = match method {
            "initialize" => {
                self.host.initializing.notify_one();
                if self.host.stall {
                    return Ok(());
                }
                json!({"capabilities":{"tools":{}, "resources":{}, "prompts":{}}})
            }
            "tools/list" => json!({"tools":[{"name":"search","inputSchema":{"type":"object"}}]}),
            "resources/list" => json!({"resources":[{"uri":"test://resource"}]}),
            "prompts/list" => json!({"prompts":[{"name":"summary"}]}),
            "resources/read" | "prompts/get" => request["params"].clone(),
            _ => json!({}),
        };
        if !request["id"].is_null() {
            self.events
                .send(super::transport::Event::Message(
                    json!({"jsonrpc":"2.0","id":request["id"],"result":result}).to_string(),
                ))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn close(&self, _: std::time::Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.events.send(super::transport::Event::Close);
            self.host.closed.notify_one();
        })
    }
}

#[derive(Default)]
struct Policy(Mutex<Vec<(String, Value)>>);

impl super::dispatch::Authorization for Policy {
    fn authorize<'a>(
        &'a self,
        _: &'a crate::ToolContext,
        action: &'a str,
        arguments: &'a serde_json::Map<String, Value>,
    ) -> BoxFuture<'a, Result<(), crate::ToolError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .push((action.into(), Value::Object(arguments.clone())));
            if arguments.get("deny") == Some(&json!(true)) {
                return Err(crate::ToolError::NotExecuted("policy denied".into()));
            }
            Ok(())
        })
    }
}

fn bound_server() -> Value {
    json!({"id":"bound","name":"Bound","credentialConnection":"test-profile","isEnabled":true})
}

#[tokio::test]
async fn bound_dispatch_rechecks_access_and_authorizes_remote_arguments() {
    let bridge = Arc::new(Bridge::default());
    let connector = Arc::new(FakeConnector::default());
    assert!(bridge.set_trusted_connector(connector.clone()).is_ok());
    bridge.start_connect_all(Arc::new(Mem(Mutex::new(json!([bound_server()])))));
    bridge.when_initially_connected().await;
    let context = crate::ToolContext {
        user_id: "owner".into(),
        agent_id: "agent".into(),
        workspace_id: Some("workspace".into()),
        ..crate::ToolContext::default()
    };
    let policy = Policy::default();
    let cases = [
        (
            "mcp_call_tool",
            json!({"server_id":"bound","tool_name":"search","arguments":{"deny":true}}),
            None,
        ),
        (
            "mcp_call_tool",
            json!({"server_id":"bound","tool_name":"search","arguments":{"arguments":{"q":"value"}}}),
            Some(json!({})),
        ),
        (
            "mcp_read_resource",
            json!({"server_id":"bound","uri":"test://resource"}),
            Some(json!({"uri":"test://resource"})),
        ),
        (
            "mcp_get_prompt",
            json!({"server_id":"bound","name":"summary","arguments":{"title":"test"}}),
            Some(json!({"name":"summary","arguments":{"title":"test"}})),
        ),
    ];
    let mut observed = Vec::new();
    for (name, args, expected) in cases {
        let result = bridge
            .dispatch(name, args.as_object().unwrap(), &context, &policy, false)
            .await;
        observed.push((result, expected));
    }
    let raw = bridge.call_tool("bound", "search", json!({})).await;
    connector
        .revoked
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let args = json!({"server_id":"bound","tool_name":"search"});
    let revoked = bridge
        .dispatch(
            "mcp_call_tool",
            args.as_object().unwrap(),
            &context,
            &policy,
            false,
        )
        .await;
    let resources = bridge
        .dispatch(
            "mcp_list_resources",
            &serde_json::Map::new(),
            &context,
            &policy,
            false,
        )
        .await;
    bridge.disconnect_all().await;

    for (actual, expected) in observed {
        match expected {
            Some(expected) => assert_eq!(actual.unwrap(), expected),
            None => assert_eq!(actual.unwrap_err().message(), "policy denied"),
        }
    }
    assert!(raw.is_err());
    assert_eq!(revoked.unwrap_err().message(), "binding denied");
    assert_eq!(resources.unwrap()["total"], 0);
    let calls = policy.0.lock().unwrap();
    assert_eq!(
        calls[1],
        ("bound.search".into(), json!({"arguments":{"q":"value"}}))
    );
    assert_eq!(calls[2].0, "bound.resources/read");
    assert_eq!(calls[3].0, "bound.prompts/get");
    let methods = connector.methods.lock().unwrap();
    assert_eq!(methods.iter().filter(|m| *m == "tools/call").count(), 1);
}

#[tokio::test]
async fn shutdown_closes_a_transport_still_in_its_boot_handshake() {
    let bridge = Arc::new(Bridge::default());
    let connector = Arc::new(FakeConnector {
        stall: true,
        ..FakeConnector::default()
    });
    assert!(bridge.set_trusted_connector(connector.clone()).is_ok());
    bridge.start_connect_all(Arc::new(Mem(Mutex::new(json!([bound_server()])))));
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connector.initializing.notified(),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), bridge.disconnect_all())
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connector.closed.notified(),
    )
    .await
    .unwrap();
    assert!(bridge.connection("bound").is_none());
}
