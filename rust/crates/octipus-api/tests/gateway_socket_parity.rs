//! Socket layer parity: one scripted run of connections (pre-auth frames,
//! session auth and its refusals, the 5 s auth timeout, the pre-auth and
//! per-user budgets, an account change while signing in, rate limits with
//! the `chat.send` echo, pattern and resource subscriptions, the
//! `permission.pending` snapshot with held events, `voice.speak` delivery,
//! streamed-text coalescing, user closes, client closes) runs through Node's
//! `GatewayHub` + `ConnectionManager` (`tests/gateway_socket_peer.ts`) and
//! through `octipus_api::gateway::Gateway` over `octipus_agent::hub::Hub`.
//! Every connection's frames, closes, the `audit` events and the connection
//! counts must be equal after normalizing ids and times.
//! `gateway_socket_fixture.json` is Node's answer, recorded with
//! `RECORD_GATEWAY_SOCKET_FIXTURE=1`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
mod gateway_common;

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{node_command, repo_root};
use gateway_common::Stub;
use octipus_agent::hub::{Hub, NewEvent};
use octipus_api::gateway::{Gateway, GatewayConfig, Outbound, UserChanges};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::sync::oneshot;

const START: i64 = 1_700_000_000_000;
const S1: &str = "123e4567-e89b-12d3-a456-426614174000";

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/gateway_socket_fixture.json")
}

fn open(conn: &str, ip: &str) -> Value {
    json!({"op": "open", "conn": conn, "ip": ip})
}
fn msg(conn: &str, frame: Value) -> Value {
    json!({"op": "msg", "conn": conn, "frame": frame})
}
fn raw(conn: &str, raw: &str) -> Value {
    json!({"op": "msg", "conn": conn, "raw": raw})
}
fn auth(conn: &str, token: &str) -> Value {
    msg(
        conn,
        json!({"type": "auth", "method": "session_token", "credentials": {"token": token}, "clientType": "webchat", "clientVersion": "1.0.0"}),
    )
}
fn publish(kind: &str, user: &str, payload: Value) -> Value {
    json!({"op": "publish", "event": {"type": kind, "source": "test", "userId": user, "sessionId": S1, "payload": payload}})
}

