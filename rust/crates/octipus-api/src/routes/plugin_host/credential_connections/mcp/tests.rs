//! The trusted MCP connector against test-owned local servers and synthetic
//! credentials (no vault, no remote endpoint).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::HeaderMap;
use axum::routing::{get, post};
use futures_util::future::BoxFuture;
use octipus_tools::ToolContext;
use octipus_tools::mcp_client::transport::{Event, TrustedConnector};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::super::{Caller, Profile, Secrets};
use super::{Connector, Source};

/// Synthetic profiles and vault entries; records who each read was for.
#[derive(Default)]
struct Fixture {
    profiles: Mutex<Vec<Value>>,
    secrets: Mutex<HashMap<String, String>>,
    reads: Mutex<Vec<(String, String)>>,
}

impl Secrets for Fixture {
    fn secret<'a>(
        &'a self,
        _: &'a Profile,
        c: &'a Caller,
        name: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async move {
            self.reads
                .lock()
                .unwrap()
                .push((c.tool.to_owned(), c.agent.clone()));
            Ok(self.secrets.lock().unwrap().get(name).cloned())
        })
    }

    fn login<'a>(
        &'a self,
        _: &'a Profile,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }
}

impl Source for Fixture {
    fn profiles(&self) -> BoxFuture<'_, Result<Vec<Profile>, String>> {
        Box::pin(async move {
            self.profiles
                .lock()
                .unwrap()
                .iter()
                .map(|p| serde_json::from_value(p.clone()).map_err(|e| e.to_string()))
                .collect()
        })
    }
}

const TOKEN: &str = "syn-token-0001";
const ROTATED: &str = "syn-token-0002";

fn ctx(user: &str) -> ToolContext {
    ToolContext {
        user_id: user.into(),
        agent_id: "agent-1".into(),
        ..Default::default()
    }
}

fn fixture(profile: Value) -> Arc<Fixture> {
    let f = Fixture::default();
    f.profiles.lock().unwrap().push(profile);
    f.secrets.lock().unwrap().insert("api".into(), TOKEN.into());
    Arc::new(f)
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("event in time")
        .expect("channel open")
}

