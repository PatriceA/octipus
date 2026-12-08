//! Gateway event bus parity: one scripted sequence of subscriptions,
//! publishes (replay buffer, recorded `swarm.*` buffer, session cap, idle
//! eviction, oversized payloads, unrecorded types), replay reads and
//! `chat.delta` coalescing runs through Node (tests/gateway-bus-peer.ts,
//! `src/core/gateway/event-bus.ts`, `delta-coalescer.ts`) and through
//! `octipus_agent::hub`; every answer must be equal.
//! `fixtures/gateway-bus.json` is Node's answer, recorded with
//! `RECORD_GATEWAY_BUS_FIXTURE=1`; it keeps the check alive once src/ is gone.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use common::{node_command, repo_root};
use octipus_agent::hub::{DeltaCoalescer, EventBus, GatewayEvent, NewEvent, REPLAY_IDLE_TTL_MS};
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gateway-bus.json")
}

fn event(id: &str, kind: &str, session: Option<&str>, payload: Value) -> Value {
    let mut e = json!({"id": id, "type": kind, "source": "test", "userId": "u1", "payload": payload, "timestamp": 1});
    if let Some(s) = session {
        e["sessionId"] = json!(s);
    }
    e
}

fn publish(now: i64, e: Value) -> Value {
    json!({"fn": "publish", "now": now, "event": e})
}

fn delta(user: &str, session: &str, agent: &str, text: &str, iteration: u64) -> Value {
    json!({"fn": "delta", "event": {"type": "chat.delta", "source": format!("agent:{agent}"), "userId": user,
        "sessionId": session, "payload": {"agentId": agent, "delta": text, "iteration": iteration}}})
}

