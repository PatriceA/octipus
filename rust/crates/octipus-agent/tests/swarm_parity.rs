//! Swarm error mapping, budget cascade, pipeline graph and pipeline budget
//! parity: the same ops run through Node (tests/swarm-peer.ts) and through
//! this crate must give the same answers. `fixtures/swarm-pipeline.json` is
//! Node's answer, recorded with `RECORD_SWARM_FIXTURE=1`; it keeps the check
//! alive once src/ is gone. The live comparison needs the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::HashMap;
use std::path::PathBuf;

use common::{node_command, repo_root};
use octipus_agent::pipeline::{
    BudgetItem, EdgeCondition, GraphEdge, GraphNode, NodeKind, NodeOutcome, PipelineGraph, Stage,
    compile_template_to_graph, is_retry_exhausted, pipeline_budget, route_exhausted, select_edge,
    validate_graph,
};
use octipus_agent::swarm::{
    ChildError, LevelDefaults, NodeBudget, classify_child_error, derive_child_budget,
    is_cancellation_error,
};
use octipus_models::{ClassifiedError, FailoverReason, RecoveryAction};
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swarm-pipeline.json")
}

fn classify(error: &Value) -> Value {
    json!({ "fn": "classify", "error": error })
}

fn ops() -> Vec<Value> {
    let mut ops: Vec<Value> = [
        json!({"kind": "budget", "agentId": "a1", "used": 5000, "cap": 4000}),
        json!({"kind": "budget", "agentId": "a1", "used": 3000, "cap": 4000, "projected": 4500}),
        json!({"kind": "drift", "agentId": "a2", "consecutive": 6, "briefSummary": "fix the parser"}),
        json!({"kind": "timeout", "agentId": "a3", "elapsedMs": 3_600_012, "capMs": 3_600_000}),
        json!({"kind": "duplicate", "topicPath": "sec/oauth", "parentNotice": "already running"}),
        json!({"kind": "cascaded", "agentId": "a4", "reason": "user stop"}),
        json!({"kind": "cascaded", "agentId": "a4"}),
        json!({"kind": "cascaded", "agentId": "a4", "reason": ""}),
        json!({"kind": "quota", "message": "Daily token quota exceeded (10/5)"}),
        json!({"kind": "spend", "message": "Monthly spend budget reached"}),
        json!({"kind": "classified", "reason": "quota_exhausted", "message": "insufficient_quota"}),
        json!({"kind": "classified", "reason": "rate_limit", "message": "Rate limit reached for gpt"}),
        json!({"kind": "classified", "reason": "network_timeout", "message": "Request was aborted"}),
        json!({"kind": "classified", "reason": "unknown", "message": "weird"}),
        json!({"kind": "abort", "message": "This operation was aborted"}),
        json!({"kind": "abort", "message": "nothing in here"}),
        json!({"kind": "other", "message": "Permission denied for shell"}),
        json!({"kind": "other", "message": "permission denied: budget exceeded"}),
        json!({"kind": "other", "message": "Token limit hit"}),
        json!({"kind": "other", "message": "the budget was exceeded"}),
        json!({"kind": "other", "message": "budget\nexceeded"}),
        json!({"kind": "other", "message": "child agent timed out"}),
        json!({"kind": "other", "message": "Subagent timeout"}),
        json!({"kind": "other", "message": "AGENT TIMEOUT"}),
        json!({"kind": "other", "message": "operation cancelled by user"}),
        json!({"kind": "other", "message": "worker stopped"}),
        json!({"kind": "other", "message": "read ECONNRESET"}),
        json!({"kind": "other", "message": "HTTP 503 from upstream"}),
        json!({"kind": "other", "message": "model overloaded"}),
        json!({"kind": "other", "message": "provider said no"}),
        json!({"kind": "other", "message": "something broke"}),
        json!({"kind": "other", "message": ""}),
        json!({"kind": "other", "message": "timeout"}),
        // JS `/i` without `u`: no Unicode case folding, ASCII `\d`, `.` stops at \r.
        json!({"kind": "other", "message": "worker \u{17f}topped"}),
        json!({"kind": "other", "message": "\u{212a}eep the token limit"}),
        json!({"kind": "other", "message": "upstream \u{665}\u{660}\u{663}"}),
        json!({"kind": "other", "message": "budget\rexceeded"}),
        json!({"kind": "other", "message": "budget\u{2028}exceeded"}),
        json!({"kind": "other", "message": "rate\u{85}limit"}),
    ]
    .iter()
    .map(classify)
    .collect();

    for (cap, used, depth, child) in [
        (2_000_000, 0, 0, 1),
        (2_000_000, 1_900_000, 0, 1),
        (2_000_000, 1_596_000, 0, 1),
        (2_000_000, 1_596_001, 0, 1),
        (100_000, 0, 0, 1),
        (5_000_000, 1_000_000, 0, 1),
        (800_000, 0, 1, 2),
        (800_000, 400_000, 1, 2),
        (800_000, 500_000, 1, 2),
        (800_000, 900_000, 1, 2),
        (300_000, 0, 2, 2),
    ] {
        ops.push(json!({"fn": "derive", "parent": {"cap": cap, "used": used, "depth": depth}, "childDepth": child}));
    }

    let qa = |name: &str| json!({"name": name, "stageType": "qa_validation"});
    let lp = |v: Value| {
        let mut v = v;
        v["loopOverPlan"] = json!(true);
        v
    };
    let step = |name: &str| json!({"name": name});
    let graphs = [
        (json!([]), json!({})),
        (json!([step("a"), step("b"), step("c")]), json!({})),
        (json!([qa("q")]), json!({})),
        (
            json!([qa("q"), step("after")]),
            json!({"n0->n0:qa_fail": 3}),
        ),
        (
            json!([step("a"), step("b"), {"name": "q", "stageType": "qa_validation", "retryTargetStage": 0, "maxRetries": 2}, step("d")]),
            json!({"n2->n0:qa_fail": 2, "n2->n2:audit_gate_failed": 1}),
        ),
        (
            json!([
                step("plan"),
                lp(step("impl")),
                lp(step("review")),
                lp(qa("qa")),
                step("final")
            ]),
            json!({"n3->n1:qa_fail": 3, "n3->n3:audit_gate_failed": 3}),
        ),
        (
            json!([step("plan"), lp(step("impl")), lp(qa("qa"))]),
            json!({"n2->n1:qa_fail": 1}),
        ),
        (
            json!([
                step("plan"),
                lp(step("impl")),
                lp(json!({"name": "qa", "stageType": "qa_validation", "retryTargetStage": 0}))
            ]),
            json!({}),
        ),
        (
            json!([step("a"), {"name": "ask", "stageType": "human_input"}, step("c")]),
            json!({}),
        ),
        (
            json!([lp(step("x")), step("mid"), lp(step("y")), lp(step("z"))]),
            json!({}),
        ),
        (
            json!([step("a"), {"name": "q", "stageType": "qa_validation", "maxRetries": 0}]),
            json!({}),
        ),
        (
            json!([step("a"), {"name": "q", "stageType": "qa_validation", "retryTargetStage": 7}]),
            json!({}),
        ),
    ];
    for (stages, traversals) in graphs {
        ops.push(json!({"fn": "graph", "stages": stages, "traversals": traversals}));
    }

    let node = |key: &str, kind: &str, ordinal: u32| json!({"key": key, "kind": kind, "name": key, "templateIndex": 0, "ordinal": ordinal});
    let edge = |from: &str, to: &str, condition: &str, max: Option<u32>| {
        let mut e = json!({"from": from, "to": to, "condition": condition, "ordinal": 0});
        if let Some(m) = max {
            e["maxTraversals"] = json!(m);
        }
        e
    };
    for graph in [
        json!({"nodes": [node("a", "step", 0)], "edges": [], "entryKey": "zz"}),
        json!({"nodes": [node("a", "step", 0), node("a", "step", 1)], "edges": [], "entryKey": "a"}),
        json!({"nodes": [node("a", "step", 0)], "edges": [edge("a", "b", "always", None), edge("c", "a", "always", None)], "entryKey": "a"}),
        json!({"nodes": [node("a", "step", 0), node("b", "step", 1), node("c", "step", 2)], "edges": [edge("a", "b", "always", None)], "entryKey": "a"}),
        json!({"nodes": [node("a", "step", 0), node("b", "step", 1)], "edges": [edge("a", "b", "always", None), edge("b", "a", "qa_fail", None)], "entryKey": "a"}),
        json!({"nodes": [node("a", "step", 0), node("b", "step", 1)], "edges": [edge("a", "b", "always", None), edge("b", "b", "audit_gate_failed", Some(2))], "entryKey": "a"}),
        json!({"nodes": [node("f", "foreach", 0), node("b", "step", 1)], "edges": [edge("f", "b", "loop_body", None), edge("b", "f", "always", None)], "entryKey": "f"}),
        json!({"nodes": [node("a", "step", 3), node("b", "step", 1)], "edges": [edge("a", "b", "always", None)], "entryKey": "a"}),
    ] {
        ops.push(json!({"fn": "validate", "graph": graph}));
    }

    let items = json!([
        {"id": "i1", "status": "done"},
        {"id": "i2", "status": "done"},
        {"id": "i3", "status": "done"},
        {"id": "i4", "status": "skipped"},
        {"id": "i5", "status": "pending"},
        {"id": "i6", "status": "in_progress"},
    ]);
    for (metadata, nodes, default_pool) in [
        (
            json!({"tokenBudget": 1000, "tokensByItem": {"i1": 100, "i2": 201}}),
            json!([{"tokensUsed": 300}, {"tokensUsed": null}, {}]),
            0,
        ),
        (
            json!({"tokenBudget": "1000", "tokensByItem": {"i1": 100, "i2": "x"}}),
            json!([{"tokensUsed": 790}]),
            1000,
        ),
        (json!({}), json!([{"tokensUsed": 800}]), 1000),
        (
            json!({"tokenBudget": 0, "tokensByItem": {"i1": 333, "i5": 9}}),
            json!([{"tokensUsed": 5}]),
            1000,
        ),
        (
            json!({"tokenBudget": 600, "tokensByItem": {"i1": 100, "i2": 100, "i3": 101}}),
            json!([{"tokensUsed": 400}]),
            0,
        ),
        (json!({"tokenBudget": 100}), json!([{"tokensUsed": 100}]), 0),
    ] {
        ops.push(json!({"fn": "pipelineBudget", "metadata": metadata, "nodes": nodes, "items": items, "defaultPool": default_pool}));
    }
    ops
}

