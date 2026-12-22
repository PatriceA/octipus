//! Collect waits must suspend a live wall-cap timer, including cancellation.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use octipus_agent::swarm::{
    ChildKind, ChildResult, ChildStatus, DetachedChildren, PendingInfo, SpawnRequest, SwarmConfig,
    SwarmNode, spawn_child,
};

fn pending_child() -> (Arc<SwarmNode>, DetachedChildren) {
    let root = SwarmNode::root(
        "collect-clock",
        "general",
        &SwarmConfig::default().level_defaults,
    );
    let children = DetachedChildren::new(Arc::clone(&root));
    children
        .detach("pending", PendingInfo::default(), 1, std::future::pending())
        .unwrap();
    (root, children)
}

#[tokio::test(start_paused = true)]
async fn collect_wait_suspends_an_already_running_wall_cap() {
    let (root, children) = pending_child();
    let cap = Duration::from_secs(10);
    let expiry = root.clock().expired(cap);
    tokio::pin!(expiry);
    assert!(futures_util::poll!(&mut expiry).is_pending());
    tokio::time::advance(Duration::from_secs(3)).await;
    let collect = children.collect_all(Duration::from_mins(1));
    tokio::pin!(collect);
    assert!(futures_util::poll!(&mut collect).is_pending());
    tokio::time::advance(Duration::from_secs(20)).await;
    assert!(futures_util::poll!(&mut expiry).is_pending());
    assert_eq!(root.clock().active(), Duration::from_secs(3));
    children.interrupt_waits();
    assert_eq!(collect.await.len(), 1);
    assert_eq!(children.count(), 1);
    assert!(!root.clock().is_paused());
    tokio::time::advance(Duration::from_secs(6)).await;
    assert!(futures_util::poll!(&mut expiry).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(futures_util::poll!(&mut expiry).is_ready());
}

#[tokio::test(start_paused = true)]
async fn dropped_collect_resumes_parent_without_charging_wait() {
    let (root, children) = pending_child();
    tokio::time::advance(Duration::from_secs(2)).await;
    {
        let collect = children.collect_all(Duration::from_mins(1));
        tokio::pin!(collect);
        assert!(futures_util::poll!(&mut collect).is_pending());
        tokio::time::advance(Duration::from_secs(20)).await;
    }
    assert!(!root.clock().is_paused());
    assert_eq!(root.clock().active(), Duration::from_secs(2));
    assert_eq!(children.count(), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(root.clock().active(), Duration::from_secs(3));
}

#[tokio::test(start_paused = true)]
async fn zero_timeout_keeps_child_pending_and_empty_collect_keeps_clock_running() {
    let (root, children) = pending_child();
    let results = children.collect_all(Duration::ZERO).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, ChildStatus::Timeout);
    assert_eq!(children.count(), 1);
    assert!(!root.clock().is_paused());
    children.cancel_all("test cleanup");
    assert!(children.collect_all(Duration::ZERO).await.is_empty());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(root.clock().active(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn overlapping_approval_and_collect_pause_count_wait_only_once() {
    let (root, children) = pending_child();
    let approval = root.clock().pause();
    {
        let collect = children.collect_all(Duration::from_mins(1));
        tokio::pin!(collect);
        assert!(futures_util::poll!(&mut collect).is_pending());
        tokio::time::advance(Duration::from_secs(20)).await;
    }
    assert!(root.clock().is_paused());
    tokio::time::advance(Duration::from_secs(10)).await;
    drop(approval);
    assert_eq!(root.clock().active(), Duration::ZERO);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(root.clock().active(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn fake_worker_can_collect_past_its_wall_cap_then_resume_work() {
    let mut levels = SwarmConfig::default().level_defaults;
    levels.agent.wall = Duration::from_secs(10);
    let root = SwarmNode::root("runtime", "general", &levels);
    let result = spawn_child(
        &root,
        SpawnRequest {
            id: "worker".into(),
            role: "research".into(),
            task_brief: "collect then work".into(),
        },
        &levels,
        |node| async move {
            let children = DetachedChildren::new(Arc::clone(&node));
            children
                .detach("background", PendingInfo::default(), 1, async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    ChildResult::new(
                        "background".into(),
                        ChildKind::Subagent,
                        ChildStatus::Ok,
                        Some("collected".into()),
                        0,
                        None,
                    )
                })
                .unwrap();
            let collected = children.collect_all(Duration::from_mins(1)).await;
            assert_eq!(collected[0].status, ChildStatus::Ok);
            assert_eq!(node.clock().active(), Duration::ZERO);
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok("finished after collection".into())
        },
    )
    .await;
    assert_eq!(result.status, ChildStatus::Ok, "{:?}", result.notes);
    assert_eq!(result.output.as_deref(), Some("finished after collection"));
}

#[tokio::test]
#[ignore = "observational benchmark; no machine-dependent latency threshold"]
async fn detach_collect_benchmark() {
    let root = SwarmNode::root(
        "benchmark",
        "general",
        &SwarmConfig::default().level_defaults,
    );
    let children = DetachedChildren::new(root);
    let started = std::time::Instant::now();
    for _ in 0..1_000 {
        children
            .detach("child", PendingInfo::default(), 1, async {
                ChildResult::new(
                    "child".into(),
                    ChildKind::Subagent,
                    ChildStatus::Ok,
                    Some("done".into()),
                    0,
                    None,
                )
            })
            .unwrap();
        let results = children.collect_all(Duration::from_secs(10)).await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, ChildStatus::Ok);
        assert_eq!(children.count(), 0);
    }
    eprintln!(
        "1000 isolated detach/collect cycles: {:?}",
        started.elapsed()
    );
}

#[tokio::test(start_paused = true)]
async fn collect_returns_children_in_registration_order() {
    let (_root, children) = pending_child();
    for id in ["zz", "aa"] {
        children
            .detach(id, PendingInfo::default(), 3, std::future::pending())
            .unwrap();
    }
    let ids: Vec<_> = children
        .collect_all(Duration::ZERO)
        .await
        .into_iter()
        .map(|r| r.node_id)
        .collect();
    assert_eq!(ids, ["pending", "zz", "aa"]);
    children.cancel_all("test cleanup");
}
