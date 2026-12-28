//! The dark `/gateway` and `/ws/browser-bridge` routes over real sockets.
//!
//! - The Node-recorded `/gateway` streams of `fixtures/node-recordings/25-gateway-ws.json`
//!   (handshake, `permission.pending`, `AUTH_REQUIRED`, `INVALID_MESSAGE`,
//!   clean closes) replay through the Rust front and give the same frames and
//!   close codes after the conformance normalization; the `chat.send` turn is
//!   the message handler's (3j-3b-9) and is checked there.
//! - The resource refusal Node recorded in `40-gateway-native.json`.
//! - Without the dark switch the routes stay with Node (proxied).
//! - The frame cap, artifact viewers, and the browser bridge handshake.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::gateway_common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gateway_common::Stub;
use octipus_agent::hub::{Hub, NewEvent};
use octipus_api::gateway::{Gateway, GatewayConfig, UserChanges};
use octipus_api::{AppState, router};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn baseline(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/node-recordings")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `<uuid:N>` placeholders ↔ real uuids the schemas accept.
fn real_uuid(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn fill(v: &Value) -> Value {
    match v {
        Value::String(s) if s.contains("<uuid:") => {
            let (head, rest) = s.split_once("<uuid:").unwrap();
            let (n, tail) = rest.split_once('>').unwrap();
            json!(format!("{head}{}{tail}", real_uuid(n.parse().unwrap())))
        }
        Value::Array(a) => Value::Array(a.iter().map(fill).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), fill(x))).collect()),
        _ => v.clone(),
    }
}

/// The conformance normalization, as far as these frames need it.
fn normalize(v: &Value) -> Value {
    match v {
        Value::String(s) if s.contains("00000000-0000-4000-8000-") => {
            let (head, rest) = s.split_once("00000000-0000-4000-8000-").unwrap();
            json!(format!(
                "{head}<uuid:{}>{}",
                rest[..12].trim_start_matches('0'),
                &rest[12..]
            ))
        }
        Value::String(s) if s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()) => {
            json!("<hex>")
        }
        Value::Array(a) => Value::Array(a.iter().map(normalize).collect()),
        // The baseline stores keys sorted.
        Value::Object(m) => Value::Object(
            m.iter()
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .map(|(k, x)| {
                    let x = match k.as_str() {
                        "serverTime" => json!("<time>"),
                        "serverTimezone" => json!("<tz>"),
                        _ => normalize(x),
                    };
                    (k.clone(), x)
                })
                .collect(),
        ),
        _ => v.clone(),
    }
}