fn reason(s: &str) -> FailoverReason {
    match s {
        "quota_exhausted" => FailoverReason::QuotaExhausted,
        "rate_limit" => FailoverReason::RateLimit,
        "network_timeout" => FailoverReason::NetworkTimeout,
        _ => FailoverReason::Unknown,
    }
}

fn child_error(e: &Value) -> ChildError {
    let s = |k: &str| e[k].as_str().unwrap_or_default().to_owned();
    let n = |k: &str| e[k].as_u64().unwrap();
    match e["kind"].as_str().unwrap() {
        "budget" => ChildError::Budget {
            agent_id: s("agentId"),
            used: n("used"),
            cap: n("cap"),
            projected: e["projected"].as_u64(),
        },
        "drift" => ChildError::Drift {
            agent_id: s("agentId"),
            consecutive: u32::try_from(n("consecutive")).unwrap(),
            brief_summary: s("briefSummary"),
        },
        "timeout" => ChildError::Timeout {
            agent_id: s("agentId"),
            elapsed_ms: n("elapsedMs"),
            cap_ms: n("capMs"),
        },
        "duplicate" => ChildError::DuplicateSpawn {
            topic_path: s("topicPath"),
            parent_notice: s("parentNotice"),
            existing_node_id: None,
        },
        "cascaded" => ChildError::Cascaded {
            agent_id: s("agentId"),
            reason: e["reason"].as_str().map(str::to_owned),
        },
        "quota" => ChildError::Quota(s("message")),
        "spend" => ChildError::SpendBudget(s("message")),
        "classified" => ChildError::Classified(ClassifiedError::new(
            reason(e["reason"].as_str().unwrap()),
            RecoveryAction::None,
            s("message"),
        )),
        "abort" => ChildError::Abort(s("message")),
        _ => ChildError::Other(s("message")),
    }
}

