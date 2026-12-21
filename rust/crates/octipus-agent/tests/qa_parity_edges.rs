//! Regression boundaries for the agents/chat cutover's events and collect order.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use octipus_agent::swarm::{
    ChildKind, ChildResult, ChildStatus, DetachedChildren, PendingInfo, SwarmConfig, SwarmNode,
};
use octipus_agent::tool_events::{call_snapshot, completion, observed, parallel_spawns};
use octipus_models::ToolCall;
use serde_json::{Value, json};

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "qa-call".into(),
        name: name.into(),
        arguments,
    }
}

#[test]
fn empty_success_and_failure_have_distinct_wire_shapes() {
    let c = call("filesystem__read_file", json!({}));
    let success = completion(&c, "general", &Ok(String::new()), 0);
    assert_eq!(success["status"], "ok");
    assert_eq!(success["durationMs"], 0);
    assert_eq!(success["resultPreview"], "");
    assert_eq!(success["result"], json!({"kind": "empty"}));
    assert_eq!(success["title"], "Used read_file");
    assert!(success.get("input").is_none());
    assert!(success.get("error").is_none());

    let failure = completion(&c, "general", &Err("missing file".into()), 99);
    assert_eq!(failure["status"], "error");
    assert_eq!(failure["error"], "missing file");
    for absent in ["durationMs", "resultPreview", "result"] {
        assert!(failure.get(absent).is_none(), "{absent}: {failure}");
    }
    assert_eq!(
        observed(&c, &Err(String::new())),
        json!({"toolCallId": "qa-call", "result": null, "error": ""})
    );
}

#[test]
fn preview_and_observation_cut_only_above_their_exact_limits() {
    let c = call("echo", json!({}));
    for size in [199, 200, 201, 1999, 2000, 2001, 2400, 2401] {
        // BMP text exercises byte boundaries without introducing surrogate halves.
        let text = "é".repeat(size);
        let out = completion(&c, "general", &Ok(text.clone()), 1);
        let preview = if size <= 200 {
            text.clone()
        } else {
            format!("{}...", "é".repeat(197))
        };
        assert_eq!(out["resultPreview"], preview, "size {size}");
        assert_eq!(out["result"]["truncated"], size > 2000);
        let rendered = if size <= 2000 {
            text.clone()
        } else {
            format!("{}…", "é".repeat(1999))
        };
        assert_eq!(out["result"]["text"], rendered, "size {size}");
        let observation = if size <= 2400 {
            text.clone()
        } else {
            format!("{}… [1 more chars]", "é".repeat(2400))
        };
        assert_eq!(observed(&c, &Ok(text.clone()))["result"], observation);
        let error = observed(&c, &Err(text));
        assert_eq!(error["result"], Value::Null);
        assert_eq!(error["error"], observation);
    }
}

#[test]
fn malformed_groups_cannot_join_a_parallel_spawn_batch() {
    let mut calls: Vec<_> = [Value::Null, json!(false), json!(7), json!([]), json!({})]
        .into_iter()
        .map(|group| call("spawn_child", json!({"parallelGroup": group})))
        .collect();
    calls.extend([
        call("spawn_child", json!({})),
        call("spawn_child", json!({"parallelGroup": " \t\n"})),
        call("other__spawn_child", json!({"parallelGroup": "a"})),
        call("collect_children", json!({"parallelGroup": "a"})),
        call("spawn_child", json!({"parallelGroup": "alone"})),
    ]);
    assert!(parallel_spawns(&calls).is_empty());
    calls.extend([
        call("spawn_child", json!({"parallelGroup": "a"})),
        call("spawn_child", json!({"parallelGroup": "b"})),
        call("spawn_child", json!({"parallelGroup": " a "})),
        call("spawn_child", json!({"parallelGroup": "b"})),
        call("spawn_child", json!({"parallelGroup": "a"})),
        call("spawn_child", json!({"parallelGroup": "a"})),
        call("spawn_child", json!({"parallelGroup": "a"})),
    ]);
    assert_eq!(parallel_spawns(&calls), [10, 11, 12, 13, 14, 15]);
    assert_eq!(parallel_spawns(&calls), [10, 11, 12, 13, 14, 15]);
    assert!(parallel_spawns(&[]).is_empty());
}

#[tokio::test(start_paused = true)]
async fn settled_children_keep_registration_order_across_reverse_completion_and_failure() {
    let root = SwarmNode::root(
        "qa-order",
        "general",
        &SwarmConfig::default().level_defaults,
    );
    let children = DetachedChildren::new(Arc::clone(&root));
    let finished = Arc::new(Mutex::new(Vec::new()));
    for (id, delay, status) in [
        ("zz", 3, ChildStatus::Ok),
        ("aa", 2, ChildStatus::ProviderError),
        ("mm", 1, ChildStatus::Ok),
    ] {
        let finished = Arc::clone(&finished);
        children
            .detach(id, PendingInfo::default(), 3, async move {
                tokio::time::sleep(Duration::from_secs(delay)).await;
                finished.lock().unwrap().push(id);
                ChildResult::new(
                    id.into(),
                    ChildKind::Subagent,
                    status,
                    (status == ChildStatus::Ok).then(|| id.to_owned()),
                    delay,
                    (status != ChildStatus::Ok).then(|| "provider failed".to_owned()),
                )
            })
            .unwrap();
    }
    let results = children.collect_all(Duration::from_secs(10)).await;
    assert_eq!(*finished.lock().unwrap(), ["mm", "aa", "zz"]);
    assert_eq!(
        results
            .iter()
            .map(|r| r.node_id.as_str())
            .collect::<Vec<_>>(),
        ["zz", "aa", "mm"]
    );
    assert_eq!(results[1].status, ChildStatus::ProviderError);
    assert_eq!(results[1].notes.as_deref(), Some("provider failed"));
    assert!(results[1].output.is_none());
    assert_eq!(children.count(), 0);
    assert!(children.collect_all(Duration::ZERO).await.is_empty());
    assert!(!root.clock().is_paused());
    assert_eq!(root.clock().active(), Duration::ZERO);
}

#[test]
fn event_rendering_benchmark_keeps_calls_isolated() {
    let started = Instant::now();
    for index in 0..1000 {
        let mut c = call("echo", json!({"index": index}));
        c.id = format!("call-{index}");
        let text = format!("result-{index}");
        assert_eq!(call_snapshot(&c)["id"], c.id);
        assert_eq!(
            completion(&c, "general", &Ok(text.clone()), 0)["toolCallId"],
            c.id
        );
        assert_eq!(observed(&c, &Ok(text))["toolCallId"], c.id);
    }
    eprintln!(
        "1000 isolated event rendering cycles: {:?}",
        started.elapsed()
    );
}
