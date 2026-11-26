//! Lifecycle and boundary checks through the public swarm/pipeline APIs.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use octipus_agent::pipeline::{
    BudgetItem, NodeOutcome, Stage, compile_template_to_graph, is_retry_exhausted, pipeline_budget,
    route_exhausted, select_edge, validate_graph,
};
use octipus_agent::swarm::{
    ChildError, ChildStatus, LevelDefaults, SpawnRequest, SwarmNode, spawn_child,
};
use tokio::sync::oneshot;

fn request(id: &str) -> SpawnRequest {
    SpawnRequest {
        id: id.into(),
        role: "research".into(),
        task_brief: "Check local library behaviour".into(),
    }
}

#[tokio::test]
async fn dropping_a_running_spawn_settles_monotonic_spend_and_releases_its_slot() {
    let mut defaults = LevelDefaults::default();
    defaults.root.tokens = 20_000;
    defaults.root.fan_out = 1;
    let root = SwarmNode::root("root", "general", &defaults);
    let (started, ready) = oneshot::channel();
    let task_root = Arc::clone(&root);
    let task = tokio::spawn(async move {
        let mut started = Some(started);
        spawn_child(&task_root, request("aborted"), &defaults, |child| {
            child.record_spend(8_000);
            child.record_spend(7_000);
            started.take().unwrap().send(()).unwrap();
            std::future::pending::<Result<String, ChildError>>()
        })
        .await
    });
    ready.await.unwrap();
    assert_eq!(root.budget().fan_out_used, 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(root.budget().fan_out_used, 0);
    assert_eq!(root.budget().child_tokens_used, 8_000);

    // A fresh child gets 20k - 8k spent - 2k reserve, not a stale pool.
    let next = spawn_child(&root, request("next"), &defaults, |child| async move {
        assert_eq!(child.budget().tokens_cap, 10_000);
        child.record_spend(6_001);
        Ok("done".into())
    })
    .await;
    assert_eq!(next.status, ChildStatus::Ok);
    let refused = spawn_child(&root, request("refused"), &defaults, |_| async {
        panic!("exhausted pool must refuse before invoking worker")
    })
    .await;
    assert_eq!(refused.status, ChildStatus::Budget);
    assert_eq!(root.budget().child_tokens_used, 14_001);
    assert_eq!(root.budget().fan_out_used, 0);
}

#[tokio::test]
async fn provider_retry_reuses_node_and_settles_cumulative_spend_once() {
    let defaults = LevelDefaults::default();
    let root = SwarmNode::root("root", "general", &defaults);
    let mut first = None;
    let mut calls = 0;
    let result = spawn_child(&root, request("retry"), &defaults, |child| {
        calls += 1;
        assert_eq!(root.budget().fan_out_used, 1);
        if let Some(first) = &first {
            assert!(Arc::ptr_eq(first, &child));
            assert_eq!(child.own_spend(), 1_200);
        } else {
            first = Some(Arc::clone(&child));
        }
        let attempt = calls;
        async move {
            if attempt == 1 {
                child.record_spend(1_200);
                Err(ChildError::Other("provider overloaded".into()))
            } else {
                child.record_spend(4_200);
                Ok("recovered".into())
            }
        }
    })
    .await;
    assert_eq!(calls, 2);
    assert_eq!(result.status, ChildStatus::Ok);
    assert_eq!(result.used_tokens, 4_200);
    assert_eq!(result.output.as_deref(), Some("recovered"));
    assert_eq!(root.budget().child_tokens_used, 4_200);
    assert_eq!(root.budget().fan_out_used, 0);
}

#[tokio::test]
async fn failed_children_charge_spend_and_release_slots_for_every_final_status() {
    let defaults = LevelDefaults::default();
    let root = SwarmNode::root("root", "general", &defaults);
    let cases = [
        (
            ChildError::Other("tool broke".into()),
            ChildStatus::ToolError,
        ),
        (
            ChildError::Other("Permission denied".into()),
            ChildStatus::Denied,
        ),
        (
            ChildError::Quota("Daily token quota exceeded".into()),
            ChildStatus::Budget,
        ),
        (ChildError::Abort("stopped".into()), ChildStatus::Cancelled),
        (
            ChildError::Other("provider overloaded".into()),
            ChildStatus::ProviderError,
        ),
    ];
    for (index, (error, status)) in cases.into_iter().enumerate() {
        let mut calls = 0;
        let result = spawn_child(&root, request("failed"), &defaults, |child| {
            calls += 1;
            child.record_spend(123);
            let error = error.clone();
            async move { Err(error) }
        })
        .await;
        assert_eq!(result.status, status);
        assert_eq!(result.used_tokens, 123);
        assert_eq!(result.output, None);
        assert_eq!(
            calls,
            if status == ChildStatus::ProviderError {
                2
            } else {
                1
            }
        );
        assert_eq!(root.budget().child_tokens_used, 123 * (index as u64 + 1));
        assert_eq!(root.budget().fan_out_used, 0);
    }
}

#[tokio::test]
async fn rounded_reserve_accepts_exact_minimum_and_rejects_one_token_less() {
    let mut defaults = LevelDefaults::default();
    defaults.root.tokens = 10_001; // ceil(10%) = 1001, not 1000.
    for (spent, expected) in [(5_000, ChildStatus::Ok), (5_001, ChildStatus::Budget)] {
        let root = SwarmNode::root("root", "general", &defaults);
        root.record_spend(spent);
        let result = spawn_child(&root, request("boundary"), &defaults, |child| async move {
            assert_eq!(child.budget().tokens_cap, 4_000);
            Ok("minimum admitted".into())
        })
        .await;
        assert_eq!(result.status, expected);
        assert_eq!(root.budget().fan_out_used, 0);
    }
}

#[test]
fn compiled_loop_keeps_retries_inside_body_and_counts_edges_independently() {
    let graph = compile_template_to_graph(&[
        Stage {
            name: "prepare".into(),
            ..Stage::default()
        },
        Stage {
            name: "work".into(),
            loop_over_plan: true,
            ..Stage::default()
        },
        Stage {
            name: "QA".into(),
            stage_type: Some("qa_validation".into()),
            loop_over_plan: true,
            retry_target_stage: Some(0),
            max_retries: Some(1),
        },
        Stage {
            name: "finish".into(),
            ..Stage::default()
        },
    ]);
    assert!(validate_graph(&graph).is_empty());
    let mut traversals = HashMap::new();
    let retry = select_edge(&graph, "n2", NodeOutcome::QaFail, &traversals).unwrap();
    assert_eq!(retry.to, "n1", "retry target cannot escape loop body");
    traversals.insert(retry.id(), 1);
    assert!(is_retry_exhausted(&graph, "n2", &traversals));
    assert!(route_exhausted(
        &graph,
        "n2",
        NodeOutcome::QaFail,
        &traversals
    ));
    assert!(select_edge(&graph, "n2", NodeOutcome::QaFail, &traversals).is_none());
    assert_eq!(
        select_edge(&graph, "n2", NodeOutcome::AuditGateFailed, &traversals)
            .unwrap()
            .to,
        "n2"
    );
    assert_eq!(
        select_edge(&graph, "n2", NodeOutcome::QaPass, &traversals)
            .unwrap()
            .to,
        "loop1"
    );
    assert_eq!(
        select_edge(&graph, "loop1", NodeOutcome::LoopDone, &traversals)
            .unwrap()
            .to,
        "n3"
    );
    assert!(!route_exhausted(
        &graph,
        "missing",
        NodeOutcome::Error,
        &traversals
    ));
}

#[test]
fn pipeline_projection_uses_only_completed_items_with_recorded_spend() {
    let items: Vec<_> = [
        ("done", "done"),
        ("missing", "done"),
        ("skip", "skipped"),
        ("pending", "pending"),
    ]
    .into_iter()
    .map(|(id, status)| BudgetItem {
        id: id.into(),
        status: status.into(),
    })
    .collect();
    let by_item = HashMap::from([
        ("done".into(), 20.0),
        ("skip".into(), 9_000.0),
        ("pending".into(), 8_000.0),
    ]);
    let budget = pipeline_budget(Some(100.0), 1_000.0, &[Some(80.0), None], &items, &by_item);
    assert_eq!(budget.remaining_items, 1);
    assert_eq!(budget.projected_remaining_tokens, Some(20.0));
    assert!(budget.warning);
    assert!(!budget.exhausted);
    assert!(!budget.projection_exceeds_pool, "equal pool is allowed");
    let exhausted = pipeline_budget(Some(100.0), 1_000.0, &[Some(100.0)], &items, &by_item);
    assert!(exhausted.exhausted);
    assert!(exhausted.projection_exceeds_pool);
    let unlimited = pipeline_budget(Some(0.0), 1_000.0, &[Some(100.0)], &items, &by_item);
    assert_eq!(unlimited.percent, None);
    assert!(!unlimited.exhausted);
    assert!(!unlimited.warning);
    assert!(!unlimited.projection_exceeds_pool);
}

#[tokio::test]
async fn benchmark_sequential_spawn_settlement_without_timing_threshold() {
    let defaults = LevelDefaults::default();
    let root = SwarmNode::root("root", "general", &defaults);
    let started = Instant::now();
    for index in 0..1_000 {
        let result = spawn_child(
            &root,
            request(&format!("c{index}")),
            &defaults,
            |child| async move {
                child.record_spend(1);
                Ok("done".into())
            },
        )
        .await;
        assert_eq!(result.status, ChildStatus::Ok);
    }
    eprintln!(
        "1000 sequential spawn/settle operations: {:?}",
        started.elapsed()
    );
    assert_eq!(root.budget().child_tokens_used, 1_000);
    assert_eq!(root.budget().fan_out_used, 0);
}