fn ops() -> Vec<Value> {
    let mut ops = vec![
        json!({"fn": "subscribe", "name": "all", "pattern": "*"}),
        json!({"fn": "subscribe", "name": "swarm", "pattern": "swarm.*"}),
        json!({"fn": "subscribe", "name": "exact", "pattern": "chat.response"}),
        json!({"fn": "subscribe", "name": "swarm2", "pattern": "swarm.*"}),
        publish(
            1_000,
            event("e1", "agent.event", Some("s1"), json!({"a": 1})),
        ),
        publish(
            1_001,
            event(
                "e2",
                "swarm.node_spawned",
                Some("s1"),
                json!({"nodeId": "n"}),
            ),
        ),
        publish(
            1_002,
            event("e3", "chat.delta", Some("s1"), json!({"delta": "x"})),
        ),
        publish(
            1_003,
            event("e4", "voice.speak", Some("s1"), json!({"text": "x"})),
        ),
        publish(
            1_004,
            event("e5", "chat.response", Some("s1"), json!({"response": {}})),
        ),
        publish(1_005, event("e6", "notification.new", None, json!({}))),
        publish(1_006, event("e7", "swarmy.x", Some("s1"), json!({}))),
        json!({"fn": "replaySince", "sessionId": "s1"}),
        json!({"fn": "replaySince", "sessionId": "s1", "after": "e2"}),
        json!({"fn": "replaySince", "sessionId": "s1", "after": "e7"}),
        json!({"fn": "replaySince", "sessionId": "s1", "after": "e3"}),
        json!({"fn": "replaySince", "sessionId": "s1", "after": ""}),
        json!({"fn": "replaySince", "sessionId": "nope", "after": "e1"}),
        json!({"fn": "getReplay", "sessionId": "s1", "after": "missing"}),
        json!({"fn": "getReplay", "sessionId": "s1", "after": "e5"}),
        json!({"fn": "byPattern", "pattern": "swarm.*", "sessionId": "s1"}),
        json!({"fn": "byPattern", "pattern": "swarm.*", "sessionId": "s1", "after": "e2"}),
        json!({"fn": "byPattern", "pattern": "chat.*", "sessionId": "s1"}),
        json!({"fn": "stats"}),
        json!({"fn": "unsubscribe", "name": "swarm"}),
        json!({"fn": "unsubscribe", "name": "exact"}),
        publish(
            1_010,
            event("e8", "swarm.node_completed", Some("s1"), json!({})),
        ),
        json!({"fn": "stats"}),
        // An oversized payload empties the session's buffers and is not kept.
        publish(
            1_020,
            event(
                "big",
                "swarm.x",
                Some("s1"),
                json!({"blob": "z".repeat(64_001)}),
            ),
        ),
        json!({"fn": "replaySince", "sessionId": "s1", "after": "e8"}),
        json!({"fn": "byPattern", "pattern": "swarm.*", "sessionId": "s1"}),
        publish(
            1_021,
            event(
                "e9",
                "swarm.y",
                Some("s1"),
                json!({"k": "z".repeat(63_990)}),
            ),
        ),
        json!({"fn": "replaySince", "sessionId": "s1"}),
        // Session cap: the least recently published-to session goes first.
        json!({"fn": "setMax", "n": 2}),
        publish(2_000, event("s2a", "agent.event", Some("s2"), json!({}))),
        publish(2_001, event("s1b", "swarm.z", Some("s1"), json!({}))),
        publish(2_002, event("s3a", "agent.event", Some("s3"), json!({}))),
        json!({"fn": "replaySince", "sessionId": "s2"}),
        json!({"fn": "replaySince", "sessionId": "s1"}),
        json!({"fn": "byPattern", "pattern": "swarm.*", "sessionId": "s1"}),
        json!({"fn": "stats"}),
        json!({"fn": "setMax", "n": 0}),
        publish(2_003, event("s4a", "agent.event", Some("s4"), json!({}))),
        json!({"fn": "stats"}),
        json!({"fn": "setMax", "n": 500}),
        publish(2_004, event("s5a", "agent.event", Some("s5"), json!({}))),
        // Idle eviction: sessions untouched for longer than the TTL go.
        publish(
            2_005 + REPLAY_IDLE_TTL_MS,
            event("s5b", "agent.event", Some("s5"), json!({})),
        ),
        json!({"fn": "replaySince", "sessionId": "s4"}),
        json!({"fn": "replaySince", "sessionId": "s5"}),
        json!({"fn": "stats"}),
        publish(
            2_006 + 2 * REPLAY_IDLE_TTL_MS,
            event("s6a", "agent.event", Some("s6"), json!({})),
        ),
        json!({"fn": "stats"}),
        json!({"fn": "clear", "sessionId": "s6"}),
        json!({"fn": "replaySince", "sessionId": "s6", "after": "s6a"}),
    ];
    // The per-session ring keeps the last 200.
    for i in 0..205 {
        ops.push(publish(
            10_000_000 + i,
            event(
                &format!("r{i}"),
                "agent.event",
                Some("ring"),
                json!({"i": i}),
            ),
        ));
    }
    ops.push(json!({"fn": "replaySince", "sessionId": "ring", "after": "r4"}));
    ops.push(json!({"fn": "replaySince", "sessionId": "ring", "after": "r5"}));
    // Coalescing.
    ops.extend([
        delta("u1", "s1", "a1", "Hel", 1),
        delta("u1", "s1", "a1", "lo", 1),
        delta("u1", "s1", "a2", "other", 1),
        delta("u2", "s1", "a1", "theirs", 1),
        delta("u1", "s1", "a1", " next", 2),
        delta("u1", "s1", "a1", "0123456789012345", 2),
        json!({"fn": "delta", "event": {"type": "chat.delta", "source": "x", "userId": "u1", "sessionId": "s1", "payload": {"agentId": "a1"}}}),
        json!({"fn": "delta", "event": {"type": "chat.delta", "source": "x", "userId": "u1", "payload": {"delta": "no session"}}}),
        delta("u1", "s9", "a1", "😀😀😀😀😀😀😀😀😀", 1),
        delta("u1", "s9", "a1", "😀", 1),
        json!({"fn": "flushUser", "userId": "u3"}),
        json!({"fn": "flushUser", "userId": "u1"}),
        json!({"fn": "flushAll"}),
        json!({"fn": "delta", "event": {"type": "chat.delta", "source": "x", "userId": "u1", "sessionId": "s1", "payload": {"agentId": "a1", "delta": "it", "iteration": "1"}}}),
        delta("u1", "s1", "a1", "!", 0),
        json!({"fn": "flushAll"}),
    ]);
    ops
}

fn ids(events: &[GatewayEvent]) -> Value {
    json!(events.iter().map(|e| e.id.clone()).collect::<Vec<_>>())
}