struct Front {
    addr: SocketAddr,
    gateway: Arc<Gateway>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Front {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn front(dark: &[&str], stub: Stub, max_frame_bytes: usize) -> Front {
    configured_front(Some(dark), stub, max_frame_bytes).await
}

async fn configured_front(dark: Option<&[&str]>, stub: Stub, max_frame_bytes: usize) -> Front {
    let changes = Arc::clone(&stub.changes);
    let gateway = Gateway::with_changes(
        Hub::new(500),
        Arc::new(stub),
        GatewayConfig {
            max_frame_bytes: Some(max_frame_bytes),
            ..GatewayConfig::default()
        },
        changes,
    );
    // Node's provider reads the permission manager; nothing is pending here.
    gateway.set_pending_snapshot_provider(Arc::new(|_| {
        Box::pin(async { Ok(json!({"requests": [], "approvals": []})) })
    }));
    let state = AppState::new(None, None)
        .unwrap()
        .with_gateway(Arc::clone(&gateway));
    let state = match dark {
        Some(groups) => state.with_dark_groups(groups.iter().map(|g| (*g).to_owned()).collect()),
        None => state,
    };
    let app = router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Front {
        addr,
        gateway,
        task,
    }
}

fn baseline_stub() -> Stub {
    let mut stub = Stub::new(Arc::new(UserChanges::default()));
    // The recorded user is an admin, normalized to `<uuid:2>`.
    stub.sessions = vec![("<redacted>", "00000000-0000-4000-8000-000000000002", true)];
    stub
}

async fn connect(addr: SocketAddr, path: &str) -> Ws {
    tokio_tungstenite::connect_async(format!("ws://{addr}{path}"))
        .await
        .unwrap()
        .0
}

/// Frames until `until` matches one (included), or the timeout.
async fn read_until(ws: &mut Ws, got: &mut Vec<Value>, until: impl Fn(&Value) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let next = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("frame within 5 s");
        match next {
            Some(Ok(Message::Text(t))) => {
                let v: Value = serde_json::from_str(&t).unwrap();
                let done = until(&v);
                got.push(v);
                if done {
                    return;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("socket ended: {other:?}"),
        }
    }
}

/// Close as the recorded client did and return the code it observed.
async fn close_like(ws: &mut Ws, code: u64, got: &mut Vec<Value>) -> u16 {
    let frame = (code == 1000).then(|| CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    });
    ws.close(frame).await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(f))) => return f.map_or(1005, |f| u16::from(f.code)),
            Some(Ok(Message::Text(t))) => got.push(serde_json::from_str(&t).unwrap()),
            Some(Ok(_)) => {}
            other => panic!("no close echo: {other:?}"),
        }
    }
}

fn sorted(frames: impl IntoIterator<Item = Value>) -> Vec<String> {
    let mut v: Vec<String> = frames.into_iter().map(|f| f.to_string()).collect();
    v.sort();
    v
}

#[tokio::test]
async fn replays_the_node_recorded_gateway_streams() {
    let front = front(&["gateway"], baseline_stub(), 262_144).await;
    let recorded = baseline("25-gateway-ws.json");
    let mut replayed = 0;
    for record in recorded["ws"].as_array().unwrap() {
        let frames = record["frames"].as_array().unwrap();
        let out: Vec<&Value> = frames
            .iter()
            .filter(|f| f["dir"] == "out")
            .map(|f| &f["data"])
            .collect();
        // The `chat.send` turn needs the message handler (3j-3b-9).
        let has_auth = out.iter().any(|f| f["type"] == "auth");
        if has_auth && out.iter().any(|f| f["type"] == "chat.send") {
            continue;
        }
        let close_code = frames.iter().find(|f| f["dir"] == "close").unwrap()["data"]["code"]
            .as_u64()
            .unwrap();
        let mut ws = connect(front.addr, "/gateway").await;
        let mut got = vec![];
        if has_auth {
            let auth = out.iter().find(|f| f["type"] == "auth").unwrap();
            ws.send(Message::Text(fill(auth).to_string().into()))
                .await
                .unwrap();
            read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
            let sub = out.iter().find(|f| f["type"] == "subscribe").unwrap();
            ws.send(Message::Text(fill(sub).to_string().into()))
                .await
                .unwrap();
            read_until(&mut ws, &mut got, |f| f["type"] == "permission.pending").await;
        }
        for f in out
            .iter()
            .filter(|f| f["type"] != "auth" && f["type"] != "subscribe")
        {
            let text = match f {
                Value::String(raw) => raw.clone(),
                other => fill(other).to_string(),
            };
            ws.send(Message::Text(text.into())).await.unwrap();
            read_until(&mut ws, &mut got, |f| f["type"] == "error").await;
        }
        let observed = close_like(&mut ws, close_code, &mut got).await;
        let want: Vec<Value> = frames
            .iter()
            .filter(|f| f["dir"] == "in")
            .map(|f| normalize(&f["data"]))
            .collect();
        assert_eq!(
            sorted(got.iter().map(normalize)),
            sorted(want),
            "record {record}"
        );
        assert_eq!(u64::from(observed), close_code, "close code of {record}");
        replayed += 1;
    }
    assert_eq!(replayed, 5, "every record but the chat turn");
    // Every socket is gone from the gateway once closed.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(front.gateway.connection_count(), (0, 0, 0));
}