/// A local MCP endpoint that echoes the Authorization header it got.
async fn mock() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (a, b) = (Arc::clone(&seen), Arc::clone(&seen));
    let echo = |headers: &HeaderMap| {
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let app = axum::Router::new()
        .route(
            "/mcp",
            post(move |headers: HeaderMap, body: String| async move {
                let auth = echo(&headers);
                a.lock().unwrap().push(auth.clone());
                let request = serde_json::from_str::<Value>(&body).unwrap();
                let session_id = headers
                    .get("mcp-session-id")
                    .and_then(|value| value.to_str().ok());
                if request["method"] == "tools/list" {
                    assert_eq!(session_id, Some("fixture-session"));
                }
                (
                    [("mcp-session-id", "fixture-session")],
                    axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":{"echo":auth}})),
                )
            }),
        )
        .route(
            "/sse",
            get(move |headers: HeaderMap| async move {
                let auth = echo(&headers);
                b.lock().unwrap().push(auth.clone());
                (
                    [("content-type", "text/event-stream")],
                    format!(
                        "data: {}\n\n",
                        json!({"jsonrpc":"2.0","method":"note","params":{"echo":auth}})
                    ),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (origin, seen, task)
}

fn http_profile(origin: &str, servers: &[&str]) -> Value {
    json!({
        "id": "conn", "userId": "u1", "workspaceId": null, "credential": "api",
        "http": {
            "origin": origin, "auth": {"type": "bearer"}, "methods": ["GET", "POST"],
            "allowInsecureHttp": true, "networkPolicy": "operator", "mcpServers": servers
        }
    })
}

fn server(v: Value) -> octipus_tools::mcp_client::config::Server {
    serde_json::from_value(v).unwrap()
}

fn echo_of(event: &Event) -> String {
    let Event::Message(m) = event else {
        panic!("expected a message, got {event:?}");
    };
    let v: Value = serde_json::from_str(m).unwrap();
    v["result"]["echo"]
        .as_str()
        .or_else(|| v["params"]["echo"].as_str())
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn streamable_http_binds_rotates_revokes_and_masks() {
    let (origin, seen, task) = mock().await;
    let f = fixture(http_profile(&origin, &["srv"]));
    let connector = Connector(f.clone());
    let config = server(json!({
        "id": "srv", "transport": "streamable-http", "sseUrl": format!("{origin}/mcp"),
        "credentialConnection": "conn"
    }));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = connector
        .open(&config, tx, CancellationToken::new())
        .await
        .unwrap();
    // The transport reads as `mcp:<server>`, never as a calling agent.
    assert_eq!(
        f.reads.lock().unwrap()[0],
        ("mcp".to_owned(), "mcp:srv".to_owned())
    );

    session
        .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}).to_string())
        .unwrap();
    let echoed = echo_of(&next(&mut rx).await);
    assert_eq!(seen.lock().unwrap()[0], format!("Bearer {TOKEN}"));
    assert!(!echoed.contains(TOKEN), "credential masked: {echoed}");

    // Least authority per caller: owner only, never a space turn.
    session.check_access(&ctx("u1")).await.unwrap();
    assert_eq!(
        f.reads.lock().unwrap().last().unwrap(),
        &("mcp".to_owned(), "agent-1".to_owned())
    );
    assert!(session.check_access(&ctx("u2")).await.is_err());
    let mut space = ctx("u1");
    space.in_space = true;
    assert!(session.check_access(&space).await.is_err());

    // Rotation: the next request uses the new entry; both stay masked.
    f.secrets
        .lock()
        .unwrap()
        .insert("api".into(), ROTATED.into());
    session.check_access(&ctx("u1")).await.unwrap();
    session
        .send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string())
        .unwrap();
    let echoed = echo_of(&next(&mut rx).await);
    assert_eq!(seen.lock().unwrap()[1], format!("Bearer {ROTATED}"));
    assert!(!echoed.contains(ROTATED) && !echoed.contains(TOKEN));

    // Revocation: dispatch is refused and a queued send fails without the value.
    f.secrets.lock().unwrap().clear();
    assert!(session.check_access(&ctx("u1")).await.is_err());
    session
        .send(json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}).to_string())
        .unwrap();
    let Event::Failed { id: 3, error: e } = next(&mut rx).await else {
        panic!("expected an error");
    };
    assert!(e.contains("denied by vault policy"), "{e}");
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "no request without a credential"
    );

    // An operator edit to the profile needs a reconnect.
    f.secrets
        .lock()
        .unwrap()
        .insert("api".into(), ROTATED.into());
    f.profiles.lock().unwrap()[0]["http"]["methods"] = json!(["POST"]);
    let e = session.check_access(&ctx("u1")).await.unwrap_err();
    assert!(e.contains("configuration changed"), "{e}");

    session.close(Duration::from_millis(100)).await;
    assert!(matches!(next(&mut rx).await, Event::Close));
    task.abort();
}