fn ops() -> Vec<Value> {
    let mut ops = vec![
        // Pre-auth frames and refused sign-ins.
        open("a", "1.1.1.1"),
        msg(
            "a",
            json!({"type": "chat.send", "sessionId": S1, "content": "x"}),
        ),
        raw("a", "{not json"),
        msg(
            "a",
            json!({"type": "auth", "method": "nope", "credentials": {}, "clientType": "webchat"}),
        ),
        auth("a", "tok-bad"),
        open("b", "1.1.1.1"),
        msg(
            "b",
            json!({"type": "auth", "method": "session_token", "credentials": {}, "clientType": "tui"}),
        ),
        json!({"op": "open", "conn": "d", "ip": "1.1.1.2", "workspace": "bad"}),
        auth("d", "tok-user"),
        json!({"op": "open", "conn": "e", "ip": "1.1.1.2", "viewerOnly": true}),
        auth("e", "tok-user"),
        // Auth timeout.
        open("f", "1.1.1.3"),
        json!({"op": "advance", "ms": 4999}),
        json!({"op": "advance", "ms": 1}),
        // A signed-in admin: ping, patterns.
        open("c", "1.1.1.4"),
        auth("c", "tok-admin"),
        msg("c", json!({"type": "subscribe", "patterns": ["*"]})),
        msg("c", json!({"type": "ping"})),
        msg("c", json!({"type": "command", "name": "help"})),
        msg(
            "c",
            json!({"type": "auth", "method": "session_token", "credentials": {"token": "tok-admin"}, "clientType": "webchat"}),
        ),
        raw(
            "c",
            r#"{"type":"chat.send","sessionId":"x","turnId":"t1","content":""}"#,
        ),
        raw("c", r#"{"type":"chat.send","sessionId":"#),
        // Per-user budget (2) and an account change while signing in.
        open("g1", "2.2.2.2"),
        auth("g1", "tok-user"),
        json!({"op": "open", "conn": "g2", "ip": "2.2.2.2", "workspace": "  team  "}),
        auth("g2", "tok-user"),
        open("g3", "2.2.2.2"),
        auth("g3", "tok-user"),
        open("h", "2.2.2.3"),
        auth("h", "tok-change"),
    ];
    // Rate limits: room.typing 20/min, chat.send 30/min with its echo.
    for _ in 0..21 {
        ops.push(msg("c", json!({"type": "room.typing", "roomId": S1})));
    }
    for i in 0..31 {
        ops.push(msg("c", json!({"type": "chat.send", "sessionId": S1, "content": "x", "turnId": format!("t{i}")})));
    }
    ops.push(json!({"op": "advance", "ms": 60_000}));
    ops.push(msg("c", json!({"type": "room.typing", "roomId": S1})));
    ops.extend([
        // Patterns decide what an event reaches; never another user's.
        msg("c", json!({"type": "unsubscribe", "patterns": ["*"]})),
        publish("chat.response", "u1", json!({"n": 1})),
        msg("c", json!({"type": "subscribe", "patterns": ["chat.*"]})),
        publish("chat.response", "u1", json!({"n": 2})),
        publish("agent.event", "u1", json!({"n": 3})),
        publish("chat.response", "u2", json!({"n": 4})),
        // Resources.
        msg("c", json!({"type": "subscribe", "resources": ["chat:inbox", "artifact:abc", "room:x", "chat:other"]})),
        json!({"op": "resource", "resource": "chat:inbox", "message": {"type": "room.catchup", "roomId": "r", "messages": [], "hasMore": false}}),
        msg("c", json!({"type": "unsubscribe", "resources": ["chat:inbox"]})),
        json!({"op": "resource", "resource": "chat:inbox", "message": {"type": "x"}}),
        // The pending snapshot, held events, a failed read.
        json!({"op": "snapshot", "mode": "ok", "requests": [{"requestId": "r1", "toolId": "t", "action": "a", "toolName": "n", "args": {}}], "approvals": []}),
        msg("g1", json!({"type": "subscribe", "patterns": ["permission.*"]})),
        msg("g1", json!({"type": "subscribe", "resources": ["chat:inbox"]})),
        json!({"op": "snapshot", "mode": "hold", "requests": [{"requestId": "r1", "toolId": "t", "action": "a", "toolName": "n", "args": {}}], "approvals": [{"requestId": "q1", "sessionId": S1, "summary": "s", "question": "q"}]}),
        msg("g2", json!({"type": "subscribe", "patterns": ["*"]})),
        publish("permission.request", "u2", json!({"requestId": "r1"})),
        publish("permission.request", "u2", json!({"requestId": "r2"})),
        publish("agent.approval_required", "u2", json!({"requestId": "q1"})),
        publish("permission.resolved", "u2", json!({"requestId": "r0"})),
        publish("chat.response", "u2", json!({"n": 6})),
        msg("g2", json!({"type": "subscribe", "patterns": ["*"]})),
        json!({"op": "release"}),
        json!({"op": "snapshot", "mode": "fail"}),
        msg("g2", json!({"type": "subscribe", "patterns": ["chat.*"]})),
        // voice.speak reaches the connection holding the session in voice mode.
        json!({"op": "voice", "conn": "g1", "sessionId": S1}),
        msg("g1", json!({"type": "subscribe", "patterns": ["*"]})),
        json!({"op": "snapshot", "mode": "ok"}),
        publish("voice.speak", "u2", json!({"text": "hi"})),
        // Streamed text: merged, flushed by the next event or the timer.
        publish("chat.delta", "u2", json!({"agentId": "ag", "delta": "Hel", "iteration": 1})),
        publish("chat.delta", "u2", json!({"agentId": "ag", "delta": "lo", "iteration": 1})),
        publish("chat.response", "u2", json!({"n": 7})),
        publish("chat.delta", "u2", json!({"agentId": "ag", "delta": "late", "iteration": 1})),
        json!({"op": "advance", "ms": 40}),
        publish("chat.delta", "u2", json!({"agentId": "ag", "delta": "x", "iteration": 2})),
        json!({"op": "flush"}),
        // Closes.
        json!({"op": "closeUser", "user": "u2", "code": 4004, "reason": "Account changed"}),
        json!({"op": "close", "conn": "c", "code": 1000, "reason": ""}),
        json!({"op": "count"}),
    ]);
    // Pre-auth budget per address: 20, then refused; they time out.
    for i in 0..21 {
        ops.push(open(&format!("p{i}"), "9.9.9.9"));
    }
    ops.push(json!({"op": "advance", "ms": 5000}));
    ops.push(open("p21", "9.9.9.9"));
    ops.push(json!({"op": "count"}));
    ops
}

/// Ids, times and the zone out; frames keep their content.
fn normalize(v: &Value, ids: &HashMap<String, String>) -> Value {
    match v {
        Value::String(s) => ids
            .get(s)
            .map_or_else(|| v.clone(), |n| json!(format!("<conn:{n}>"))),
        Value::Array(a) => Value::Array(a.iter().map(|x| normalize(x, ids)).collect()),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, x) in m {
                let x = match k.as_str() {
                    "serverTime" => json!("<time>"),
                    "serverTimezone" => json!("<tz>"),
                    _ => normalize(x, ids),
                };
                out.insert(k.clone(), x);
            }
            if out.get("type") == Some(&json!("event"))
                && let Some(Value::Object(e)) = out.get_mut("event")
            {
                e.insert("id".into(), json!("<id>"));
                e.insert("timestamp".into(), json!("<ts>"));
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

fn normalized(run: &Value) -> Vec<Value> {
    let ids: HashMap<String, String> = run["ids"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, id)| (id.as_str().unwrap().to_owned(), name.clone()))
        .collect();
    run["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| normalize(r, &ids))
        .collect()
}

#[derive(Default)]
struct SnapshotState {
    mode: String,
    value: Value,
    held: Option<oneshot::Sender<()>>,
}

async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

async fn run_rust(ops: &[Value]) -> Value {
    let clock = Arc::new(AtomicI64::new(START));
    let changes = Arc::new(UserChanges::default());
    let hub = Hub::new(500);
    let c2 = Arc::clone(&clock);
    let config = GatewayConfig {
        max_frame_bytes: None,
        clock: Arc::new(move || c2.load(Ordering::SeqCst)),
        ..GatewayConfig::default()
    };
    let gw = Gateway::with_changes(
        Arc::clone(&hub),
        Arc::new(Stub::new(Arc::clone(&changes))),
        config,
        Arc::clone(&changes),
    );
    let audit = Arc::new(Mutex::new(Vec::<Value>::new()));
    let a2 = Arc::clone(&audit);
    hub.bus().subscribe(
        "audit",
        Arc::new(move |e| a2.lock().unwrap().push(e.event.payload.clone())),
    );
    let snap = Arc::new(Mutex::new(SnapshotState::default()));
    let mut snapshot_on = false;
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    let mut socks: Vec<(String, UnboundedReceiver<Outbound>)> = vec![];
    let mut results = vec![];
    for op in ops {
        audit.lock().unwrap().clear();
        let mut opened = None;
        let conn = op["conn"].as_str().unwrap_or_default();
        let id = ids.get(conn).cloned().unwrap_or_default();
        match op["op"].as_str().unwrap() {
            "open" => {
                let (tx, rx) = unbounded_channel();
                let got = gw.open(
                    tx,
                    op["ip"].as_str().unwrap(),
                    op["workspace"].as_str().map(str::to_owned),
                    op["viewerOnly"] == true,
                );
                socks.retain(|(n, _)| n != conn);
                socks.push((conn.to_owned(), rx));
                opened = Some(match got {
                    Some(id) => {
                        ids.insert(conn.to_owned(), id);
                        json!(conn)
                    }
                    None => Value::Null,
                });
            }
            "msg" => {
                let text = op["raw"]
                    .as_str()
                    .map_or_else(|| op["frame"].to_string(), str::to_owned);
                gw.handle_message(&id, &text).await;
            }
            "close" => gw.handle_close(
                &id,
                op["code"].as_u64().map(|c| u16::try_from(c).unwrap()),
                op["reason"].as_str(),
            ),
            "advance" => {
                let ms = op["ms"].as_i64().unwrap();
                clock.fetch_add(ms, Ordering::SeqCst);
                tokio::time::advance(Duration::from_millis(u64::try_from(ms).unwrap())).await;
            }
            "publish" => {
                let e = &op["event"];
                hub.publish_event(NewEvent::new(
                    e["type"].as_str().unwrap(),
                    e["source"].as_str().unwrap(),
                    e["userId"].as_str(),
                    e["sessionId"].as_str(),
                    e["payload"].clone(),
                ));
            }
            "flush" => hub.flush_deltas(),
            "voice" => {
                gw.with_context(&id, |c| {
                    c.voice_session_id = op["sessionId"].as_str().map(str::to_owned);
                });
            }
            "resource" => gw.publish_to_resource(op["resource"].as_str().unwrap(), &op["message"]),
            "closeUser" => {
                gw.close_user_connections(
                    op["user"].as_str().unwrap(),
                    u16::try_from(op["code"].as_u64().unwrap()).unwrap(),
                    op["reason"].as_str().unwrap(),
                );
            }
            "snapshot" => {
                if !snapshot_on {
                    snapshot_on = true;
                    let s = Arc::clone(&snap);
                    gw.set_pending_snapshot_provider(Arc::new(move |_user| {
                        let s = Arc::clone(&s);
                        Box::pin(async move {
                            let (mode, value) = {
                                let g = s.lock().unwrap();
                                (g.mode.clone(), g.value.clone())
                            };
                            match mode.as_str() {
                                "fail" => return Err("boom".to_owned()),
                                "hold" => {
                                    let (tx, rx) = oneshot::channel();
                                    s.lock().unwrap().held = Some(tx);
                                    let _ = rx.await;
                                }
                                _ => {}
                            }
                            Ok(value)
                        })
                    }));
                }
                let mut g = snap.lock().unwrap();
                op["mode"].as_str().unwrap().clone_into(&mut g.mode);
                g.value = json!({
                    "requests": op.get("requests").cloned().unwrap_or(json!([])),
                    "approvals": op.get("approvals").cloned().unwrap_or(json!([])),
                });
            }
            "release" => {
                if let Some(tx) = snap.lock().unwrap().held.take() {
                    let _ = tx.send(());
                }
            }
            "mark" => changes.mark_user_changed(op["user"].as_str().unwrap()),
            "count" | "list" => {}
            other => panic!("unknown op {other}"),
        }
        let mut frames = Map::new();
        let mut closes = Map::new();
        // Deliver what was sent; a close runs the transport's close callback.
        loop {
            settle().await;
            let mut more = false;
            for (name, rx) in &mut socks {
                while let Ok(out) = rx.try_recv() {
                    more = true;
                    match out {
                        Outbound::Text(t) => frames
                            .entry(name.clone())
                            .or_insert_with(|| json!([]))
                            .as_array_mut()
                            .unwrap()
                            .push(serde_json::from_str(&t).unwrap()),
                        Outbound::Close(code, reason) => {
                            closes.insert(name.clone(), json!([code, reason]));
                            if let Some(id) = ids.get(name.as_str()) {
                                gw.handle_close(id, Some(code), Some(&reason));
                            }
                        }
                    }
                }
            }
            if !more {
                break;
            }
        }
        let (total, active, pre) = gw.connection_count();
        let mut r = Map::new();
        if let Some(o) = opened {
            r.insert("opened".into(), o);
        }
        r.insert("frames".into(), Value::Object(frames));
        r.insert("closes".into(), Value::Object(closes));
        r.insert("audit".into(), Value::Array(audit.lock().unwrap().clone()));
        r.insert("count".into(), json!([total, active, pre]));
        if op["op"] == "list" {
            let ids: Vec<String> = gw
                .active_connections()
                .into_iter()
                .map(|c| c.connection_id)
                .collect();
            r.insert("active".into(), json!(ids));
        }
        results.push(Value::Object(r));
    }
    json!({ "results": results, "ids": ids })
}

fn node(ops: &[Value]) -> Value {
    let mut child = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-api/tests/gateway_socket_peer.ts"),
    )
    .env("GATEWAY_MAX_CONNECTIONS_PER_USER", "2")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(Value::Array(ops.to_vec()).to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "gateway socket peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("gateway_socket_fixture.json (record with RECORD_GATEWAY_SOCKET_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_ops_equal(got: &[Value], want: &[Value], ops: &[Value], what: &str) {
    assert_eq!(got.len(), ops.len(), "{what} and ops out of step");
    assert_eq!(want.len(), ops.len(), "{what} and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(got[i], want[i], "op {i} differs from {what}: {op}");
    }
}

#[tokio::test(start_paused = true)]
async fn rust_matches_node() {
    let ops = ops();
    let from_node = normalized(&node(&ops));
    let from_rust = normalized(&run_rust(&ops).await);
    assert_ops_equal(&from_rust, &from_node, &ops, "Node");
    if std::env::var_os("RECORD_GATEWAY_SOCKET_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[tokio::test(start_paused = true)]
async fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    assert_ops_equal(
        &normalized(&run_rust(&ops).await),
        &recorded(),
        &ops,
        "the fixture",
    );
}

/// `getActiveConnections` (`GET /api/gateway/connections`) lists in open
/// order, not sign-in order, and a closed connection leaves no gap.
fn order_ops() -> Vec<Value> {
    vec![
        open("x1", "3.3.3.1"),
        open("x2", "3.3.3.2"),
        open("x3", "3.3.3.3"),
        open("x4", "3.3.3.4"),
        auth("x4", "tok-admin"),
        auth("x2", "tok-user"),
        auth("x1", "tok-admin"),
        auth("x3", "tok-user"),
        json!({"op": "list"}),
        json!({"op": "close", "conn": "x2", "code": 1000, "reason": ""}),
        open("x5", "3.3.3.5"),
        auth("x5", "tok-user"),
        json!({"op": "list"}),
    ]
}

fn listed(results: &[Value]) -> Vec<Value> {
    results
        .iter()
        .filter_map(|r| r.get("active").cloned())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn connection_list_keeps_open_order_like_node() {
    let ops = order_ops();
    let from_rust = normalized(&run_rust(&ops).await);
    assert_eq!(
        listed(&from_rust),
        [
            json!(["<conn:x1>", "<conn:x2>", "<conn:x3>", "<conn:x4>"]),
            json!(["<conn:x1>", "<conn:x3>", "<conn:x4>", "<conn:x5>"]),
        ]
    );
    assert_ops_equal(&from_rust, &normalized(&node(&ops)), &ops, "Node");
}

/// Pending and rejected sockets never enter the active list, and closing a
/// user frees its budget without removing another user's connections.
#[tokio::test(start_paused = true)]
async fn connection_list_excludes_pending_refused_and_closed_sockets_like_node() {
    let ops = vec![
        json!({"op": "list"}),
        open("pending", "4.4.4.1"),
        open("bad", "4.4.4.2"),
        auth("bad", "tok-bad"),
        json!({"op": "list"}),
        open("admin", "4.4.4.3"),
        auth("admin", "tok-admin"),
        open("first", "4.4.4.4"),
        auth("first", "tok-user"),
        open("second", "4.4.4.5"),
        auth("second", "tok-user"),
        // Two authenticated sockets fill this user's budget exactly.
        open("excess", "4.4.4.6"),
        auth("excess", "tok-user"),
        json!({"op": "list"}),
        json!({"op": "advance", "ms": 4999}),
        json!({"op": "list"}),
        json!({"op": "advance", "ms": 1}),
        json!({"op": "list"}),
        json!({"op": "closeUser", "user": "u2", "code": 4004, "reason": "Account changed"}),
        json!({"op": "list"}),
        // Closing the user releases the budget; surviving sockets keep order.
        open("replacement", "4.4.4.7"),
        auth("replacement", "tok-user"),
        json!({"op": "list"}),
        json!({"op": "closeUser", "user": "u1", "code": 4004, "reason": "Account changed"}),
        json!({"op": "list"}),
        json!({"op": "close", "conn": "replacement", "code": 1000, "reason": ""}),
        json!({"op": "list"}),
    ];
    let from_rust = normalized(&run_rust(&ops).await);
    let full = json!(["<conn:admin>", "<conn:first>", "<conn:second>"]);
    assert_eq!(
        listed(&from_rust),
        [
            json!([]),
            json!([]),
            full.clone(),
            full.clone(),
            full,
            json!(["<conn:admin>"]),
            json!(["<conn:admin>", "<conn:replacement>"]),
            json!(["<conn:replacement>"]),
            json!([]),
        ]
    );
    assert_ops_equal(&from_rust, &normalized(&node(&ops)), &ops, "Node");
}

/// The fixture shows the cases it claims to.
#[test]
fn fixture_shows_each_refusal_and_limit() {
    let text = std::fs::read_to_string(fixture()).unwrap();
    for needle in [
        "First message must be auth",
        "Invalid JSON",
        "Invalid or expired session",
        "Missing token",
        "Unknown workspace",
        "Only artifact viewers sign in on the artifact host",
        "Authentication timeout (5s)",
        "Too many connections",
        "Account changed",
        "Rate limited. Retry after 60s",
        "Not allowed to subscribe to artifact:abc",
        "permission.pending",
        "PENDING_SNAPSHOT_FAILED",
        "voice.speak",
        "pre_auth_budget",
        "NO_HANDLER",
    ] {
        assert!(text.contains(needle), "{needle}");
    }
}