#[tokio::test]
async fn refuses_a_resource_with_the_node_recorded_frame() {
    let want = baseline("40-gateway-native.json")["ws"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| r["frames"].as_array().unwrap().clone())
        .find(|f| {
            f["dir"] == "in"
                && f["data"]["message"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("Not allowed to subscribe to artifact:"))
        })
        .unwrap()["data"]
        .clone();
    let resource = want["message"]
        .as_str()
        .unwrap()
        .trim_start_matches("Not allowed to subscribe to ")
        .to_owned();
    let front = front(&["gateway"], baseline_stub(), 262_144).await;
    let mut ws = connect(front.addr, "/gateway").await;
    let mut got = vec![];
    ws.send(Message::Text(json!({"type": "auth", "method": "session_token", "credentials": {"token": "<redacted>"}, "clientType": "webchat"}).to_string().into())).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    ws.send(Message::Text(
        fill(&json!({"type": "subscribe", "resources": [resource]}))
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let mut got = vec![];
    read_until(&mut ws, &mut got, |f| f["type"] == "error").await;
    assert_eq!(normalize(&got[0]), want);
}

#[tokio::test]
async fn disabled_test_sockets_return_native_unavailable() {
    let off = front(&[], baseline_stub(), 262_144).await;
    for path in ["/gateway", "/ws/browser-bridge"] {
        let err = tokio_tungstenite::connect_async(format!("ws://{}{path}", off.addr))
            .await
            .unwrap_err();
        // The native fallback is unavailable in this database-free fixture.
        assert!(
            matches!(err, tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status() == 503),
            "{path}: {err:?}"
        );
    }
    // The Rust handler refuses a plain GET locally.
    let front = front(&["gateway"], baseline_stub(), 262_144).await;
    let res = reqwest::get(format!("http://{}/gateway", front.addr))
        .await
        .unwrap();
    assert_eq!(res.status(), 404);
    assert_eq!(
        res.json::<Value>().await.unwrap(),
        json!({"error":"Not found"})
    );
}

#[tokio::test]
async fn a_frame_over_the_cap_closes_with_1009_and_events_reach_the_socket() {
    let front = front(&["gateway"], baseline_stub(), 2048).await;
    let mut ws = connect(front.addr, "/gateway").await;
    let mut got = vec![];
    ws.send(Message::Text(json!({"type": "auth", "method": "session_token", "credentials": {"token": "<redacted>"}, "clientType": "webchat"}).to_string().into())).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    assert_eq!(got[0]["maxFrameBytes"], 2048);
    ws.send(Message::Text(
        json!({"type": "subscribe", "patterns": ["*"]})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "permission.pending").await;
    // The hub's events fan out to the user's socket.
    front.gateway.hub().publish_event(NewEvent::new(
        "chat.response",
        "root",
        Some(&real_uuid(2)),
        Some("s"),
        json!({"ok": 1}),
    ));
    read_until(&mut ws, &mut got, |f| f["type"] == "event").await;
    assert_eq!(got.last().unwrap()["event"]["payload"], json!({"ok": 1}));
    ws.send(Message::Text("x".repeat(4096).into()))
        .await
        .unwrap();
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(f))) => break f,
            Some(Ok(_)) => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(close.map(|f| u16::from(f.code)), Some(1009));
}

/// An artifact viewer of `a1` signs in with `token`.
fn viewer_auth(token: &str) -> Message {
    let credentials = json!({ "artifactId": "a1", "token": token });
    let auth = json!({ "type": "auth", "method": "artifact_token", "credentials": credentials, "clientType": "webchat" });
    Message::Text(auth.to_string().into())
}

#[tokio::test]
async fn artifact_viewers_ping_and_follow_only_their_artifact() {
    let mut stub = baseline_stub();
    // Two tokens: one outlives the test, however slow the machine is, and one
    // is there to expire.
    let now = chrono::Utc::now().timestamp();
    stub.viewers = vec![("view", now + 3600), ("brief", now + 1)];
    let front = front(&["gateway"], stub, 262_144).await;
    let mut ws = connect(front.addr, "/gateway").await;
    let mut got = vec![];
    ws.send(viewer_auth("view")).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    assert_eq!(got[0]["userId"], "artifact:a1");
    assert_eq!(got[0]["capabilities"], json!(["subscribe", "ping"]));
    for (frame, until) in [
        (json!({"type": "command", "name": "x"}), "error"),
        (
            json!({"type": "subscribe", "resources": ["artifact:a2", "artifact:a1"]}),
            "subscribed",
        ),
    ] {
        ws.send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        read_until(&mut ws, &mut got, |f| f["type"] == until).await;
    }
    let tail: Vec<String> = got[1..].iter().map(Value::to_string).collect();
    assert_eq!(
        tail,
        [
            r#"{"type":"error","code":"FORBIDDEN","message":"An artifact connection cannot send command"}"#,
            r#"{"type":"error","code":"FORBIDDEN","message":"Not allowed to subscribe to artifact:a2"}"#,
            r#"{"type":"subscribed","resources":["artifact:a1"]}"#,
        ]
    );
    front
        .gateway
        .publish_to_resource("artifact:a1", &json!({"type": "event", "x": 1}));
    read_until(&mut ws, &mut got, |f| f["x"] == 1).await;
    // The token expires: the connection closes.
    let mut ws = connect(front.addr, "/gateway").await;
    ws.send(viewer_auth("brief")).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    let close = loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(f))) => break f.unwrap(),
            Some(Ok(_)) => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        (u16::from(close.code), close.reason.as_str()),
        (4001, "Artifact token expired")
    );
}