fn stage(v: &Value) -> Stage {
    Stage {
        name: v["name"].as_str().unwrap().to_owned(),
        stage_type: v["stageType"].as_str().map(str::to_owned),
        max_retries: v["maxRetries"].as_u64().map(|m| u32::try_from(m).unwrap()),
        retry_target_stage: v["retryTargetStage"].as_i64(),
        loop_over_plan: v["loopOverPlan"].as_bool().unwrap_or(false),
    }
}

fn graph_json(g: &PipelineGraph) -> Value {
    let nodes: Vec<Value> = g
        .nodes
        .iter()
        .map(|n| {
            let mut o = json!({"key": n.key, "kind": n.kind.as_str(), "name": n.name, "templateIndex": n.template_index, "ordinal": n.ordinal});
            if let Some(p) = &n.parent_key {
                o["parentKey"] = json!(p);
            }
            o
        })
        .collect();
    let edges: Vec<Value> = g
        .edges
        .iter()
        .map(|e| {
            let mut o = json!({"from": e.from, "to": e.to, "condition": e.condition.as_str(), "ordinal": e.ordinal});
            if let Some(m) = e.max_traversals {
                o["maxTraversals"] = json!(m);
            }
            o
        })
        .collect();
    json!({"nodes": nodes, "edges": edges, "entryKey": g.entry_key})
}

