//! Collected-result formatting, the ledger fold and child requests to the
//! user: the same input runs through Node (tests/swarm-collect-peer.ts) and
//! through this crate and must give the same answers.
//!
//! - `formatCollectedResults` / `formatChildResult` with the attempt trail
//!   (`formatAttemptHistory`), waiting children and their request blocks;
//! - `replayEvents` + `computeReconciliation`;
//! - scripted `DetachedChildManager` runs: a child's approval or question
//!   ends a `collect_children` wait, reaches a busy parent as one notice,
//!   is withdrawn when resolved, and leaves an auto-collect alone.
//!
//! `fixtures/swarm-collect.json` is Node's answer, recorded with
//! `RECORD_SWARM_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! The live comparison needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::{node_command, repo_root};
use octipus_agent::swarm::{
    AppliedRoutePolicy, ChildKind, ChildRequestOpened, ChildResult, ChildStatus, ChildUserRequest,
    DetachedChildren, LedgerEvent, LedgerRow, PendingInfo, RequestHooks, SwarmConfig, SwarmNode,
    UserRequestKind, child_result_from_json, compute_reconciliation, format_child_result,
    format_collected_results, replay_events,
};
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::oneshot;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swarm-collect.json")
}

fn result(node_id: &str, status: &str, notes: Option<&str>) -> Value {
    let mut v = json!({
        "nodeId": node_id, "kind": "subagent", "status": status, "output": null,
        "usedTokens": 0, "durationMs": 12, "spawnedChildren": [],
    });
    if let Some(n) = notes {
        v["notes"] = json!(n);
    }
    v
}

fn with(mut v: Value, key: &str, value: Value) -> Value {
    v[key] = value;
    v
}

const PAUSED: &str =
    "collect_children paused: a child is waiting on the user; this one is still running.";
const INTERRUPTED: &str = "collect_children interrupted by new guidance; child is still running. Review guidance and decide whether to steer_child or handle it after collection.";

fn format_cases() -> Vec<Value> {
    let approval = json!({"id": "r1", "kind": "approval", "summary": "shell__run: ls -la"});
    let question =
        json!({"id": "q<2>&\"'", "kind": "question", "summary": "Use \"main\" or <dev> & 'x'?"});
    let attempts = json!([
        {"executionId": "e1", "sequence": 1, "dispatchId": "d1", "route": "primary",
         "status": "failed", "error": "line\n\"quoted\" <tag> é \u{1} / \\", "exitCode": null},
        {"executionId": "e2", "sequence": 2, "route": "backup", "status": "completed",
         "fallbackReason": "boom", "exitCode": 0, "nested": {"z": 1, "a": [true, 1.5]}},
    ]);
    let policy = json!({"primaryModel": "m-1", "backup": "configured_topic_backup", "proseConstraintsControlRouting": false});
    let failing = json!({"passed": false, "ran": 2, "failures": [
        {"scorer": "regex", "reason": "no match"}, {"scorer": "schema", "reason": "missing <k>"}]});
    vec![
        json!([]),
        json!([with(
            with(
                with(
                    with(
                        result("a", "timeout", Some(PAUSED)),
                        "userRequests",
                        json!([approval])
                    ),
                    "dispatchId",
                    json!("d1")
                ),
                "appliedRoutePolicy",
                policy
            ),
            "attempts",
            attempts.clone()
        )]),
        json!([
            with(
                result("b", "timeout", Some(INTERRUPTED)),
                "userRequests",
                json!([approval, question])
            ),
            result(
                "c",
                "timeout",
                Some("collect_children timeout after 15000ms")
            ),
            result("d", "timeout", Some(PAUSED)),
            result("e", "timeout", Some("Child exceeded its wall clock")),
        ]),
        json!([
            with(
                result("f", "ok", Some("Collect_Children Interrupted")),
                "output",
                json!("done")
            ),
            with(
                result("g", "ok", Some(PAUSED)),
                "userRequests",
                json!([question])
            ),
            result("h", "tool_error", Some("")),
            result("i", "cancelled", None),
        ]),
        json!([with(
            with(
                with(
                    result("j", "contract_failed", Some("gate")),
                    "scorerOutcome",
                    failing
                ),
                "attempts",
                attempts
            ),
            "appliedRoutePolicy",
            json!({"primaryModel": "m-2", "backup": "disabled", "proseConstraintsControlRouting": false})
        )]),
        json!([with(
            with(result("k", "ok", None), "dispatchId", json!("d-only")),
            "output",
            json!("x")
        )]),
    ]
}