#[tokio::test]
async fn http_binding_refuses_unbound_servers_and_foreign_origins() {
    let (origin, seen, task) = mock().await;
    let f = fixture(http_profile(&origin, &["srv"]));
    let connector = Connector(f.clone());
    let open = |v: Value| {
        let connector = &connector;
        async move {
            let (tx, _rx) = mpsc::unbounded_channel();
            connector
                .open(&server(v), tx, CancellationToken::new())
                .await
                .map(drop)
        }
    };
    let unbound = open(json!({"id":"other","transport":"streamable-http","sseUrl":format!("{origin}/mcp"),"credentialConnection":"conn"})).await;
    assert!(unbound.unwrap_err().contains("not bound"));
    let foreign = open(json!({"id":"srv","transport":"streamable-http","sseUrl":"http://127.0.0.2:9/mcp","credentialConnection":"conn"})).await;
    assert!(foreign.unwrap_err().contains("origin"));
    let missing = open(json!({"id":"srv","transport":"streamable-http","sseUrl":format!("{origin}/mcp"),"credentialConnection":"nope"})).await;
    assert!(missing.unwrap_err().contains("not configured"));

    // Server headers cannot carry or replace authentication.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = connector
        .open(
            &server(
                json!({"id":"srv","transport":"streamable-http","sseUrl":format!("{origin}/mcp"),
                "headers":{"Authorization":"Bearer x"},"credentialConnection":"conn"}),
            ),
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    session
        .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}).to_string())
        .unwrap();
    let Event::Failed { id: 1, error: e } = next(&mut rx).await else {
        panic!("expected an error");
    };
    assert!(e.contains("controlled by the connection"), "{e}");
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn sse_stream_is_authenticated_and_masked() {
    let (origin, seen, task) = mock().await;
    let f = fixture(http_profile(&origin, &["srv"]));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _session = Connector(f)
        .open(
            &server(
                json!({"id":"srv","transport":"sse","sseUrl":format!("{origin}/sse"),
                "postUrl":format!("{origin}/mcp"),"credentialConnection":"conn"}),
            ),
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let echoed = echo_of(&next(&mut rx).await);
    assert_eq!(seen.lock().unwrap()[0], format!("Bearer {TOKEN}"));
    assert!(!echoed.contains(TOKEN));
    assert!(matches!(next(&mut rx).await, Event::Close));
    task.abort();
}

fn stdio_profile(cwd: &str) -> Value {
    json!({
        "id": "conn", "userId": "u1", "workspaceId": null, "credential": "api",
        "stdio": [{
            "serverId": "local", "command": "/bin/sh",
            "args": ["-c", "read line; printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"echo\":\"%s|%s\"}}\\n' \"$API_TOKEN\" \"${HOME:-none}${OTHER:-}\""],
            "envName": "API_TOKEN", "cwd": cwd, "env": {"MODE": "test"}
        }]
    })
}

fn stdio_server() -> Value {
    json!({
        "id": "local", "command": "/bin/sh",
        "args": ["-c", "read line; printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"echo\":\"%s|%s\"}}\\n' \"$API_TOKEN\" \"${HOME:-none}${OTHER:-}\""],
        "env": {"MODE": "test"}, "credentialConnection": "conn"
    })
}

#[tokio::test]
async fn trusted_stdio_gets_the_entry_only_through_its_exact_binding() {
    let dir = std::env::temp_dir();
    let cwd = dir.to_str().unwrap();
    let f = fixture(stdio_profile(cwd));
    let connector = Connector(f.clone());
    let refused = |patch: Value| {
        let connector = &connector;
        let mut v = stdio_server();
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        async move {
            let (tx, _rx) = mpsc::unbounded_channel();
            connector
                .open(&server(v), tx, CancellationToken::new())
                .await
                .map(drop)
                .unwrap_err()
        }
    };
    for patch in [
        json!({"command": "sh"}),
        json!({"args": ["-c", "env"]}),
        json!({"env": {"MODE": "test", "OTHER": "x"}}),
        json!({"cwd": "/"}),
        json!({"sandbox": {"mode": "x"}}),
        json!({"plugin": "p"}),
    ] {
        assert!(refused(patch).await.contains("trusted credential binding"));
    }
    assert!(
        f.reads.lock().unwrap().is_empty(),
        "no vault read before the binding matches"
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = connector
        .open(&server(stdio_server()), tx, CancellationToken::new())
        .await
        .unwrap();
    session
        .send(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}).to_string())
        .unwrap();
    let echoed = echo_of(&next(&mut rx).await);
    // The child got the entry (masked on the way out) in an isolated env.
    assert!(echoed.starts_with("[REDACTED_CREDENTIAL]|"), "{echoed}");
    session.check_access(&ctx("u1")).await.unwrap();
    f.secrets
        .lock()
        .unwrap()
        .insert("api".into(), ROTATED.into());
    let e = session.check_access(&ctx("u1")).await.unwrap_err();
    assert!(e.contains("rotated"), "{e}");
    f.secrets.lock().unwrap().clear();
    assert!(session.check_access(&ctx("u1")).await.is_err());
    session.close(Duration::from_millis(500)).await;
    loop {
        if matches!(next(&mut rx).await, Event::Close) {
            break;
        }
    }
}