fn parse_graph(v: &Value) -> PipelineGraph {
    let kind = |s: &str| match s {
        "foreach" => NodeKind::Foreach,
        "human" => NodeKind::Human,
        _ => NodeKind::Step,
    };
    let cond = |s: &str| match s {
        "always" => EdgeCondition::Always,
        "qa_pass" => EdgeCondition::QaPass,
        "qa_fail" => EdgeCondition::QaFail,
        "audit_gate_failed" => EdgeCondition::AuditGateFailed,
        "loop_body" => EdgeCondition::LoopBody,
        "loop_done" => EdgeCondition::LoopDone,
        _ => EdgeCondition::OnError,
    };
    let to_usize = |v: &Value| usize::try_from(v.as_u64().unwrap()).unwrap();
    PipelineGraph {
        nodes: v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| GraphNode {
                key: n["key"].as_str().unwrap().to_owned(),
                kind: kind(n["kind"].as_str().unwrap()),
                name: n["name"].as_str().unwrap().to_owned(),
                template_index: n["templateIndex"].as_i64().unwrap(),
                parent_key: n["parentKey"].as_str().map(str::to_owned),
                ordinal: to_usize(&n["ordinal"]),
            })
            .collect(),
        edges: v["edges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| GraphEdge {
                from: e["from"].as_str().unwrap().to_owned(),
                to: e["to"].as_str().unwrap().to_owned(),
                condition: cond(e["condition"].as_str().unwrap()),
                max_traversals: e["maxTraversals"]
                    .as_u64()
                    .map(|m| u32::try_from(m).unwrap()),
                ordinal: to_usize(&e["ordinal"]),
            })
            .collect(),
        entry_key: v["entryKey"].as_str().unwrap().to_owned(),
    }
}

const OUTCOMES: [(NodeOutcome, &str); 7] = [
    (NodeOutcome::Ok, "ok"),
    (NodeOutcome::QaPass, "qa_pass"),
    (NodeOutcome::QaFail, "qa_fail"),
    (NodeOutcome::AuditGateFailed, "audit_gate_failed"),
    (NodeOutcome::LoopNext, "loop_next"),
    (NodeOutcome::LoopDone, "loop_done"),
    (NodeOutcome::Error, "error"),
];