fn event(
    seq: i64,
    node: &str,
    parent: Option<&str>,
    event: &str,
    at: i64,
    payload: Value,
) -> Value {
    let mut v = json!({"seq": seq, "nodeId": node, "parentNodeId": parent, "event": event, "createdAtMs": at});
    if !payload.is_null() {
        v["payload"] = payload;
    }
    v
}

fn ledger_cases() -> Vec<Value> {
    let tree = json!([
        event(
            1,
            "n1",
            None,
            "spawn",
            1000,
            json!({"topicPath": "a", "role": "general", "depth": 1})
        ),
        event(
            2,
            "n2",
            Some("n1"),
            "spawn",
            1100,
            json!({"topicPath": "a/b", "depth": 2})
        ),
        event(3, "n3", Some("n1"), "spawn", 1200, Value::Null),
        event(
            4,
            "n2",
            Some("n1"),
            "result",
            1300,
            json!({"status": "failed"})
        ),
        event(5, "n4", Some("n1"), "cancel", 1400, Value::Null),
        event(6, "n5", None, "result", 1500, Value::Null),
        event(7, "n6", None, "spawn", 9000, json!({"role": "x"})),
        event(8, "n7", None, "reconcile", 9100, Value::Null),
        // A spawn after its own terminal does not resurrect the node.
        event(
            9,
            "n4",
            Some("n1"),
            "spawn",
            9200,
            json!({"topicPath": "late", "depth": 3})
        ),
        // A duplicate spawn refreshes metadata and keeps the first seq.
        event(
            10,
            "n3",
            Some("n1"),
            "spawn",
            9300,
            json!({"role": "again"})
        ),
        // A terminal event whose payload says in flight keeps the node open.
        event(11, "n8", None, "spawn", 9400, Value::Null),
        event(
            12,
            "n8",
            None,
            "cancel",
            9500,
            json!({"status": "in_flight"})
        ),
        event(
            13,
            "n9",
            Some("n8"),
            "spawn",
            9600,
            json!({"topicPath": "t", "role": "r", "depth": 0})
        ),
    ]);
    vec![
        json!({"events": [], "olderThanMs": 0, "nowMs": 0}),
        json!({"events": tree, "olderThanMs": 0, "nowMs": 0}),
        json!({"events": tree, "olderThanMs": 1000, "nowMs": 10_000}),
        json!({"events": tree, "olderThanMs": 600, "nowMs": 10_000}),
        json!({"events": tree, "olderThanMs": 100_000, "nowMs": 10_000}),
    ]
}

fn open(id: &str, agent: &str, tool_id: &str, tool_name: &str, args: Value) -> Value {
    json!({"op": "open", "requestId": id, "agent": agent, "toolId": tool_id, "toolName": tool_name, "args": args})
}

fn child(id: &str, agent: &str) -> Value {
    json!({"op": "child", "id": id, "agent": agent})
}

const Q: &str = "cli-native:AskUserQuestion";