fn gateway_event(v: &Value) -> GatewayEvent {
    GatewayEvent {
        event: new_event(v),
        id: v["id"].as_str().unwrap().to_owned(),
        timestamp: v["timestamp"].as_i64().unwrap(),
    }
}

fn new_event(v: &Value) -> NewEvent {
    NewEvent {
        kind: v["type"].as_str().unwrap().to_owned(),
        source: v["source"].as_str().unwrap().to_owned(),
        user_id: v.get("userId").and_then(Value::as_str).map(str::to_owned),
        session_id: v
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        payload: v["payload"].clone(),
    }
}

fn run_rust(ops: &[Value]) -> Vec<Value> {
    let bus = EventBus::new(500);
    let delivered: Arc<Mutex<Vec<Value>>> = Arc::default();
    let mut tokens = HashMap::new();
    let mut coalescer = DeltaCoalescer::new(20);
    let emitted = |events: Vec<NewEvent>| json!({"emitted": events});
    let mut out = Vec::new();
    let mut now = 0;
    for op in ops {
        now = op.get("now").and_then(Value::as_i64).unwrap_or(now);
        let s = |k: &str| {
            op.get(k)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let after = op.get("after").and_then(Value::as_str);
        delivered.lock().unwrap().clear();
        out.push(match s("fn").as_str() {
            "setMax" => {
                bus.set_max_sessions(usize::try_from(op["n"].as_u64().unwrap()).unwrap());
                json!({})
            }
            "subscribe" => {
                let (name, sink) = (s("name"), Arc::clone(&delivered));
                let handler = move |e: &GatewayEvent| sink.lock().unwrap().push(json!([name, e.id]));
                tokens.insert(s("name"), bus.subscribe(&s("pattern"), Arc::new(handler)));
                json!({})
            }
            "unsubscribe" => {
                bus.unsubscribe(tokens[&s("name")]);
                json!({})
            }
            "publish" => {
                bus.publish_at(&gateway_event(&op["event"]), now);
                json!({"delivered": delivered.lock().unwrap().clone()})
            }
            "replaySince" => {
                let r = bus.replay_since(&s("sessionId"), after);
                json!({"events": ids(&r.events), "gap": r.gap})
            }
            "getReplay" => json!({"events": ids(&bus.get_replay(&s("sessionId"), after))}),
            "byPattern" => json!({"events": ids(&bus.get_replay_by_pattern(&s("pattern"), &s("sessionId"), after))}),
            "clear" => {
                bus.clear_replay(&s("sessionId"));
                json!({})
            }
            "stats" => serde_json::to_value(bus.stats()).unwrap(),
            "delta" => emitted(coalescer.push(new_event(&op["event"])).0),
            "flushUser" => emitted(coalescer.flush_user(&s("userId"))),
            "flushAll" => emitted(coalescer.flush_all()),
            other => panic!("unknown op {other}"),
        });
    }
    out
}

fn node(ops: &[Value]) -> Vec<Value> {
    let mut child = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-agent/tests/gateway-bus-peer.ts"),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let input = Value::Array(ops.to_vec()).to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "gateway bus peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/gateway-bus.json (record with RECORD_GATEWAY_BUS_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_ops_equal(got: &[Value], want: &[Value], ops: &[Value], what: &str) {
    assert_eq!(got.len(), ops.len(), "{what} and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        let mut shown = op.to_string();
        shown.truncate(300);
        assert_eq!(got[i], want[i], "op {i} differs from {what}: {shown}");
    }
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[test]
fn rust_matches_node() {
    let ops = ops();
    let from_node = node(&ops);
    assert_ops_equal(&run_rust(&ops), &from_node, &ops, "Node");
    if std::env::var_os("RECORD_GATEWAY_BUS_FIXTURE").is_some() {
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
#[test]
fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    assert_ops_equal(&run_rust(&ops), &recorded(), &ops, "the fixture");
}

/// The fixture shows the gap, eviction and merge cases it claims to.
#[test]
fn fixture_is_not_degenerate() {
    let text = Value::Array(recorded()).to_string();
    for needle in [
        r#""gap":true"#,
        r#""delivered":[["all","e2"],["swarm","e2"],["swarm2","e2"]]"#,
        r#""delta":"Hello""#,
        r#""replayBufferSessions":2"#,
        r#""replayBufferSessions":1"#,
        r#""events":["r5","#,
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}