fn rust(op: &Value) -> Value {
    match op["fn"].as_str().unwrap() {
        "classify" => {
            let e = child_error(&op["error"]);
            json!({"status": classify_child_error(&e).as_str(), "cancellation": is_cancellation_error(&e), "message": e.to_string()})
        }
        "derive" => {
            let p = &op["parent"];
            let mut parent = NodeBudget::root(&LevelDefaults::default());
            parent.tokens_cap = p["cap"].as_u64().unwrap();
            parent.tokens_used = p["used"].as_u64().unwrap();
            parent.depth = u8::try_from(p["depth"].as_u64().unwrap()).unwrap();
            let depth = u8::try_from(op["childDepth"].as_u64().unwrap()).unwrap();
            match derive_child_budget(&mut parent, depth, &LevelDefaults::default()) {
                Ok(b) => json!({
                    "parentCap": parent.tokens_cap,
                    "tokens": b.tokens_cap,
                    "wallMs": u64::try_from(b.wall_cap.as_millis()).unwrap(),
                    "fanOut": b.fan_out_cap,
                    "depth": b.depth,
                }),
                Err(e) => {
                    json!({"parentCap": parent.tokens_cap, "error": e.to_string(), "available": e.available})
                }
            }
        }
        "graph" => {
            let stages: Vec<Stage> = op["stages"].as_array().unwrap().iter().map(stage).collect();
            let g = compile_template_to_graph(&stages);
            let traversals: HashMap<String, u32> = op["traversals"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), u32::try_from(v.as_u64().unwrap()).unwrap()))
                .collect();
            let routes: Vec<Value> = g
                .nodes
                .iter()
                .flat_map(|n| {
                    OUTCOMES.iter().map(|&(o, name)| {
                        json!({
                            "from": n.key,
                            "outcome": name,
                            "edge": select_edge(&g, &n.key, o, &traversals).map(GraphEdge::id),
                            "exhausted": route_exhausted(&g, &n.key, o, &traversals),
                        })
                    })
                })
                .collect();
            json!({
                "graph": graph_json(&g),
                "errors": validate_graph(&g),
                "routes": routes,
                "retryExhausted": g.nodes.iter().map(|n| is_retry_exhausted(&g, &n.key, &traversals)).collect::<Vec<_>>(),
            })
        }
        "validate" => json!(validate_graph(&parse_graph(&op["graph"]))),
        "pipelineBudget" => {
            let m = &op["metadata"];
            let by_item: HashMap<String, f64> = m["tokensByItem"]
                .as_object()
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| v.as_f64().map(|f| (k.clone(), f)))
                        .collect()
                })
                .unwrap_or_default();
            let nodes: Vec<Option<f64>> = op["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n["tokensUsed"].as_f64())
                .collect();
            let items: Vec<BudgetItem> = op["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| BudgetItem {
                    id: i["id"].as_str().unwrap().to_owned(),
                    status: i["status"].as_str().unwrap().to_owned(),
                })
                .collect();
            let b = pipeline_budget(
                m["tokenBudget"].as_f64(),
                op["defaultPool"].as_f64().unwrap(),
                &nodes,
                &items,
                &by_item,
            );
            json!({
                "projectionExceedsPool": b.projection_exceeds_pool,
                "pool": b.pool,
                "spent": b.spent,
                "percent": b.percent,
                "remainingItems": b.remaining_items,
                "projectedRemainingTokens": b.projected_remaining_tokens,
                "projectionBasis": b.projection_basis,
                "exhausted": b.exhausted,
                "warning": b.warning,
            })
        }
        other => panic!("unknown op {other}"),
    }
}

/// Numbers compare as f64 (JavaScript prints `0`, serde `0.0`).
fn normalise(v: &mut Value) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(normalise),
        Value::Object(o) => o.values_mut().for_each(normalise),
        Value::Number(n) => *v = json!(n.as_f64().unwrap()),
        _ => {}
    }
}

fn node(ops: &[Value]) -> Vec<Value> {
    let out = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-agent/tests/swarm-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "swarm peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/swarm-pipeline.json (record with RECORD_SWARM_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[test]
fn rust_matches_node() {
    let ops = ops();
    let mut from_node = Value::Array(node(&ops));
    normalise(&mut from_node);
    for (i, op) in ops.iter().enumerate() {
        let mut got = rust(op);
        normalise(&mut got);
        assert_eq!(got, from_node[i], "op {i} differs from Node: {op}");
    }
    if std::env::var_os("RECORD_SWARM_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        Value::Array(recorded()),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    let recorded = recorded();
    assert_eq!(recorded.len(), ops.len(), "fixture and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        let mut got = rust(op);
        normalise(&mut got);
        assert_eq!(got, recorded[i], "op {i} differs from the fixture: {op}");
    }
}

/// The fixture exercises every status, refusal and edge kind it claims to.
#[test]
fn fixture_is_not_degenerate() {
    let recorded = recorded();
    let text = Value::Array(recorded).to_string();
    for needle in [
        "\"budget\"",
        "\"timeout\"",
        "\"contract_failed\"",
        "\"cancelled\"",
        "\"denied\"",
        "\"provider_error\"",
        "\"tool_error\"",
        "Insufficient token budget",
        "loop_body",
        "loop_done",
        "qa_fail",
        "audit_gate_failed",
        "\"human\"",
        "unbounded cycle",
        "unreachable",
        "Insufficient completed-item evidence",
        "\"exhausted\":true",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}
