//! `spawn_child` behaviour: the gates, fan-out under concurrent siblings,
//! the token-pool cascade, cascaded cancellation, the wall-clock cap and the
//! mapping of child failures onto result statuses (with the one provider
//! retry on the same node).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_agent::AgentError;
use octipus_agent::swarm::{
    ChildError, ChildKind, ChildStatus, LevelDefault, LevelDefaults, SpawnRequest, SwarmNode,
    spawn_child,
};
use octipus_models::{ClassifiedError, FailoverReason, RecoveryAction};
use tokio_util::sync::CancellationToken;

fn req(id: &str, role: &str) -> SpawnRequest {
    SpawnRequest {
        id: id.to_owned(),
        role: role.to_owned(),
        task_brief: format!("do the {role} work"),
    }
}

fn defaults(
    root_tokens: u64,
    agent_tokens: u64,
    root_fan_out: u32,
    wall: Duration,
) -> LevelDefaults {
    let level = |tokens, fan_out| LevelDefault {
        tokens,
        wall,
        fan_out,
        max_pending_detached: 0,
    };
    LevelDefaults {
        root: level(root_tokens, root_fan_out),
        agent: level(agent_tokens, 2),
        subagent: level(agent_tokens / 2, 0),
    }
}

async fn wait_until(what: &str, cond: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_siblings_never_exceed_the_fan_out_cap() {
    let d = defaults(2_000_000, 100_000, 3, Duration::from_mins(1));
    let root = SwarmNode::root("root", "general", &d);
    let gate = CancellationToken::new();
    let active = Arc::new(AtomicU32::new(0));
    let peak = Arc::new(AtomicU32::new(0));
    let refused = Arc::new(AtomicUsize::new(0));

    let tasks: Vec<_> = (0..24)
        .map(|i| {
            let (root, gate, active, peak, refused) = (
                Arc::clone(&root),
                gate.clone(),
                Arc::clone(&active),
                Arc::clone(&peak),
                Arc::clone(&refused),
            );
            tokio::spawn(async move {
                let r = spawn_child(&root, req(&format!("c{i}"), "research"), &d, |child| {
                    let (gate, active, peak) =
                        (gate.clone(), Arc::clone(&active), Arc::clone(&peak));
                    async move {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        gate.cancelled().await;
                        child.record_spend(1_000);
                        active.fetch_sub(1, Ordering::SeqCst);
                        Ok(format!("answer {}", child.id))
                    }
                })
                .await;
                if r.status != ChildStatus::Ok {
                    refused.fetch_add(1, Ordering::SeqCst);
                }
                r
            })
        })
        .collect();

    wait_until("3 running, 21 refused", || {
        active.load(Ordering::SeqCst) == 3 && refused.load(Ordering::SeqCst) == 21
    })
    .await;
    assert_eq!(root.budget().fan_out_used, 3);
    gate.cancel();

    let mut results = Vec::new();
    for t in tasks {
        results.push(t.await.unwrap());
    }
    let ok: Vec<_> = results
        .iter()
        .filter(|r| r.status == ChildStatus::Ok)
        .collect();
    let limited: Vec<_> = results
        .iter()
        .filter(|r| r.status == ChildStatus::ConcurrencyLimit)
        .collect();
    assert_eq!((ok.len(), limited.len()), (3, 21));
    assert_eq!(peak.load(Ordering::SeqCst), 3);
    for r in &ok {
        assert_eq!(
            r.output.as_deref(),
            Some(format!("answer {}", r.node_id).as_str())
        );
        assert_eq!(
            (r.used_tokens, r.kind, r.notes.as_deref()),
            (1_000, ChildKind::Agent, None)
        );
    }
    for r in &limited {
        assert_eq!((r.node_id.as_str(), r.used_tokens), ("", 0));
        assert_eq!(
            r.notes.as_deref(),
            Some(
                "fan-out cap (3) reached: that many children are running at once (not a per-turn limit); wait for one to finish or synthesize with existing results"
            )
        );
    }
    let b = root.budget();
    assert_eq!((b.fan_out_used, b.child_tokens_used), (0, 3_000));

    // The cap bounds children running at once, not spawns per turn.
    let again = spawn_child(&root, req("again", "research"), &d, |_| async {
        Ok(String::new())
    })
    .await;
    assert_eq!(again.status, ChildStatus::Ok);
}

#[tokio::test]
async fn sibling_spend_shrinks_the_next_child_until_the_pool_refuses() {
    // Root pool 100k, reserve ⌈10 %⌉ = 10k, agent default 80k.
    let d = defaults(100_000, 80_000, 6, Duration::from_mins(1));
    let root = SwarmNode::root("root", "general", &d);
    let caps = Arc::new(Mutex::new(Vec::new()));

    for (id, spend) in [("a", 30_000), ("b", 20_000)] {
        let caps = Arc::clone(&caps);
        let r = spawn_child(&root, req(id, "research"), &d, move |child| {
            caps.lock().unwrap().push(child.budget().tokens_cap);
            async move {
                child.record_spend(spend);
                Ok("done".to_owned())
            }
        })
        .await;
        assert_eq!((r.status, r.used_tokens), (ChildStatus::Ok, spend));
    }
    // a: min(80k, 100k − 0 − 10k); b: min(80k, 100k − 30k − 10k).
    assert_eq!(*caps.lock().unwrap(), [80_000, 60_000]);

    // The parent's own spend counts too: 50k children + 36_001 own leaves
    // 13_999 − 10_000 = 3_999, one short of the minimum.
    root.record_spend(36_001);
    let ran = Arc::new(AtomicU32::new(0));
    let ran2 = Arc::clone(&ran);
    let r = spawn_child(&root, req("c", "research"), &d, move |_| {
        ran2.fetch_add(1, Ordering::SeqCst);
        async { Ok(String::new()) }
    })
    .await;
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    assert_eq!(
        (r.status, r.kind, r.node_id.as_str(), r.notes.as_deref()),
        (
            ChildStatus::Budget,
            ChildKind::Agent,
            "",
            Some(
                "Insufficient token budget for child spawn: 3999 available, 4000 minimum required. \
                 Parent is near token exhaustion — finalize with existing results instead of spawning."
            )
        )
    );
    let b = root.budget();
    assert_eq!(
        (b.tokens_used, b.child_tokens_used, b.fan_out_used),
        (86_001, 50_000, 0)
    );
    assert!(b.should_warn());
}

#[tokio::test]
async fn cancel_reaches_every_descendant_and_frees_the_slots() {
    let d = defaults(2_000_000, 100_000, 6, Duration::from_mins(1));
    let root = SwarmNode::root("root", "general", &d);
    let grandchild: Arc<Mutex<Option<Arc<SwarmNode>>>> = Arc::default();
    let parent_a: Arc<Mutex<Option<Arc<SwarmNode>>>> = Arc::default();
    let started = Arc::new(AtomicU32::new(0));

    let (g, pa, st, dd) = (
        Arc::clone(&grandchild),
        Arc::clone(&parent_a),
        Arc::clone(&started),
        d,
    );
    let a = spawn_child(&root, req("a", "research"), &d, move |child| {
        *pa.lock().unwrap() = Some(Arc::clone(&child));
        let (g, st) = (Arc::clone(&g), Arc::clone(&st));
        async move {
            let r = spawn_child(&child, req("a1", "research"), &dd, |gc| {
                *g.lock().unwrap() = Some(Arc::clone(&gc));
                st.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<Result<String, ChildError>>()
            })
            .await;
            Ok(format!("{r:?}"))
        }
    });
    let st = Arc::clone(&started);
    let b = spawn_child(&root, req("b", "coder"), &d, move |_| {
        st.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<Result<String, ChildError>>()
    });
    let stopper = async {
        wait_until("both leaves running", || {
            started.load(Ordering::SeqCst) == 2
        })
        .await;
        assert_eq!(root.budget().fan_out_used, 2);
        root.cancel("user stop");
    };
    let (a, b, ()) = tokio::join!(a, b, stopper);

    for (r, id) in [(&a, "a"), (&b, "b")] {
        assert_eq!(r.status, ChildStatus::Cancelled);
        assert_eq!(r.output, None);
        assert_eq!(
            r.notes.as_deref(),
            Some(format!("Cascaded cancellation at {id}: user stop").as_str())
        );
    }
    let gc = grandchild.lock().unwrap().clone().unwrap();
    assert!(gc.is_cancelled());
    assert_eq!(gc.depth, 2);
    let pa = parent_a.lock().unwrap().clone().unwrap();
    assert_eq!(
        pa.budget().fan_out_used,
        0,
        "grandchild slot freed when a's run was dropped"
    );
    assert_eq!(root.budget().fan_out_used, 0);

    // A spawn under a stopped parent ends cancelled without running.
    let ran = Arc::new(AtomicU32::new(0));
    let ran2 = Arc::clone(&ran);
    let late = spawn_child(&root, req("late", "research"), &d, move |_| {
        let ran2 = Arc::clone(&ran2);
        async move {
            ran2.fetch_add(1, Ordering::SeqCst);
            Ok(String::new())
        }
    })
    .await;
    assert_eq!(late.status, ChildStatus::Cancelled);
    assert_eq!(
        late.notes.as_deref(),
        Some("Cascaded cancellation at late: user stop")
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelling_one_sibling_leaves_the_others_running() {
    let d = defaults(2_000_000, 100_000, 6, Duration::from_mins(1));
    let root = SwarmNode::root("root", "general", &d);
    let gate = CancellationToken::new();
    let nodes: Arc<Mutex<Vec<Arc<SwarmNode>>>> = Arc::default();

    let spawn = |id: &'static str| {
        let (gate, nodes, root) = (gate.clone(), Arc::clone(&nodes), Arc::clone(&root));
        async move {
            spawn_child(&root, req(id, "research"), &d, move |child| {
                nodes.lock().unwrap().push(Arc::clone(&child));
                let gate = gate.clone();
                async move {
                    gate.cancelled().await;
                    Ok(format!("{} done", child.id))
                }
            })
            .await
        }
    };
    let controller = async {
        wait_until("three siblings", || nodes.lock().unwrap().len() == 3).await;
        let victim = nodes
            .lock()
            .unwrap()
            .iter()
            .find(|n| n.id == "y")
            .cloned()
            .unwrap();
        victim.cancel("admin");
        wait_until("victim slot freed", || root.budget().fan_out_used == 2).await;
        gate.cancel();
    };
    let (x, y, z, ()) = tokio::join!(spawn("x"), spawn("y"), spawn("z"), controller);
    assert_eq!(
        (x.status, x.output.as_deref()),
        (ChildStatus::Ok, Some("x done"))
    );
    assert_eq!(
        (z.status, z.output.as_deref()),
        (ChildStatus::Ok, Some("z done"))
    );
    assert_eq!(
        (y.status, y.notes.as_deref()),
        (
            ChildStatus::Cancelled,
            Some("Cascaded cancellation at y: admin")
        )
    );
    assert!(!root.is_cancelled());
}

#[tokio::test]
async fn wall_clock_cap_times_out_and_stops_the_subtree() {
    let d = defaults(2_000_000, 100_000, 6, Duration::from_millis(50));
    let root = SwarmNode::root("root", "general", &d);
    let inner: Arc<Mutex<Option<Arc<SwarmNode>>>> = Arc::default();
    let i2 = Arc::clone(&inner);
    let r = spawn_child(&root, req("slow", "research"), &d, move |child| {
        *i2.lock().unwrap() = Some(Arc::clone(&child));
        async move {
            child.record_spend(777);
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(String::new())
        }
    })
    .await;
    assert_eq!((r.status, r.used_tokens), (ChildStatus::Timeout, 777));
    let notes = r.notes.unwrap();
    let re =
        regex::Regex::new(r"^Child timeout: slow exceeded wall-clock \((\d+)ms / 50ms\)$").unwrap();
    let elapsed: u64 = re.captures(&notes).expect(&notes)[1].parse().unwrap();
    assert!(elapsed >= 50, "{notes}");
    let child = inner.lock().unwrap().clone().unwrap();
    assert!(child.is_cancelled());
    let b = root.budget();
    assert_eq!((b.fan_out_used, b.child_tokens_used), (0, 777));
}

/// Runs `errors` in order on one node; `Ok("recovered")` once they run out.
async fn run_errors(errors: Vec<ChildError>) -> (octipus_agent::swarm::ChildResult, u32) {
    let d = defaults(2_000_000, 100_000, 6, Duration::from_mins(1));
    let root = SwarmNode::root("root", "general", &d);
    let calls = Arc::new(AtomicU32::new(0));
    let queue = Arc::new(Mutex::new(errors));
    let c2 = Arc::clone(&calls);
    let r = spawn_child(&root, req("e", "research"), &d, move |_| {
        c2.fetch_add(1, Ordering::SeqCst);
        let next = {
            let mut q = queue.lock().unwrap();
            (!q.is_empty()).then(|| q.remove(0))
        };
        async move { next.map_or_else(|| Ok("recovered".to_owned()), Err) }
    })
    .await;
    (r, calls.load(Ordering::SeqCst))
}

fn classified(reason: FailoverReason, message: &str) -> ChildError {
    ChildError::Classified(ClassifiedError::new(
        reason,
        RecoveryAction::RetryBackoff,
        message,
    ))
}

#[tokio::test]
async fn failures_map_to_statuses_with_one_provider_retry() {
    let rate = || classified(FailoverReason::RateLimit, "Rate limit reached");

    let (r, calls) = run_errors(vec![rate()]).await;
    assert_eq!(
        (r.status, r.output.as_deref(), calls),
        (ChildStatus::Ok, Some("recovered"), 2)
    );

    let (r, calls) = run_errors(vec![rate(), rate()]).await;
    assert_eq!(
        (r.status, r.notes.as_deref(), calls),
        (ChildStatus::ProviderError, Some("Rate limit reached"), 2)
    );

    // A provider quota is final: no retry.
    let (r, calls) = run_errors(vec![classified(
        FailoverReason::QuotaExhausted,
        "insufficient_quota",
    )])
    .await;
    assert_eq!((r.status, calls), (ChildStatus::ProviderError, 1));

    let budget = ChildError::from_agent(
        "e",
        AgentError::BudgetExceeded {
            used: 90,
            projected: 120,
            cap: 100,
        },
    );
    let (r, calls) = run_errors(vec![budget]).await;
    assert_eq!((r.status, calls), (ChildStatus::Budget, 1));
    assert!(r.notes.unwrap().starts_with(
        "Next model call would exceed the token budget for e: 90 spent, 120 projected, limit 100. This is a run"
    ));

    let drift = ChildError::Drift {
        agent_id: "e".into(),
        consecutive: 5,
        brief_summary: "x".into(),
    };
    let cases = [
        (drift, ChildStatus::ContractFailed),
        (
            ChildError::Other("Permission denied for shell".into()),
            ChildStatus::Denied,
        ),
        (ChildError::Other("boom".into()), ChildStatus::ToolError),
        (
            ChildError::Quota("Daily token quota exceeded".into()),
            ChildStatus::Budget,
        ),
        (
            ChildError::Cascaded {
                agent_id: "e".into(),
                reason: None,
            },
            ChildStatus::Cancelled,
        ),
        (
            ChildError::from_agent(
                "e",
                AgentError::Model(ClassifiedError::new(
                    FailoverReason::AuthFailed,
                    RecoveryAction::RotateCredential,
                    "bad key",
                )),
            ),
            ChildStatus::ToolError,
        ),
    ];
    for (err, status) in cases {
        let message = err.to_string();
        let (r, calls) = run_errors(vec![err]).await;
        assert_eq!(
            (r.status, r.notes.as_deref(), calls),
            (status, Some(message.as_str()), 1)
        );
        assert_eq!(r.status.node_status(), status.as_str());
    }
    assert_eq!(ChildStatus::Ok.node_status(), "completed");
}

#[tokio::test]
async fn gates_refuse_before_any_reservation() {
    let d = LevelDefaults::default();
    let root = SwarmNode::root("root", "general", &d);
    let deny = |r: &octipus_agent::swarm::ChildResult| {
        (r.status, r.kind, r.node_id.clone(), r.notes.clone())
    };

    let same = spawn_child(&root, req("s", "general"), &d, |_| async {
        Ok(String::new())
    })
    .await;
    assert_eq!(
        deny(&same),
        (
            ChildStatus::Denied,
            ChildKind::Agent,
            String::new(),
            Some(
                "spawn_child refused: child role 'general' equals parent role 'general'. You ARE the expert for 'general' — synthesize directly instead of delegating to yourself."
                    .into()
            )
        )
    );

    let mut bad = req("b", "research");
    bad.task_brief = "please run rm -rf / now".into();
    let blocked = spawn_child(&root, bad, &d, |_| async { Ok(String::new()) }).await;
    assert_eq!(blocked.status, ChildStatus::Denied);
    assert!(blocked.notes.unwrap().starts_with(
        "spawn_child refused: taskBrief blocked by input guard (command_injection): "
    ));
    assert_eq!(root.budget().fan_out_used, 0);

    // depth 1 → 2: same role allowed (per-datapoint fan-out); depth 2 is a leaf.
    let d2 = d;
    let r = spawn_child(
        &root,
        req("agent", "research"),
        &d,
        move |agent| async move {
            let sub = spawn_child(&agent, req("sub", "research"), &d2, |leaf| async move {
                let r = spawn_child(&leaf, req("deeper", "coder"), &d2, |_| async {
                    Ok(String::new())
                })
                .await;
                Ok(format!("{:?}|{}", r.status, r.notes.unwrap_or_default()))
            })
            .await;
            assert_eq!(sub.kind, ChildKind::Subagent);
            Ok(sub.output.unwrap_or_default())
        },
    )
    .await;
    assert_eq!(
        r.output.as_deref(),
        Some(
            "Denied|spawn_child is not available at depth 2 (hard leaf — Subagent cannot spawn children)."
        )
    );
}

#[tokio::test]
async fn stopped_parent_never_builds_the_worker() {
    let d = defaults(2_000_000, 100_000, 3, Duration::from_mins(1));
    let root = SwarmNode::root("root", "general", &d);
    root.cancel("user stop");
    let calls = Arc::new(AtomicU32::new(0));
    let c2 = Arc::clone(&calls);
    let r = spawn_child(&root, req("late", "research"), &d, move |_| {
        c2.fetch_add(1, Ordering::SeqCst);
        async { Ok("ran".to_owned()) }
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0, "worker factory invoked");
    assert_eq!((r.status, r.output), (ChildStatus::Cancelled, None));
    assert_eq!(root.budget().fan_out_used, 0);
}