#[tokio::test]
async fn browser_bridge_handshake_commands_and_refusals() {
    let mut stub = baseline_stub();
    stub.master_key = Some("master-key".into());
    stub.api_tokens = vec![("octi_tok", "u9")];
    stub.sessions = vec![("tok9", "u9", false), ("tok8", "u8", false)];
    let front = front(&["ws", "gateway"], stub, 262_144).await;
    for (query, code, reason) in [
        ("", 4001, "Missing authentication token"),
        ("?token=nope", 4001, "Invalid authentication token"),
    ] {
        let mut ws = connect(front.addr, &format!("/ws/browser-bridge{query}")).await;
        match tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
        {
            Some(Ok(Message::Close(Some(f)))) => {
                assert_eq!((u16::from(f.code), f.reason.as_str()), (code, reason));
            }
            other => panic!("{other:?}"),
        }
    }
    let mut ws = connect(front.addr, "/ws/browser-bridge?token=octi_tok").await;
    let mut got = vec![];
    read_until(&mut ws, &mut got, |f| f["type"] == "ready").await;
    ws.send(Message::Text(
        json!({"type": "connect", "version": "2.1.0", "capabilities": ["tabs", 3]})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "connected").await;
    ws.send(Message::Text(json!({"type": "ping"}).to_string().into()))
        .await
        .unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "pong").await;
    // A picked element goes to the user's web tabs, and to nobody else's.
    let picked = async |ws: &mut Ws| -> Value {
        let element = json!({"type": "element_picked", "element": {"selector": "#save"}});
        ws.send(Message::Text(element.to_string().into()))
            .await
            .unwrap();
        let mut got = vec![];
        read_until(ws, &mut got, |f| f["type"] == "element_sent").await;
        got.pop().unwrap()
    };
    assert_eq!(picked(&mut ws).await["tabs"], 0);
    let web = async |token: &str, client: &str| -> Ws {
        let mut tab = connect(front.addr, "/gateway").await;
        let auth = json!({"type": "auth", "method": "session_token",
            "credentials": {"token": token}, "clientType": client});
        tab.send(Message::Text(auth.to_string().into()))
            .await
            .unwrap();
        read_until(&mut tab, &mut vec![], |f| f["type"] == "auth_ok").await;
        tab
    };
    let mut tab = web("tok9", "webchat").await;
    let _terminal = web("tok9", "tui").await;
    let _someone_else = web("tok8", "webchat").await;
    assert_eq!(picked(&mut ws).await["tabs"], 1);
    let mut got = vec![];
    read_until(&mut tab, &mut got, |f| f["type"] == "browser.element").await;
    assert_eq!(got.last().unwrap()["selector"], "#save");
    // The master key still signs in (legacy).
    let mut legacy = connect(front.addr, "/ws/browser-bridge?token=master-key").await;
    read_until(&mut legacy, &mut vec![], |f| f["type"] == "ready").await;
    legacy.close(None).await.unwrap();
}