fn detached_cases() -> Vec<Value> {
    let long = format!("{}😀 tail", "q".repeat(158));
    vec![
        // A grandchild's approval ends the wait at once; the parent was
        // collecting, so no notice. A later question is noticed once.
        json!({"descendants": {"g1": "a1"}, "ops": [
            child("c1", "a1"), child("c2", "a2"),
            {"op": "collect", "wake": true, "timeoutMs": 5000, "during": [
                open("r1", "g1", "shell", "shell__run", json!({"command": "ls -la /tmp", "env": "SECRET=x"}))]},
            {"op": "notices"},
            open("r2", "a2", Q, "AskUserQuestion", json!({"questions": [{"question": "Which  one?"}]})),
            {"op": "notices"},
            {"op": "notices"},
        ]}),
        // A resolved request takes its notice and its block with it; an
        // unknown agent is ignored; a waiting child shows its open request.
        json!({"ops": [
            child("c1", "a1"),
            open("r1", "a1", "filesystem", "filesystem__write_file", json!({"path": "/tmp/x", "content": "secret"})),
            {"op": "resolve", "requestId": "r1"},
            {"op": "notices"},
            open("r2", "a1", "web", "web__fetch", json!({"url": "https://bob:pw@example.com/a/b?token=x#frag"})),
            open("r3", "zz", "web", "web__fetch", json!({"url": "https://example.com"})),
            {"op": "notices"},
            {"op": "collect", "wake": true, "timeoutMs": 30},
            {"op": "settle", "id": "c1", "output": "answer"},
            {"op": "collect", "wake": true, "timeoutMs": 2000},
            {"op": "notices"},
        ]}),
        // The finalize auto-collect is not woken and gets no request block;
        // no notice while it waits either.
        json!({"ops": [
            child("c1", "a1"),
            {"op": "collect", "wake": false, "timeoutMs": 60, "during": [
                open("r1", "a1", "shell", "shell__run", json!({"command": "npm test"})),
                {"op": "notices"}]},
            {"op": "notices"},
            {"op": "collect", "wake": true, "timeoutMs": 30},
        ]}),
        // Summaries: question fallbacks, whitespace, the 160-unit cap,
        // argument choice, URL reduction, a child without a worker.
        json!({"ops": [
            child("c1", "a1"),
            {"op": "child", "id": "c2"},
            open("s1", "a1", Q, "AskUserQuestion", json!({"questions": [{}]})),
            open("s2", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": "  Pick\u{a0}one\n\tplease  "}]})),
            open("s3", "a1", Q, "AskUserQuestion", json!({"questions": "nope"})),
            open("s4", "a1", "web", "web__search", json!({"query": long})),
            open("s5", "a1", "fs", "filesystem__read", json!({"command": 7, "path": "/etc/hosts", "file_path": "/a"})),
            open("s6", "a1", "x", "plain_tool", json!({"content": "x"})),
            open("s7", "a1", "web", "web__fetch", json!({"url": "not a url"})),
            open("s8", "a1", "web", "web__fetch", json!({"url": "mailto:x@y.com?subject=hi"})),
            open("s9", "a1", "web", "web__fetch", json!({"url": "HTTP://Example.COM:80"})),
            open("s3", "a1", "x", "replaced_tool", json!({})),
            {"op": "notices"},
        ]}),
        // Once nothing is pending, undelivered notices are dropped.
        json!({"ops": [
            child("c1", "a1"),
            open("r1", "a1", "shell", "shell__run", json!({"command": "make"})),
            {"op": "settle", "id": "c1", "output": "done"},
            {"op": "collect", "wake": true, "timeoutMs": 2000},
            {"op": "notices"},
        ]}),
        // A directly matching child wins over its ancestor, even when the
        // ancestor registered first. Resolution removes only that request.
        json!({"descendants": {"a2": "a1", "g2": "a2"}, "ops": [
            child("c1", "a1"), child("c2", "a2"),
            open("direct", "a2", Q, "AskUserQuestion", json!({"questions": [{"question": "Direct?"}]})),
            open("nested", "g2", "fs", "read", json!({"path": "/public"})),
            {"op": "resolve", "requestId": "missing"},
            {"op": "notices"},
            {"op": "notices"},
            {"op": "resolve", "requestId": "direct"},
            {"op": "collect", "wake": true, "timeoutMs": 30},
            {"op": "resolve", "requestId": "nested"},
            {"op": "collect", "wake": true, "timeoutMs": 30},
        ]}),
        // Exact UTF-16 boundaries (without the documented half-surrogate
        // deviation) and malformed first questions against the real peer.
        json!({"ops": [
            child("c1", "a1"),
            open("159", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": "x".repeat(159)}]})),
            open("160", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": "x".repeat(160)}]})),
            open("161", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": "x".repeat(161)}]})),
            open("emoji160", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": format!("{}😀", "x".repeat(158))}]})),
            open("emoji161", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": format!("{}😀", "x".repeat(159))}]})),
            open("null", "a1", Q, "AskUserQuestion", json!({"questions": null})),
            open("empty", "a1", Q, "AskUserQuestion", json!({"questions": []})),
            open("number", "a1", Q, "AskUserQuestion", json!({"questions": [{"question": 42}]})),
            open("indexed", "a1", Q, "AskUserQuestion", json!({"questions": {"0": {"question": "Indexed?"}}})),
            {"op": "notices"},
        ]}),
    ]
}

fn input() -> Value {
    json!({"format": format_cases(), "ledger": ledger_cases(), "detached": detached_cases()})
}

// ── Rust side ────────────────────────────────────────────────────────────

fn parse_result(v: &Value) -> ChildResult {
    let mut r = child_result_from_json(v).unwrap();
    r.dispatch_id = v
        .get("dispatchId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    r.attempts = v
        .get("attempts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    r.applied_route_policy = v.get("appliedRoutePolicy").map(|p| AppliedRoutePolicy {
        primary_model: p["primaryModel"].as_str().unwrap().to_owned(),
        backup_allowed: p["backup"] == "configured_topic_backup",
    });
    r.user_requests = v
        .get("userRequests")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|u| ChildUserRequest {
                    id: u["id"].as_str().unwrap().to_owned(),
                    kind: if u["kind"] == "question" {
                        UserRequestKind::Question
                    } else {
                        UserRequestKind::Approval
                    },
                    summary: u["summary"].as_str().unwrap().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default();
    r
}

fn rust_format(results: &Value) -> Value {
    let results: Vec<ChildResult> = results
        .as_array()
        .unwrap()
        .iter()
        .map(parse_result)
        .collect();
    json!({
        "collected": format_collected_results(&results),
        "single": results.iter().map(format_child_result).collect::<Vec<_>>(),
    })
}

fn rust_ledger(case: &Value) -> Value {
    let rows: Vec<LedgerRow> = case["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| LedgerRow {
            seq: e["seq"].as_i64().unwrap(),
            node_id: e["nodeId"].as_str().unwrap().to_owned(),
            parent_node_id: e["parentNodeId"].as_str().map(str::to_owned),
            event: match e["event"].as_str().unwrap() {
                "spawn" => LedgerEvent::Spawn,
                "result" => LedgerEvent::Result,
                "cancel" => LedgerEvent::Cancel,
                _ => LedgerEvent::Reconcile,
            },
            payload: e.get("payload").cloned(),
            created_at_ms: e["createdAtMs"].as_i64().unwrap(),
        })
        .collect();
    let state = replay_events(&rows);
    let mut nodes: Vec<_> = state.nodes.values().collect();
    nodes.sort_by(|a, b| a.node_id.cmp(&b.node_id));
    let nodes: Vec<Value> = nodes
        .iter()
        .map(|n| {
            let mut v = json!({
                "nodeId": n.node_id, "parentNodeId": n.parent_node_id,
                "status": n.status.as_deref().unwrap_or("in_flight"),
                "spawnSeq": n.spawn_seq, "lastSeq": n.last_seq, "lastEventAtMs": n.last_event_at_ms,
            });
            for (k, val) in [
                ("topicPath", n.topic_path.clone().map(Value::from)),
                ("role", n.role.clone().map(Value::from)),
                ("depth", n.depth.map(Value::from)),
            ] {
                if let Some(val) = val {
                    v[k] = val;
                }
            }
            v
        })
        .collect();
    let older = Duration::from_millis(case["olderThanMs"].as_u64().unwrap());
    let actions: Vec<Value> =
        compute_reconciliation(&state, older, case["nowMs"].as_i64().unwrap())
            .into_iter()
            .map(|a| {
                json!({"nodeId": a.node_id, "parentNodeId": a.parent_node_id,
                   "newStatus": "cancelled", "reason": octipus_agent::swarm::RECONCILE_REASON})
            })
            .collect();
    json!({"nodes": nodes, "incomplete": state.incomplete, "actions": actions})
}

struct Run {
    det: Arc<DetachedChildren>,
    settle: HashMap<String, oneshot::Sender<ChildResult>>,
}

impl Run {
    fn apply(&mut self, op: &Value) {
        let s = |k: &str| op[k].as_str().unwrap_or_default().to_owned();
        match op["op"].as_str().unwrap() {
            "child" => {
                let id = s("id");
                let (tx, rx) = oneshot::channel::<ChildResult>();
                self.det
                    .detach(&id, PendingInfo::default(), 10, async move {
                        rx.await.unwrap_or_else(|_| {
                            ChildResult::new(
                                String::new(),
                                ChildKind::Subagent,
                                ChildStatus::Cancelled,
                                None,
                                0,
                                None,
                            )
                        })
                    })
                    .unwrap();
                if let Some(agent) = op["agent"].as_str() {
                    self.det.worker_started(&id, agent, Arc::new(|_| true));
                }
                self.settle.insert(id, tx);
            }
            "settle" => {
                let id = s("id");
                let r = ChildResult::new(
                    id.clone(),
                    ChildKind::Subagent,
                    ChildStatus::Ok,
                    Some(s("output")),
                    3,
                    None,
                );
                let _ = self.settle.remove(&id).unwrap().send(r);
            }
            "open" => self.det.request_opened(&ChildRequestOpened {
                request_id: s("requestId"),
                agent_id: s("agent"),
                tool_id: s("toolId"),
                tool_name: s("toolName"),
                args: op["args"].clone(),
            }),
            "resolve" => self.det.request_resolved(&s("requestId")),
            other => panic!("unknown op {other}"),
        }
    }
}

async fn settle_tasks() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

async fn rust_detached(scenario: &Value) -> Value {
    let tree: HashMap<String, String> = scenario
        .get("descendants")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    let hooks = RequestHooks {
        is_descendant: Box::new(move |agent, ancestor| {
            let mut a = tree.get(agent);
            while let Some(p) = a {
                if p == ancestor {
                    return true;
                }
                a = tree.get(p);
            }
            false
        }),
        // ponytail: identity; the scripted commands carry no credentials, so
        // `redactedCommand` leaves them as they are. The runtime passes the
        // real one (octipus-tools `redacted_command`).
        redact_command: Box::new(str::to_owned),
    };
    let root = SwarmNode::root("parent", "general", &SwarmConfig::default().level_defaults);
    let mut run = Run {
        det: Arc::new(DetachedChildren::new(root).with_request_hooks(hooks)),
        settle: HashMap::new(),
    };
    let mut out = Vec::new();
    for op in scenario["ops"].as_array().unwrap() {
        match op["op"].as_str().unwrap() {
            "notices" => out.push(json!(run.det.take_notices())),
            "collect" => {
                let det = Arc::clone(&run.det);
                let timeout = Duration::from_millis(op["timeoutMs"].as_u64().unwrap());
                let wake = op["wake"] == true;
                let wait = tokio::spawn(async move { det.collect_all_with(timeout, wake).await });
                settle_tasks().await;
                for d in op["during"].as_array().into_iter().flatten() {
                    if d["op"] == "notices" {
                        out.push(json!(run.det.take_notices()));
                    } else {
                        run.apply(d);
                    }
                }
                out.push(json!(format_collected_results(&wait.await.unwrap())));
            }
            _ => {
                run.apply(op);
                settle_tasks().await;
            }
        }
    }
    Value::Array(out)
}

async fn rust(input: &Value) -> Value {
    let format: Vec<Value> = input["format"]
        .as_array()
        .unwrap()
        .iter()
        .map(rust_format)
        .collect();
    let ledger: Vec<Value> = input["ledger"]
        .as_array()
        .unwrap()
        .iter()
        .map(rust_ledger)
        .collect();
    let mut detached = Vec::new();
    for s in input["detached"].as_array().unwrap() {
        detached.push(rust_detached(s).await);
    }
    json!({"format": format, "ledger": ledger, "detached": detached})
}

// ── Comparison ───────────────────────────────────────────────────────────

/// Wall-clock durations of still-running children differ run to run.
fn normalise(v: &mut Value) {
    let re = Regex::new(r#"durationMs="\d+""#).unwrap();
    match v {
        Value::String(s) => *s = re.replace_all(s, r#"durationMs="N""#).into_owned(),
        Value::Array(a) => a.iter_mut().for_each(normalise),
        Value::Object(o) => o.values_mut().for_each(normalise),
        _ => {}
    }
}

fn node(input: &Value) -> Value {
    let out = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-agent/tests/swarm-collect-peer.ts"),
    )
    .arg(input.to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "swarm collect peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut v: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    normalise(&mut v);
    v
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/swarm-collect.json (record with RECORD_SWARM_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_parts_equal(got: &Value, want: &Value, against: &str) {
    for part in ["format", "ledger", "detached"] {
        let (g, w) = (
            got[part].as_array().unwrap(),
            want[part].as_array().unwrap(),
        );
        assert_eq!(
            g.len(),
            w.len(),
            "{part}: case count differs from {against}"
        );
        for (i, (g, w)) in g.iter().zip(w).enumerate() {
            assert_eq!(g, w, "{part} case {i} differs from {against}");
        }
    }
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[tokio::test]
async fn rust_matches_node() {
    let input = input();
    let from_node = node(&input);
    let mut got = rust(&input).await;
    normalise(&mut got);
    assert_parts_equal(&got, &from_node, "Node");
    if std::env::var_os("RECORD_SWARM_FIXTURE").is_some() {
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

/// The peer's answer outgrows the 64 KiB pipe buffer and still arrives
/// whole: `console.log` + `process.exit` dropped everything past the first
/// pipe-full (seen as "EOF while parsing a string" at column 8192).
#[tokio::test]
async fn node_answer_above_pipe_buffer_arrives_whole() {
    let results: Vec<Value> = (0..400)
        .map(|i| result(&format!("child-{i:04}"), "ok", Some(&"n".repeat(80))))
        .collect();
    let input = json!({"format": [results], "ledger": [], "detached": []});
    let from_node = node(&input);
    assert!(
        from_node.to_string().len() > 2 * 65_536,
        "answer too small to cross the pipe buffer"
    );
    let mut got = rust(&input).await;
    normalise(&mut got);
    assert_parts_equal(&got, &from_node, "Node");
}

/// Pipe completion preserves empty results and escaped multibyte payloads.
#[tokio::test]
async fn node_answers_preserve_empty_and_escaped_unicode_results() {
    // Include empty collections, absent/empty output, failures, and JSON escapes.
    // Repeated multibyte text exercises byte boundaries rather than ASCII alone.
    let output = "雪🦀\"\\\n\t".repeat(10);
    let large: Vec<Value> = (0..400)
        .map(|i| result(&format!("unicode-{i:04}"), "ok", Some(&output)))
        .collect();
    let input = json!({
        "format": [
            [],
            [with(result("empty", "ok", Some("")), "output", json!(""))],
            [result("absent", "tool_error", None)],
            large
        ],
        "ledger": [],
        "detached": []
    });
    let from_node = node(&input);
    assert!(from_node.to_string().len() > 2 * 65_536);
    let mut got = rust(&input).await;
    normalise(&mut got);
    assert_parts_equal(&got, &from_node, "Node (empty and escaped Unicode)");
}

/// The crate alone against the recorded fixture (survives phase 6).
#[tokio::test]
async fn rust_matches_the_recorded_fixture() {
    let mut got = rust(&input()).await;
    normalise(&mut got);
    assert_parts_equal(&got, &recorded(), "the fixture");
}

/// The fixture exercises what it claims to.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "status=\\\"waiting\\\"",
        "<pendingApproval id=\\\"r1\\\"",
        "<pendingQuestion",
        "from one of its own subagents: shell__run: ls -la /tmp",
        "collection returned early because another child is waiting",
        "Subagent c2 is waiting on the user (question r2: Which one?)",
        "web__fetch: https://example.com/a/b",
        "<delegationHistory>",
        "configured_topic_backup",
        "STILL RUNNING — collection was interrupted",
        "<scorers passed=\\\"false\\\">",
        "orphaned_at_resume",
        "\"status\":\"in_flight\"",
        "…",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

/// Without hooks a command argument is withheld, never shown unredacted.
#[test]
fn default_hooks_withhold_commands() {
    let req = ChildRequestOpened {
        request_id: "r".into(),
        agent_id: "a".into(),
        tool_id: "shell".into(),
        tool_name: "shell__run".into(),
        args: json!({"command": "curl -H 'Authorization: Bearer abc' x"}),
    };
    let hooks = RequestHooks::default();
    let d = octipus_agent::swarm::describe_user_request(&req, false, &*hooks.redact_command);
    assert_eq!(d.summary, "shell__run: [REDACTED]");
    assert_eq!(d.kind, UserRequestKind::Approval);
}

/// A dropped collect stops counting as a wait: the next request is a notice
/// again, and a request opened mid-wait before the drop is not lost either.
#[tokio::test]
async fn dropped_collect_wait_releases_its_count() {
    let root = SwarmNode::root("parent", "general", &SwarmConfig::default().level_defaults);
    let det = Arc::new(DetachedChildren::new(root));
    det.detach("c1", PendingInfo::default(), 3, std::future::pending())
        .unwrap();
    det.worker_started("c1", "a1", Arc::new(|_| true));
    let opened = |id: &str| ChildRequestOpened {
        request_id: id.into(),
        agent_id: "a1".into(),
        tool_id: "x".into(),
        tool_name: "tool".into(),
        args: json!({}),
    };
    let d2 = Arc::clone(&det);
    let wait = tokio::spawn(async move { d2.collect_all(Duration::from_mins(1)).await });
    settle_tasks().await;
    det.request_opened(&opened("r1"));
    assert!(
        det.take_notices().is_empty(),
        "no notice while a collect waits"
    );
    wait.abort();
    let _ = wait.await;
    det.request_opened(&opened("r2"));
    let notices = det.take_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("approval r2: tool"));
    // Both requests stay attached until resolved.
    let r = det
        .collect_with("c1", Duration::from_millis(5), true)
        .await
        .unwrap();
    assert_eq!(r.user_requests.len(), 2);
    det.request_resolved("r1");
    let r = det
        .collect_with("c1", Duration::from_millis(5), true)
        .await
        .unwrap();
    assert_eq!(
        r.user_requests
            .iter()
            .map(|u| u.id.as_str())
            .collect::<Vec<_>>(),
        ["r2"]
    );
}

fn request(id: &str, args: Value) -> ChildRequestOpened {
    ChildRequestOpened {
        request_id: id.into(),
        agent_id: "a1".into(),
        tool_id: "shell".into(),
        tool_name: "shell__run".into(),
        args,
    }
}

fn pending_child() -> DetachedChildren {
    let root = SwarmNode::root("parent", "general", &SwarmConfig::default().level_defaults);
    let det = DetachedChildren::new(root);
    det.detach("c1", PendingInfo::default(), 3, std::future::pending())
        .unwrap();
    det.worker_started("c1", "a1", Arc::new(|_| true));
    det
}

#[test]
fn summary_utf16_limit_is_inclusive_and_redaction_precedes_truncation() {
    use octipus_agent::swarm::describe_user_request;

    for (length, expected) in [
        (159, "x".repeat(159)),
        (160, "x".repeat(160)),
        (161, format!("{}…", "x".repeat(159))),
    ] {
        let mut r = request(
            "r",
            json!({"questions": [{"question": "x".repeat(length)}]}),
        );
        r.tool_id = "cli-native:AskUserQuestion".into();
        let got = describe_user_request(&r, false, &str::to_owned);
        assert_eq!(got.summary, expected);
        assert!(got.summary.encode_utf16().count() <= 160);
        assert_eq!(got.kind, UserRequestKind::Question);
    }
    let r = request("r", json!({"command": "x".repeat(1000)}));
    let got = describe_user_request(&r, false, &|command| {
        assert_eq!(command.len(), 1000, "redactor sees the complete command");
        "safe".into()
    });
    assert_eq!(got.summary, "shell__run: safe");
}

#[test]
fn summary_omits_payloads_and_url_credentials_for_invalid_and_valid_args() {
    use octipus_agent::swarm::describe_user_request;

    for (args, expected) in [
        (Value::Null, "shell__run"),
        (json!([]), "shell__run"),
        (
            json!({"content": "payload", "env": "private"}),
            "shell__run",
        ),
        (json!({"command": "", "path": "/ignored"}), "shell__run"),
        (
            json!({"command": 42, "file_path": "/first", "path": "/second"}),
            "shell__run: /first",
        ),
        (
            json!({"url": "https://user:password@example.com:8443/path?token=private#fragment"}),
            "shell__run: https://example.com:8443/path",
        ),
        (
            json!({"url": "not a URL", "query": "ignored"}),
            "shell__run",
        ),
    ] {
        let got = describe_user_request(&request("r", args), false, &str::to_owned);
        assert_eq!(got.summary, expected);
        assert_eq!(got.kind, UserRequestKind::Approval);
    }
}

/// Manually poll each wait before opening requests: no scheduler sleeps or
/// wall-clock assumptions. A request wakes only the explicit collect.
#[tokio::test]
async fn request_wake_leaves_simultaneous_auto_collect_waiting() {
    let det = pending_child();
    let mut auto = Box::pin(det.collect_all(Duration::from_mins(1)));
    let mut explicit = Box::pin(det.collect_all_with(Duration::from_mins(1), true));
    assert!(futures_util::poll!(auto.as_mut()).is_pending());
    assert!(futures_util::poll!(explicit.as_mut()).is_pending());
    det.request_opened(&request("r1", json!({})));
    let results = explicit.await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].notes.as_deref(), Some(PAUSED));
    assert_eq!(results[0].user_requests[0].id, "r1");
    assert!(det.take_notices().is_empty());
    assert!(futures_util::poll!(auto.as_mut()).is_pending());
    drop(auto);
    det.request_opened(&request("r2", json!({})));
    let notices = det.take_notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("approval r2:"));
    assert!(det.take_notices().is_empty());
}

/// A request opened after the first child's wait registered but before the
/// second's still ends the whole batch: the guidance probe runs inside each
/// child's wait, so it opens the request deterministically in that gap.
#[tokio::test]
async fn request_between_batch_wait_registrations_pauses_every_child() {
    let slot: Arc<std::sync::OnceLock<std::sync::Weak<DetachedChildren>>> = Arc::default();
    let probe = Arc::clone(&slot);
    let fired = std::sync::atomic::AtomicBool::new(false);
    let root = SwarmNode::root("parent", "general", &SwarmConfig::default().level_defaults);
    let det = Arc::new(DetachedChildren::with_guidance(root, move || {
        if !fired.swap(true, std::sync::atomic::Ordering::SeqCst)
            && let Some(det) = probe.get().and_then(std::sync::Weak::upgrade)
        {
            det.request_opened(&request("r1", json!({})));
        }
        false
    }));
    slot.set(Arc::downgrade(&det)).unwrap();
    for (child, agent) in [("c1", "a1"), ("c2", "a2")] {
        det.detach(child, PendingInfo::default(), 3, std::future::pending())
            .unwrap();
        det.worker_started(child, agent, Arc::new(|_| true));
    }
    let results = tokio::time::timeout(
        Duration::from_secs(5),
        det.collect_all_with(Duration::from_mins(1), true),
    )
    .await
    .expect("batch returns promptly on the request");
    assert_eq!(results.len(), 2);
    for r in &results {
        assert_eq!(r.notes.as_deref(), Some(PAUSED), "{}", r.node_id);
    }
    assert_eq!(results[0].user_requests[0].id, "r1");
    assert!(results[1].user_requests.is_empty());
    assert_eq!(det.count(), 2, "request wake never cancels the children");
    assert!(det.take_notices().is_empty());
}

/// An unresolved request remains attached, but only a newly opened request
/// ends a later wait. Resolving one request preserves the others.
#[tokio::test]
async fn later_collect_waits_for_a_new_request_and_resolution_is_scoped() {
    let det = pending_child();
    let mut first = Box::pin(det.collect_all_with(Duration::from_mins(1), true));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    det.request_opened(&request("r1", json!({})));
    assert_eq!(first.await[0].user_requests.len(), 1);
    let mut later = Box::pin(det.collect_all_with(Duration::from_mins(1), true));
    assert!(futures_util::poll!(later.as_mut()).is_pending());
    det.request_resolved("unknown");
    det.request_opened(&request("r2", json!({})));
    det.request_resolved("r1");
    let results = later.await;
    assert_eq!(results[0].user_requests.len(), 1);
    assert_eq!(results[0].user_requests[0].id, "r2");
    assert_eq!(results[0].notes.as_deref(), Some(PAUSED));
    assert_eq!(det.count(), 1, "request wake never cancels the child");
    assert!(det.take_notices().is_empty());
}

#[tokio::test]
async fn notices_keep_opening_order_and_cancel_drops_undelivered_notices() {
    let det = pending_child();
    for id in ["r2", "r1", "r3", "r2"] {
        det.request_opened(&request(id, json!({})));
    }
    det.request_resolved("r1");
    let notices = det.take_notices();
    assert_eq!(notices.len(), 2);
    assert!(notices[0].contains("approval r2:"));
    assert!(notices[1].contains("approval r3:"));
    assert!(det.take_notices().is_empty());
    det.request_opened(&request("r4", json!({})));
    det.cancel_all("test ended");
    assert_eq!(det.count(), 0);
    assert!(det.take_notices().is_empty());
    det.request_opened(&request("late", json!({})));
    assert!(det.take_notices().is_empty());
    assert!(
        det.collect_with("missing", Duration::ZERO, true)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn closed_kv_pool_reports_failure_and_spawn_policy_fails_open() {
    use octipus_agent::swarm::{FanOutLimiter, KvFanOutLimiter, check_user_fan_out};

    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@127.0.0.1:1/unused")
        .unwrap();
    pool.close().await;
    let limiter = KvFanOutLimiter::new(pool);
    let error = limiter.check("user", 1).await.unwrap_err();
    assert_eq!(error, sqlx::Error::PoolClosed.to_string());
    assert!(
        check_user_fan_out(&limiter, "user", 1, "p", "t")
            .await
            .is_none()
    );
    // Missing identity bypasses the closed pool altogether.
    let anonymous = limiter.check("", 0).await.unwrap();
    assert!(anonymous.allowed);
    assert_eq!((anonymous.remaining, anonymous.retry_after_s), (0, 0));
}

#[test]
fn benchmark_request_summary_and_waiting_result_has_no_timing_threshold() {
    use std::hint::black_box;

    use octipus_agent::swarm::describe_user_request;

    let start = std::time::Instant::now();
    for i in 0..1000 {
        let request = request(
            &format!("r{i}"),
            json!({"url": "https://example.com/path?token=private"}),
        );
        let mut child = parse_result(&result("c1", "timeout", Some(PAUSED)));
        child
            .user_requests
            .push(describe_user_request(&request, false, &str::to_owned));
        let text = format_collected_results(&[child]);
        assert!(text.contains("status=\"waiting\""));
        assert!(!text.contains("private"));
        black_box(text);
    }
    eprintln!(
        "1000 isolated request summaries + waiting results: {:?} (observational)",
        start.elapsed()
    );
}