#[tokio::test]
async fn dark_switch_enables_only_the_named_socket_group() {
    for (enabled, disabled) in [("gateway", "/ws/browser-bridge"), ("ws", "/gateway")] {
        let front = front(&[enabled], baseline_stub(), 2048).await;
        let err = tokio_tungstenite::connect_async(format!("ws://{}{disabled}", front.addr))
            .await
            .unwrap_err();
        assert!(
            matches!(err, tokio_tungstenite::tungstenite::Error::Http(ref r) if r.status() == 503),
            "{enabled} must not enable {disabled}: {err:?}"
        );
    }
}

#[tokio::test]
async fn frame_cap_counts_bytes_and_accepts_the_exact_boundary() {
    let front = front(&["gateway"], baseline_stub(), 2048).await;
    let mut ws = connect(front.addr, "/gateway").await;
    let mut got = vec![];
    ws.send(Message::Text(json!({"type": "auth", "method": "session_token", "credentials": {"token": "<redacted>"}, "clientType": "webchat"}).to_string().into())).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    // Unknown ping fields are stripped. Multibyte padding exercises byte,
    // rather than character, accounting at the transport boundary.
    let frame = format!(r#"{{"type":"ping","padding":"{}"}}"#, "é".repeat(1010));
    assert_eq!(frame.len(), 2048);
    for message in [
        Message::Text(frame.clone().into()),
        Message::Binary(frame.into_bytes().into()),
    ] {
        ws.send(message).await.unwrap();
        read_until(&mut ws, &mut got, |f| f["type"] == "pong").await;
    }
    ws.send(Message::Binary(vec![b'x'; 2049].into()))
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap();
    assert!(
        matches!(next, Some(Ok(Message::Close(Some(ref f)))) if u16::from(f.code) == 1009),
        "{next:?}"
    );
}

#[tokio::test]
async fn invalid_frames_do_not_poison_ping_and_shutdown_releases_connections() {
    let front = front(&["gateway"], baseline_stub(), 2048).await;
    let mut ws = connect(front.addr, "/gateway").await;
    let mut got = vec![];
    ws.send(Message::Text("{".into())).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "error").await;
    assert_eq!(got.last().unwrap()["code"], "INVALID_MESSAGE");
    ws.send(Message::Text(json!({"type": "auth", "method": "session_token", "credentials": {"token": "<redacted>"}, "clientType": "webchat"}).to_string().into())).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    // Fixed workload; timing is diagnostic, never a flaky pass/fail threshold.
    let started = std::time::Instant::now();
    for _ in 0..16 {
        ws.send(Message::Text(r#"{"type":"ping"}"#.into()))
            .await
            .unwrap();
        read_until(&mut ws, &mut got, |f| f["type"] == "pong").await;
    }
    eprintln!(
        "gateway ping benchmark: 16 round trips in {:?}",
        started.elapsed()
    );
    assert_eq!(front.gateway.connection_count(), (1, 1, 0));
    front.gateway.drain();
    read_until(&mut ws, &mut got, |f| f["code"] == "SERVER_SHUTDOWN").await;
    let next = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap();
    assert!(
        matches!(next, Some(Ok(Message::Close(Some(ref f)))) if u16::from(f.code) == 1001),
        "{next:?}"
    );
    assert_eq!(front.gateway.connection_count(), (0, 0, 0));
}

/// Exercise production defaults: no group override, no Node listener, real sockets.
#[tokio::test]
async fn production_defaults_serve_both_sockets_and_keep_protocol_refusals() {
    let mut stub = baseline_stub();
    stub.api_tokens = vec![("octi_tok", "u9")];
    let front = configured_front(None, stub, 2048).await;
    let mut ws = connect(front.addr, "/gateway").await;
    let mut got = vec![];
    for (frame, code) in [
        ("{", "INVALID_MESSAGE"),
        (
            r#"{"type":"subscribe","resources":["chat:inbox"]}"#,
            "AUTH_REQUIRED",
        ),
    ] {
        ws.send(Message::Text(frame.into())).await.unwrap();
        read_until(&mut ws, &mut got, |f| f["type"] == "error").await;
        assert_eq!(got.last().unwrap()["code"], code);
    }
    ws.send(Message::Text(json!({"type": "auth", "method": "session_token", "credentials": {"token": "<redacted>"}, "clientType": "webchat"}).to_string().into())).await.unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "auth_ok").await;
    ws.send(Message::Text(r#"{"type":"ping"}"#.into()))
        .await
        .unwrap();
    read_until(&mut ws, &mut got, |f| f["type"] == "pong").await;
    assert_eq!(front.gateway.connection_count(), (1, 1, 0));
    close_like(&mut ws, 1000, &mut got).await;

    let mut bridge = connect(front.addr, "/ws/browser-bridge?token=octi_tok").await;
    read_until(&mut bridge, &mut vec![], |f| f["type"] == "ready").await;
    bridge.close(None).await.unwrap();
    let mut missing = connect(front.addr, "/ws/browser-bridge").await;
    let refusal = tokio::time::timeout(Duration::from_secs(5), missing.next())
        .await
        .unwrap();
    assert!(
        matches!(refusal, Some(Ok(Message::Close(Some(ref f))))
            if u16::from(f.code) == 4001 && f.reason == "Missing authentication token"),
        "{refusal:?}"
    );
    // Ordinary HTTP receives the same native refusal on both socket paths.
    for path in ["/gateway", "/ws/browser-bridge"] {
        let response = reqwest::get(format!("http://{}{path}", front.addr))
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{path}");
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"Not found"})
        );
    }
}

#[test]
fn cutover_registry_advertises_sockets_and_native_writes() {
    let table = octipus_api::native_route_table();
    let registry = octipus_api::native_registry(&table);
    for group in octipus_api::gateway::CUTOVER_GROUPS {
        assert!(
            registry["groups"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g == group),
            "missing cutover group {group}"
        );
    }
    let routes: std::collections::BTreeSet<_> = table.iter().map(|r| (r.method, r.path)).collect();
    assert_eq!(routes.len(), table.len(), "duplicate method/path");
    for path in [
        "/gateway",
        "/ws/browser-bridge",
        "/voice",
        "/voice/media/{provider}",
    ] {
        let socket = table
            .iter()
            .find(|r| r.method == "GET" && r.path == path)
            .unwrap();
        assert_eq!(socket.group, Some("ws"), "{path}");
    }
    assert!(
        routes.contains(&("POST", "/api/artifacts/{id}/agent-refresh/run")),
        "missing native artifact agent refresh"
    );
    // Lease writes are native (3bee88d1): `file.leases` reaches this
    // process's gateway subscribers.
    for method in ["POST", "DELETE"] {
        assert!(routes.contains(&(method, "/api/spaces/{id}/file-leases")));
    }
}
