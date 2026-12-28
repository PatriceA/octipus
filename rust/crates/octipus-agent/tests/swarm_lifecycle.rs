//! Swarm lifecycle against an in-memory store and fake workers: live level
//! defaults reaching `spawn_child`, active-clock pauses (approvals, awaited
//! and collected children), detach / collect / steer, settle-once on
//! cancel, failure and a dropped spawn, unrecorded spawns, the ledger
//! reconcile and the orphan reaper's liveness gate.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    Activity, AttemptOutcome, CallGraph, ChildError, ChildKind, ChildResult, ChildStatus,
    DetachedChildren, LedgerEvent, LedgerRow, ModelChoice, NewNode, NodeUpdate, PendingInfo,
    Persist, Route, Routing, SPAWN_DROPPED, Scorer, SpawnBrief, SpawnMode, SpawnPolicy,
    SpawnReason, SpawnRequest, StoreError, SwarmConfig, SwarmEvent, SwarmEvents, SwarmLedger,
    SwarmNode, SwarmStore, Workers, WorktreeSweep, effective_scorers, reap_orphaned_swarm_nodes,
    spawn_child, spawn_child_routed, spawn_child_with, start_at_boot,
};
use serde_json::{Value, json};

// ── In-memory store ───────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Row {
    node: NewNode,
    status: String,
    error: Option<String>,
    collected: bool,
    created: Instant,
    updates: usize,
}

#[derive(Default)]
struct Mem {
    rows: Mutex<HashMap<String, Row>>,
    events: Mutex<Vec<(String, LedgerRow)>>,
    fail_create: bool,
    fail_spawn_event: bool,
    /// One write (`create_node`, `spawn_event`, `update_status`,
    /// `terminal_event`, `mark_collected`) that never completes, once; `reached` fires on it.
    hang_on: Mutex<Option<&'static str>>,
    reached: tokio::sync::Notify,
}

fn never<'a, T: Send + 'a>() -> BoxFuture<'a, Result<T, StoreError>> {
    Box::pin(std::future::pending())
}

impl Mem {
    fn hanging(op: &'static str) -> Self {
        Self {
            hang_on: Mutex::new(Some(op)),
            ..Self::default()
        }
    }
    fn hang(&self, op: &str) -> bool {
        let mut h = self.hang_on.lock().unwrap();
        if *h == Some(op) {
            *h = None;
            self.reached.notify_one();
            return true;
        }
        false
    }
    fn row(&self, id: &str) -> Row {
        self.rows.lock().unwrap()[id].clone()
    }
    fn terminal_events(&self, id: &str) -> Vec<LedgerEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, e)| e.node_id == id && e.event != LedgerEvent::Spawn)
            .map(|(_, e)| e.event)
            .collect()
    }
}

fn ok<'a, T: Send + 'a>(v: T) -> BoxFuture<'a, Result<T, StoreError>> {
    Box::pin(async move { Ok(v) })
}

impl SwarmStore for Mem {
    fn create_node<'a>(&'a self, n: &'a NewNode) -> BoxFuture<'a, Result<(), StoreError>> {
        if self.fail_create {
            return Box::pin(async { Err("db down".to_owned()) });
        }
        if self.hang("create_node") {
            return never();
        }
        self.rows.lock().unwrap().insert(
            n.id.clone(),
            Row {
                node: n.clone(),
                status: "running".into(),
                error: None,
                collected: false,
                created: Instant::now(),
                updates: 0,
            },
        );
        ok(())
    }
    fn update_status<'a>(
        &'a self,
        id: &'a str,
        u: &'a NodeUpdate,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        if self.hang("update_status") {
            return never();
        }
        if let Some(r) = self.rows.lock().unwrap().get_mut(id) {
            u.status.clone_into(&mut r.status);
            r.error.clone_from(&u.error);
            r.updates += 1;
        }
        ok(())
    }
    fn cancel_if_running<'a>(
        &'a self,
        id: &'a str,
        error: &'a str,
    ) -> BoxFuture<'a, Result<bool, StoreError>> {
        let mut rows = self.rows.lock().unwrap();
        let flipped = match rows.get_mut(id) {
            Some(r) if r.status == "running" => {
                r.status = "cancelled".into();
                r.error = Some(error.to_owned());
                r.updates += 1;
                true
            }
            _ => false,
        };
        ok(flipped)
    }
    fn cancel_nodes<'a>(
        &'a self,
        ids: &'a [String],
        error: &'a str,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        for id in ids {
            if let Some(r) = self.rows.lock().unwrap().get_mut(id) {
                r.status = "cancelled".into();
                r.error = Some(error.to_owned());
            }
        }
        ok(())
    }
    fn mark_collected<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), StoreError>> {
        if self.hang("mark_collected") {
            return never();
        }
        if let Some(r) = self.rows.lock().unwrap().get_mut(id) {
            r.collected = true;
        }
        ok(())
    }
    fn find_running_older_than(
        &self,
        older_than: Duration,
    ) -> BoxFuture<'_, Result<Vec<String>, StoreError>> {
        let mut ids: Vec<String> = self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.status == "running" && r.created.elapsed() > older_than)
            .map(|r| r.node.id.clone())
            .collect();
        ids.sort();
        ok(ids)
    }
    fn reap_uncollected_detached(
        &self,
    ) -> BoxFuture<'_, Result<Vec<(String, Option<String>)>, StoreError>> {
        let mut rows = self.rows.lock().unwrap();
        let terminal: Vec<String> = rows
            .values()
            .filter(|r| r.status != "running" && r.status != "contract_failed")
            .map(|r| r.node.id.clone())
            .collect();
        let mut out = Vec::new();
        for r in rows.values_mut() {
            let parent_done = r
                .node
                .parent_node_id
                .as_ref()
                .is_some_and(|p| terminal.contains(p));
            if r.node.spawn_mode == SpawnMode::Detach && r.status == "running" && parent_done {
                r.status = "cancelled".into();
                r.error = Some("detached_parent_terminated_without_collect".into());
                out.push((r.node.id.clone(), r.node.parent_node_id.clone()));
            }
        }
        ok(out)
    }
    fn append_event<'a>(
        &'a self,
        root: &'a str,
        node: &'a str,
        parent: Option<&'a str>,
        event: LedgerEvent,
        payload: Option<Value>,
    ) -> BoxFuture<'a, Result<i64, StoreError>> {
        if self.fail_spawn_event && event == LedgerEvent::Spawn {
            return Box::pin(async { Err("ledger down".to_owned()) });
        }
        let op = if event == LedgerEvent::Spawn {
            "spawn_event"
        } else {
            "terminal_event"
        };
        if self.hang(op) {
            return never();
        }
        let mut ev = self.events.lock().unwrap();
        let seq = i64::try_from(ev.len()).unwrap() + 1;
        ev.push((
            root.to_owned(),
            LedgerRow {
                seq,
                node_id: node.to_owned(),
                parent_node_id: parent.map(str::to_owned),
                event,
                payload,
                created_at_ms: 0,
            },
        ));
        ok(seq)
    }
    fn events_by_root<'a>(
        &'a self,
        root: &'a str,
    ) -> BoxFuture<'a, Result<Vec<LedgerRow>, StoreError>> {
        let rows = self
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| r == root)
            .map(|(_, e)| e.clone())
            .collect();
        ok(rows)
    }
    fn roots_with_incomplete(&self) -> BoxFuture<'_, Result<Vec<String>, StoreError>> {
        let ev = self.events.lock().unwrap();
        let mut roots: Vec<String> = ev
            .iter()
            .filter(|(root, e)| {
                e.event == LedgerEvent::Spawn
                    && !ev.iter().any(|(r2, t)| {
                        r2 == root && t.node_id == e.node_id && t.event != LedgerEvent::Spawn
                    })
            })
            .map(|(r, _)| r.clone())
            .collect();
        roots.sort();
        roots.dedup();
        ok(roots)
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<SwarmEvent>>);

impl SwarmEvents for Events {
    fn publish(&self, event: SwarmEvent) {
        self.0.lock().unwrap().push(event);
    }
}

const ROOT_SESSION: &str = "00000000-0000-4000-8000-000000000001";

fn persist<'a>(store: &'a Arc<dyn SwarmStore>, events: &'a Events) -> Persist<'a> {
    Persist {
        store,
        root_session_id: ROOT_SESSION,
        user_id: Some("alice"),
        workspace_id: None,
        model: "fake/model",
        planned: false,
        events: Some(events),
    }
}

fn req(id: &str, brief: &str) -> SpawnRequest {
    SpawnRequest {
        id: id.into(),
        role: "research".into(),
        task_brief: brief.into(),
    }
}

fn config(rows: &[(&str, Value)]) -> SwarmConfig {
    SwarmConfig::from_settings(
        &rows
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    )
}

// ── Level defaults reach spawn_child ─────────────────────────────────

#[tokio::test]
async fn configured_level_defaults_reach_spawn_child() {
    let cfg = config(&[
        ("swarm.levelDefaults.root.tokens", json!(400_000)),
        ("swarm.levelDefaults.agent.tokens", json!(50_000)),
        ("swarm.levelDefaults.agent.wallMs", json!(20_000)),
        ("swarm.levelDefaults.agent.fanOut", json!(2)),
    ]);
    let d = cfg.level_defaults;
    let root = SwarmNode::root("r", "general", &d);
    assert_eq!(root.budget().tokens_cap, 400_000);
    let seen = Arc::new(Mutex::new(None));
    let s = Arc::clone(&seen);
    let r = spawn_child(&root, req("c", "work"), &d, move |n| {
        let s = Arc::clone(&s);
        async move {
            *s.lock().unwrap() = Some(n.budget());
            Ok("done".to_owned())
        }
    })
    .await;
    assert_eq!(r.status, ChildStatus::Ok);
    let b = seen.lock().unwrap().clone().unwrap();
    assert_eq!(b.tokens_cap, 50_000);
    assert_eq!(b.wall_cap, Duration::from_secs(20));
    assert_eq!(b.fan_out_cap, 2);
}

// ── Active clock ─────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn approval_waits_do_not_consume_the_child_wall_cap() {
    let cfg = config(&[("swarm.levelDefaults.agent.wallMs", json!(20_000))]);
    let d = cfg.level_defaults;
    let root = SwarmNode::root("r", "general", &d);
    // 60 s waiting on the user, then 5 s of own work: inside a 20 s cap.
    let r = spawn_child(&root, req("c", "work"), &d, |n| async move {
        {
            let _approval = n.clock().pause();
            tokio::time::sleep(Duration::from_mins(1)).await;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok("approved".to_owned())
    })
    .await;
    assert_eq!(r.status, ChildStatus::Ok, "{:?}", r.notes);
    // The parent awaited the child: none of it counts as the parent's time.
    assert!(root.clock().active() < Duration::from_secs(1));

    // The same work without the pause runs out the cap.
    let r = spawn_child(&root, req("c2", "work 2"), &d, |_| async move {
        tokio::time::sleep(Duration::from_mins(1)).await;
        Ok("late".to_owned())
    })
    .await;
    assert_eq!(r.status, ChildStatus::Timeout);
    assert!(r.notes.unwrap().contains("20000"));
}

#[tokio::test(start_paused = true)]
async fn detached_children_run_on_parent_time_until_collected() {
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("r", "general", &d);
    let det = DetachedChildren::new(Arc::clone(&root));
    let parent = Arc::clone(&root);
    let brief = SpawnBrief {
        mode: SpawnMode::Detach,
        ..SpawnBrief::default()
    };
    det.detach("h1", PendingInfo::default(), det.cap(3), async move {
        spawn_child_with(
            &parent,
            req("c", "bg"),
            &brief,
            &d,
            SpawnPolicy::default(),
            |_| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok("bg done".to_owned())
            },
        )
        .await
        .unwrap()
    })
    .unwrap();
    tokio::time::sleep(Duration::from_secs(10)).await;
    // Detach does not pause the parent: it keeps working meanwhile.
    assert_eq!(root.clock().active(), Duration::from_secs(10));
    let out = det.collect_all(Duration::from_mins(1)).await;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].status, ChildStatus::Ok);
    // The 20 s blocked in collect are credited back.
    assert_eq!(root.clock().active(), Duration::from_secs(10));
}

// ── Detach / collect / steer ─────────────────────────────────────────

#[tokio::test]
async fn detach_collect_and_steer_with_persistence() {
    let mem = Arc::new(Mem::default());
    let store: Arc<dyn SwarmStore> = mem.clone();
    let events = Events::default();
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let det = Arc::new(DetachedChildren::new(Arc::clone(&root)));
    let release = Arc::new(tokio::sync::Notify::new());
    let steered = Arc::new(Mutex::new(Vec::<String>::new()));

    // Store and events must outlive the background spawns: leak for 'static.
    let store: &'static Arc<dyn SwarmStore> = Box::leak(Box::new(store));
    let events: &'static Events = Box::leak(Box::new(events));
    for (handle, brief) in [("h1", "first"), ("h2", "second")] {
        let (parent, det2, release, steered) = (
            Arc::clone(&root),
            Arc::clone(&det),
            Arc::clone(&release),
            Arc::clone(&steered),
        );
        let policy = SpawnPolicy {
            persist: Some(persist(store, events)),
            ..SpawnPolicy::default()
        };
        let mode = SpawnBrief {
            mode: SpawnMode::Detach,
            ..SpawnBrief::default()
        };
        let reply = det
            .detach(handle, PendingInfo::default(), det.cap(3), async move {
                spawn_child_with(&parent, req(handle, brief), &mode, &d, policy, move |n| {
                    let (det2, release, steered) = (
                        Arc::clone(&det2),
                        Arc::clone(&release),
                        Arc::clone(&steered),
                    );
                    async move {
                        det2.worker_started(
                            handle,
                            &n.id,
                            Arc::new(move |m| {
                                steered.lock().unwrap().push(m);
                                true
                            }),
                        );
                        release.notified().await;
                        n.record_spend(100);
                        Ok(format!("{handle} result"))
                    }
                })
                .await
                .unwrap()
            })
            .unwrap();
        assert!(reply.contains("status=\"pending\" mode=\"detach\""));
    }
    // A third over the cap of 2 is refused synchronously.
    let refused = det
        .detach("h3", PendingInfo::default(), 2, std::future::pending())
        .unwrap_err();
    assert!(refused.contains("already at max pending detached (2)"));

    // Wait for both workers, then steer.
    while det.list().iter().any(|p| p.agent_id.is_none()) {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        det.steer("nope", "x"),
        "steer_child: this child is not pending under you. Collect its result and handle the change yourself or delegate a follow-up."
    );
    assert!(det.steer("h1", "  ").contains("nonempty message"));
    assert!(
        det.steer("h1", "focus on tests")
            .starts_with("Guidance queued")
    );
    assert_eq!(*steered.lock().unwrap(), ["focus on tests"]);

    // A short wait: both still running, rendered as running, still pending.
    let early = det.collect_all(Duration::from_millis(20)).await;
    assert!(early.iter().all(|r| r.status == ChildStatus::Timeout));
    let text = octipus_agent::swarm::format_collected_results(&early);
    assert!(text.contains("status=\"running\"") && text.contains("STILL RUNNING"));
    assert_eq!(det.count(), 2);
    assert_eq!(mem.row("h1").status, "running");

    release.notify_waiters();
    let text = det.collect_children(Some(store.as_ref()), &d, None).await;
    assert!(text.starts_with("<CollectChildren count=\"2\">"), "{text}");
    assert!(text.contains("h1 result") && text.contains("h2 result"));
    assert_eq!(det.count(), 0);
    assert!(det.steer("h1", "late").contains("not pending under you"));

    for id in ["h1", "h2"] {
        let row = mem.row(id);
        assert_eq!(row.status, "completed");
        assert!(row.collected);
        assert_eq!(row.node.spawn_mode, SpawnMode::Detach);
        assert_eq!(row.node.root_session_id, ROOT_SESSION);
        assert_eq!(mem.terminal_events(id), [LedgerEvent::Result]);
    }
    let kinds: Vec<_> = events.0.lock().unwrap().iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "swarm.node_spawned").count(),
        2
    );
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == "swarm.node_completed")
            .count(),
        2
    );
    // Pool settled: 2 × 100 charged, slots free.
    let b = root.budget();
    assert_eq!((b.child_tokens_used, b.fan_out_used), (200, 0));
    // Nothing more to collect; redelivery restores the last answer.
    assert_eq!(det.redeliver_last(), 2);
    assert_eq!(det.collect_all(Duration::from_millis(5)).await.len(), 2);
}

#[tokio::test]
async fn guidance_interrupts_a_collect_without_cancelling() {
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("r", "general", &d);
    let det = Arc::new(DetachedChildren::new(Arc::clone(&root)));
    let gate = Arc::new(tokio::sync::Notify::new());
    let g = Arc::clone(&gate);
    det.detach("h", PendingInfo::default(), 3, async move {
        g.notified().await;
        octipus_agent::swarm::ChildResult::new(
            "h".into(),
            octipus_agent::swarm::ChildKind::Subagent,
            ChildStatus::Ok,
            Some("x".into()),
            0,
            None,
        )
    })
    .unwrap();
    let d2 = Arc::clone(&det);
    let waiting = tokio::spawn(async move { d2.collect_all(Duration::from_mins(1)).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    det.interrupt_waits();
    let r = waiting.await.unwrap();
    assert_eq!(r[0].status, ChildStatus::Timeout);
    assert!(
        r[0].notes
            .as_deref()
            .unwrap()
            .contains("interrupted by new guidance")
    );
    assert_eq!(det.count(), 1, "still pending");
    gate.notify_waiters();
    assert_eq!(
        det.collect_all(Duration::from_secs(5)).await[0].status,
        ChildStatus::Ok
    );
}

// ── Settle once ──────────────────────────────────────────────────────

#[tokio::test]
async fn cancellation_failure_and_drop_each_settle_once() {
    let mem = Arc::new(Mem::default());
    let store: Arc<dyn SwarmStore> = mem.clone();
    let events = Events::default();
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let policy = SpawnPolicy {
        persist: Some(persist(&store, &events)),
        ..SpawnPolicy::default()
    };

    // Failure: provider error twice (one same-node retry) → one terminal.
    let r = spawn_child_with(
        &root,
        req("f", "fail"),
        &SpawnBrief::default(),
        &d,
        policy,
        |_| async { Err(ChildError::Other("boom".into())) },
    )
    .await
    .unwrap();
    assert_ne!(r.status, ChildStatus::Ok);
    assert_eq!(mem.row("f").updates, 1);
    assert_eq!(mem.terminal_events("f").len(), 1);
    assert_eq!(mem.row("f").error, r.notes);

    // Cancellation reaching a running child.
    let child = Arc::new(Mutex::new(None));
    let c2 = Arc::clone(&child);
    let canceller = {
        let root = Arc::clone(&root);
        tokio::spawn(async move {
            while c2.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
            root.cancel("user stop");
        })
    };
    let r = spawn_child_with(
        &root,
        req("c", "cancel me"),
        &SpawnBrief::default(),
        &d,
        policy,
        |n| {
            let child = Arc::clone(&child);
            async move {
                *child.lock().unwrap() = Some(n.id.clone());
                std::future::pending::<()>().await;
                Ok(String::new())
            }
        },
    )
    .await
    .unwrap();
    canceller.await.unwrap();
    assert_eq!(r.status, ChildStatus::Cancelled);
    assert_eq!(mem.row("c").status, "cancelled");
    assert_eq!(mem.row("c").updates, 1);
    assert_eq!(mem.terminal_events("c"), [LedgerEvent::Cancel]);

    // A dropped spawn future settles the row and ledger once, on the runtime.
    let root2 = SwarmNode::root("root2", "general", &d);
    let started = Arc::new(tokio::sync::Notify::new());
    let s2 = Arc::clone(&started);
    let plain = SpawnBrief::default();
    let fut = spawn_child_with(&root2, req("x", "drop me"), &plain, &d, policy, move |_| {
        let s2 = Arc::clone(&s2);
        async move {
            s2.notify_one();
            std::future::pending::<()>().await;
            Ok(String::new())
        }
    });
    tokio::select! {
        _ = fut => unreachable!(),
        () = started.notified() => {}
    }
    for _ in 0..100 {
        if mem.row("x").status != "running" {
            break;
        }
        tokio::task::yield_now().await;
    }
    let row = mem.row("x");
    assert_eq!(
        (row.status.as_str(), row.error.as_deref()),
        ("cancelled", Some(SPAWN_DROPPED))
    );
    assert_eq!(row.updates, 1);
    assert_eq!(mem.terminal_events("x"), [LedgerEvent::Cancel]);
    assert_eq!(root2.budget().fan_out_used, 0);
}

#[tokio::test]
async fn an_unrecorded_spawn_never_runs_and_frees_its_brief() {
    for (fail_create, fail_spawn_event) in [(true, false), (false, true)] {
        let mem = Arc::new(Mem {
            fail_create,
            fail_spawn_event,
            ..Mem::default()
        });
        let store: Arc<dyn SwarmStore> = mem.clone();
        let events = Events::default();
        let d = SwarmConfig::default().level_defaults;
        let root = SwarmNode::root("root", "general", &d);
        let graph = CallGraph::new(ROOT_SESSION);
        let policy = SpawnPolicy {
            graph: Some(&graph),
            persist: Some(persist(&store, &events)),
            ..SpawnPolicy::default()
        };
        let runs = AtomicUsize::new(0);
        let topic = SpawnBrief {
            topic: "t".into(),
            ..SpawnBrief::default()
        };
        let r = spawn_child_with(&root, req("u", "same brief"), &topic, &d, policy, |_| {
            runs.fetch_add(1, Ordering::Relaxed);
            async { Ok(String::new()) }
        })
        .await
        .unwrap();
        assert_eq!(r.status, ChildStatus::Denied);
        assert!(
            r.notes
                .unwrap()
                .starts_with("Spawn could not be recorded: ")
        );
        assert!(r.node_id.is_empty());
        assert_eq!(runs.load(Ordering::Relaxed), 0);
        if fail_spawn_event {
            assert_eq!(mem.row("u").error.as_deref(), Some("spawn_not_recorded"));
        }
        assert_eq!(root.budget().fan_out_used, 0);
        // The brief is free again: a retry is not a duplicate.
        let mem_ok: Arc<dyn SwarmStore> = Arc::new(Mem::default());
        let retry = SpawnPolicy {
            persist: Some(persist(&mem_ok, &events)),
            ..policy
        };
        let r = spawn_child_with(
            &root,
            req("u2", "same brief"),
            &topic,
            &d,
            retry,
            |_| async { Ok("ok".to_owned()) },
        )
        .await
        .unwrap();
        assert_eq!(r.status, ChildStatus::Ok);
    }
}

// ── Restart: ledger reconcile, orphan reaper ─────────────────────────

struct FakeWorkers {
    live: HashMap<String, Activity>,
    stopped: Mutex<Vec<String>>,
}

impl Workers for FakeWorkers {
    fn activity(&self, id: &str) -> Option<Activity> {
        self.live.get(id).copied()
    }
    fn stop(&self, id: &str) {
        self.stopped.lock().unwrap().push(id.to_owned());
    }
}

fn node(id: &str, parent: Option<&str>, mode: SpawnMode) -> NewNode {
    NewNode {
        id: id.into(),
        root_session_id: ROOT_SESSION.into(),
        user_id: None,
        workspace_id: None,
        parent_node_id: parent.map(str::to_owned),
        depth: 1,
        kind: octipus_agent::swarm::ChildKind::Agent,
        role: "research".into(),
        expert_id: None,
        topic_path: "t".into(),
        subtopic: None,
        model: "m".into(),
        token_cap: 1,
        wall_clock_cap_ms: 1,
        fan_out_cap: 0,
        brief_hash: "h".into(),
        task_brief_preview: String::new(),
        spawn_mode: mode,
        planned: false,
    }
}

#[tokio::test]
async fn reaper_spares_live_and_blocked_workers_and_stops_orphans() {
    let mem = Mem::default();
    for (id, parent, mode) in [
        ("zombie", None, SpawnMode::Await),
        ("blocked", None, SpawnMode::Await),
        ("busy", None, SpawnMode::Await),
        ("wedged", None, SpawnMode::Await),
        ("done-parent", None, SpawnMode::Await),
        ("forgotten", Some("done-parent"), SpawnMode::Detach),
    ] {
        mem.create_node(&node(id, parent, mode)).await.unwrap();
    }
    mem.update_status(
        "done-parent",
        &NodeUpdate {
            status: "completed",
            tokens_used: 0,
            result: None,
            error: None,
        },
    )
    .await
    .unwrap();
    let now = Instant::now();
    let long_ago = now.checked_sub(Duration::from_hours(1)).unwrap();
    let workers = FakeWorkers {
        live: [
            (
                "blocked",
                Activity {
                    last_activity: long_ago,
                    blocked_since: Some(long_ago),
                },
            ),
            (
                "busy",
                Activity {
                    last_activity: now,
                    blocked_since: None,
                },
            ),
            (
                "wedged",
                Activity {
                    last_activity: long_ago,
                    blocked_since: None,
                },
            ),
            (
                "forgotten",
                Activity {
                    last_activity: now,
                    blocked_since: None,
                },
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect(),
        stopped: Mutex::new(Vec::new()),
    };
    let r = reap_orphaned_swarm_nodes(&mem, &workers, Duration::ZERO, None).await;
    assert_eq!((r.reaped, r.uncollected_detached), (2, 1));
    assert_eq!(mem.row("zombie").error.as_deref(), Some("orphaned_stale"));
    assert_eq!(mem.row("wedged").status, "cancelled");
    assert_eq!(mem.row("blocked").status, "running");
    assert_eq!(mem.row("busy").status, "running");
    assert_eq!(
        mem.row("forgotten").error.as_deref(),
        Some("detached_parent_terminated_without_collect")
    );
    assert_eq!(
        *workers.stopped.lock().unwrap(),
        ["forgotten", "wedged", "zombie"]
    );
    // Idempotent.
    let again = reap_orphaned_swarm_nodes(&mem, &workers, Duration::ZERO, None).await;
    assert_eq!((again.reaped, again.uncollected_detached), (0, 0));
}

/// The worktree pass runs only with `swarm.worktreeIsolation` on; with it
/// off, only pipeline-lane leftovers (`lane-*`) are swept.
#[tokio::test]
async fn reaper_sweeps_worktrees_only_with_isolation_on() {
    let git = |dir: &std::path::Path, args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let (repo, root) = (base.join("repo"), base.join("wts"));
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let leftover = |id: &str| {
        let path = root.join(id);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("octipus/{id}"),
                path.to_str().unwrap(),
            ],
        );
        path
    };
    let workers = FakeWorkers {
        live: HashMap::new(),
        stopped: Mutex::new(Vec::new()),
    };
    let sweep = |isolation| WorktreeSweep {
        isolation,
        root: root.clone(),
        min_age: Duration::ZERO,
    };
    let mem = Mem::default();

    let m1 = leftover("m1");
    let off = reap_orphaned_swarm_nodes(&mem, &workers, Duration::ZERO, Some(&sweep(false))).await;
    assert_eq!(off.stale_worktrees, None);
    assert!(m1.exists());
    let none = reap_orphaned_swarm_nodes(&mem, &workers, Duration::ZERO, None).await;
    assert_eq!(none.stale_worktrees, None);

    let on = reap_orphaned_swarm_nodes(&mem, &workers, Duration::ZERO, Some(&sweep(true))).await;
    assert_eq!(on.stale_worktrees.unwrap().pruned, ["m1"]);
    assert!(!m1.exists());

    let m2 = leftover("m2");
    let lane = leftover("lane-a1-1");
    let lanes =
        reap_orphaned_swarm_nodes(&mem, &workers, Duration::ZERO, Some(&sweep(false))).await;
    assert_eq!(lanes.stale_worktrees.unwrap().pruned, ["lane-a1-1"]);
    assert!(m2.exists() && !lane.exists());
}

/// Node's boot order: the awaited reaper pass flips the dead child first
/// (`orphaned_stale`); the ledger resume then only appends the replayable
/// `reconcile` event. The reverse order would leave `orphaned_at_resume`.
#[tokio::test]
async fn boot_reaps_before_ledger_reconcile() {
    let mem = Arc::new(Mem::default());
    let ledger = SwarmLedger::new(&*mem, Duration::ZERO);
    mem.create_node(&node("b", Some("root"), SpawnMode::Await))
        .await
        .unwrap();
    ledger
        .record_spawn(ROOT_SESSION, "b", Some("root"), "t", "research", 1)
        .await
        .unwrap();
    let workers = Arc::new(FakeWorkers {
        live: HashMap::new(),
        stopped: Mutex::new(vec![]),
    });
    let (task, resumed) = start_at_boot(
        Arc::clone(&mem),
        Arc::clone(&workers),
        || async { (Duration::ZERO, None) },
        Duration::from_hours(1),
        0,
    )
    .await;
    task.abort();
    assert_eq!(mem.row("b").error.as_deref(), Some("orphaned_stale"));
    assert_eq!(resumed, (1, 1));
    assert_eq!(mem.terminal_events("b"), [LedgerEvent::Reconcile]);
    assert_eq!(*workers.stopped.lock().unwrap(), ["b"]);
}

fn no_workers() -> Arc<FakeWorkers> {
    Arc::new(FakeWorkers {
        live: HashMap::new(),
        stopped: Mutex::new(vec![]),
    })
}

/// Aborts the periodic reaper and proves it ended by cancellation, not a panic.
async fn stop_reaper(task: tokio::task::JoinHandle<()>) {
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}

/// A boot with nothing in the store reaps nothing and resumes nothing.
#[tokio::test]
async fn boot_on_an_empty_store_does_nothing() {
    let mem = Arc::new(Mem::default());
    let workers = no_workers();
    let (task, resumed) = start_at_boot(
        Arc::clone(&mem),
        Arc::clone(&workers),
        || async { (Duration::ZERO, None) },
        Duration::from_hours(1),
        0,
    )
    .await;
    stop_reaper(task).await;
    assert_eq!(resumed, (0, 0));
    assert!(workers.stopped.lock().unwrap().is_empty());
    assert!(mem.events.lock().unwrap().is_empty());
}

/// A second boot finds the orphan the first boot settled:
/// no second worker stop and no second terminal ledger event.
#[tokio::test]
async fn repeated_boot_reaps_and_resumes_an_orphan_once() {
    let mem = Arc::new(Mem::default());
    mem.create_node(&node("b", Some("root"), SpawnMode::Await))
        .await
        .unwrap();
    SwarmLedger::new(&*mem, Duration::ZERO)
        .record_spawn(ROOT_SESSION, "b", Some("root"), "t", "research", 1)
        .await
        .unwrap();
    let workers = no_workers();
    let boot = || {
        start_at_boot(
            Arc::clone(&mem),
            Arc::clone(&workers),
            || async { (Duration::ZERO, None) },
            Duration::from_hours(1),
            0,
        )
    };
    let (first, resumed) = boot().await;
    stop_reaper(first).await;
    assert_eq!(resumed, (1, 1));
    assert_eq!(mem.row("b").error.as_deref(), Some("orphaned_stale"));

    let (second, resumed) = boot().await;
    stop_reaper(second).await;
    assert_eq!(resumed, (0, 0));
    assert_eq!(mem.row("b").status, "cancelled");
    assert_eq!(mem.row("b").error.as_deref(), Some("orphaned_stale"));
    assert_eq!(mem.terminal_events("b"), [LedgerEvent::Reconcile]);
    assert_eq!(*workers.stopped.lock().unwrap(), ["b"]);
}

/// A node younger than the threshold may belong to a live sibling process:
/// the reaper leaves it running and the resume visits its root but reconciles
/// nothing. `Mem` ages rows by `Instant` and stamps ledger events at 0 ms, so a
/// year-long threshold keeps the node young on both sides without sleeping.
#[tokio::test]
async fn boot_leaves_a_young_node_running_and_unreconciled() {
    const YEAR: Duration = Duration::from_hours(365 * 24);
    let mem = Arc::new(Mem::default());
    mem.create_node(&node("b", Some("root"), SpawnMode::Await))
        .await
        .unwrap();
    SwarmLedger::new(&*mem, YEAR)
        .record_spawn(ROOT_SESSION, "b", Some("root"), "t", "research", 1)
        .await
        .unwrap();
    let workers = no_workers();
    let (task, resumed) = start_at_boot(
        Arc::clone(&mem),
        Arc::clone(&workers),
        || async { (YEAR, None) },
        Duration::from_hours(1),
        1,
    )
    .await;
    stop_reaper(task).await;
    assert_eq!(resumed, (1, 0));
    assert_eq!(mem.row("b").status, "running");
    assert_eq!(mem.row("b").error, None);
    assert!(mem.terminal_events("b").is_empty());
    assert!(workers.stopped.lock().unwrap().is_empty());
}

/// Review regression: a boot dropped while the ledger reconcile stalls must
/// abort the periodic reaper it already spawned, not leave it reaping.
#[tokio::test]
async fn a_boot_dropped_mid_reconcile_stops_the_periodic_reaper() {
    let mem = Arc::new(Mem::hanging("terminal_event"));
    mem.create_node(&node("b", Some("root"), SpawnMode::Await))
        .await
        .unwrap();
    SwarmLedger::new(&*mem, Duration::ZERO)
        .record_spawn(ROOT_SESSION, "b", Some("root"), "t", "research", 1)
        .await
        .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let r2 = Arc::clone(&reads);
    let boot = start_at_boot(
        Arc::clone(&mem),
        no_workers(),
        move || {
            r2.fetch_add(1, Ordering::SeqCst);
            async { (Duration::ZERO, None) }
        },
        Duration::from_millis(5),
        0,
    );
    tokio::select! {
        _ = boot => panic!("the hung reconcile write cannot complete"),
        () = mem.reached.notified() => {}
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    let after_drop = reads.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(reads.load(Ordering::SeqCst), after_drop);
}

#[tokio::test]
async fn restart_reconcile_cancels_in_flight_nodes_once() {
    let mem = Mem::default();
    let ledger = SwarmLedger::new(&mem, Duration::ZERO);
    for id in ["a", "b"] {
        mem.create_node(&node(id, Some("root"), SpawnMode::Await))
            .await
            .unwrap();
        ledger
            .record_spawn(ROOT_SESSION, id, Some("root"), "t", "research", 1)
            .await
            .unwrap();
    }
    ledger
        .record_terminal(ROOT_SESSION, "a", Some("root"), "completed")
        .await;
    // "b" was in flight when the process died.
    assert_eq!(ledger.reconcile_all_incomplete(0).await, (1, 1));
    assert_eq!(mem.row("b").error.as_deref(), Some("orphaned_at_resume"));
    assert_eq!(mem.terminal_events("b"), [LedgerEvent::Reconcile]);
    assert_eq!(ledger.reconcile_all_incomplete(0).await, (0, 0));
    let state = ledger.replay(ROOT_SESSION).await.unwrap();
    assert!(state.incomplete.is_empty());
    assert_eq!(state.nodes["a"].status.as_deref(), Some("completed"));
}

// ── Review regressions: settlement windows and gate-aware persistence ──

/// Waits (bounded) until `done` holds on the in-memory store.
async fn settled(done: impl Fn() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("drop-settlement never ran");
}

/// Drops a persisted spawn while the store write `op` is in flight; the
/// worker answers `ok` at once.
async fn drop_during(op: &'static str) -> (Arc<Mem>, Arc<SwarmNode>, Arc<AtomicUsize>) {
    let mem = Arc::new(Mem::hanging(op));
    let store: Arc<dyn SwarmStore> = mem.clone();
    let events = Events::default();
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let policy = SpawnPolicy {
        persist: Some(persist(&store, &events)),
        ..SpawnPolicy::default()
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let r2 = Arc::clone(&runs);
    let plain = SpawnBrief::default();
    let fut = spawn_child_with(&root, req("n", "brief"), &plain, &d, policy, move |_| {
        r2.fetch_add(1, Ordering::SeqCst);
        async { Ok("done".to_owned()) }
    });
    tokio::select! {
        _ = fut => panic!("the hung {op} write cannot complete"),
        () = mem.reached.notified() => {}
    }
    (mem, root, runs)
}

#[tokio::test]
async fn a_spawn_dropped_mid_start_settles_its_row_and_ledger() {
    // Row written, ledger `spawn` in flight when the spawn is dropped.
    let (mem, root, runs) = drop_during("spawn_event").await;
    settled(|| !mem.terminal_events("n").is_empty()).await;
    let row = mem.row("n");
    assert_eq!(
        (row.status.as_str(), row.error.as_deref()),
        ("cancelled", Some(SPAWN_DROPPED))
    );
    assert_eq!(mem.terminal_events("n"), [LedgerEvent::Cancel]);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "never ran");
    assert_eq!(root.budget().fan_out_used, 0);

    // Dropped before the row exists: nothing left running, ledger closed.
    let (mem, _, runs) = drop_during("create_node").await;
    settled(|| !mem.terminal_events("n").is_empty()).await;
    assert!(mem.rows.lock().unwrap().is_empty());
    assert_eq!(mem.terminal_events("n"), [LedgerEvent::Cancel]);
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_spawn_dropped_mid_finish_settles_with_its_real_terminal() {
    // Row update in flight: the drop writes the child's own terminal, not
    // `cancelled`, and the ledger `result` once.
    let (mem, _, runs) = drop_during("update_status").await;
    settled(|| !mem.terminal_events("n").is_empty()).await;
    let row = mem.row("n");
    assert_eq!((row.status.as_str(), row.updates), ("completed", 1));
    assert_eq!(mem.terminal_events("n"), [LedgerEvent::Result]);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // Row written, ledger terminal in flight: only the ledger is replayed.
    let (mem, _, _) = drop_during("terminal_event").await;
    settled(|| !mem.terminal_events("n").is_empty()).await;
    let row = mem.row("n");
    assert_eq!((row.status.as_str(), row.updates), ("completed", 1));
    assert_eq!(mem.terminal_events("n"), [LedgerEvent::Result]);
}

#[tokio::test]
async fn a_gate_rejected_attempt_persists_as_contract_failed() {
    let mem = Arc::new(Mem::default());
    let store: Arc<dyn SwarmStore> = mem.clone();
    let events = Events::default();
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let policy = SpawnPolicy {
        persist: Some(persist(&store, &events)),
        ..SpawnPolicy::default()
    };
    let routing = Routing {
        model: ModelChoice {
            model_id: "fake/model".into(),
            name: "fake".into(),
            from_workspace: false,
        },
        route: Route::Primary,
        reason: SpawnReason::Normal,
        requested_model: "fake/model".into(),
        lane: "build".into(),
        allow_backup: false,
        backup: None,
        message: "Implement one change".into(),
        contract_retries: 1,
        fork: None,
        scorers: effective_scorers(
            None,
            None,
            &[Scorer::Contains {
                value: "PASS".into(),
                on: None,
            }],
        ),
        wants_file_evidence: false,
        scorer_host: None,
    };
    let answers = Mutex::new(vec!["PASS", "nope"]);
    let r = spawn_child_routed(
        &root,
        req("g", "gated"),
        &SpawnBrief::default(),
        &d,
        policy,
        routing,
        |_, _| {
            let text = answers.lock().unwrap().pop().unwrap().to_owned();
            async move {
                AttemptOutcome {
                    result: Ok(text),
                    counters: None,
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::Ok);
    // The rejected first attempt is never `completed`, so the result cache
    // (`status = 'completed'`) cannot serve its output; the retry is.
    let first = mem.row("g");
    assert_eq!(first.status, "contract_failed");
    assert!(first.error.as_deref().unwrap_or("").contains("PASS"));
    assert_eq!(mem.row("g-retry1").status, "completed");
    let completed: Vec<(String, String)> = events
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.kind == "swarm.node_completed")
        .map(|e| {
            (
                e.payload["nodeId"].as_str().unwrap().to_owned(),
                e.payload["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        completed,
        [
            ("g".to_owned(), "contract_failed".to_owned()),
            ("g-retry1".to_owned(), "completed".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_dropped_collect_all_keeps_already_settled_children() {
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let det = DetachedChildren::new(Arc::clone(&root));
    let done = |id: &str| {
        ChildResult::new(
            id.to_owned(),
            ChildKind::Subagent,
            ChildStatus::Ok,
            Some("answer".into()),
            0,
            None,
        )
    };
    let a = done("a");
    det.detach("a", PendingInfo::default(), 4, async move { a })
        .unwrap();
    det.detach("b", PendingInfo::default(), 4, std::future::pending())
        .unwrap();
    let a_taken = || async {
        while det.list().iter().any(|p| p.child_id == "a") {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        _ = det.collect_all(Duration::from_mins(10)) => panic!("b never settles"),
        () = a_taken() => {}
    }
    // The batch never reached the caller: `a` is pending again, with its result.
    let ids: Vec<String> = det.list().into_iter().map(|p| p.child_id).collect();
    assert_eq!(ids, ["a", "b"]);
    let a = det.collect("a", Duration::ZERO).await.unwrap();
    assert_eq!(
        (a.status, a.output.as_deref()),
        (ChildStatus::Ok, Some("answer"))
    );
    assert!(!root.clock().is_paused(), "pause released");
}

// ── Review regressions (#71 round 2): cancellation windows ────────────

fn answer(id: &str, text: &str) -> ChildResult {
    ChildResult::new(
        id.to_owned(),
        ChildKind::Subagent,
        ChildStatus::Ok,
        Some(text.into()),
        0,
        None,
    )
}

#[tokio::test]
async fn a_collect_dropped_mid_mark_collected_keeps_the_results() {
    let mem = Arc::new(Mem::hanging("mark_collected"));
    let store: Arc<dyn SwarmStore> = mem.clone();
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let det = DetachedChildren::new(Arc::clone(&root));
    let a = answer("a", "answer");
    det.detach("a", PendingInfo::default(), 4, async move { a })
        .unwrap();
    tokio::select! {
        _ = det.collect_children(Some(store.as_ref()), &d, None) => {
            panic!("the hung mark_collected cannot complete")
        }
        () = mem.reached.notified() => {}
    }
    // The answer never reached the parent: `a` is pending again.
    let a = det.collect("a", Duration::ZERO).await.unwrap();
    assert_eq!(a.output.as_deref(), Some("answer"));
    assert!(!root.clock().is_paused(), "pause released");
}

#[tokio::test]
async fn a_dropped_batch_restores_a_replacement_generation() {
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let det = DetachedChildren::new(Arc::clone(&root));
    det.detach("a", PendingInfo::default(), 4, std::future::pending())
        .unwrap();
    det.detach("b", PendingInfo::default(), 4, std::future::pending())
        .unwrap();
    let replace_then_wait = || async {
        tokio::task::yield_now().await; // the batch is waiting on gen 1
        let a2 = answer("a", "second run");
        det.detach("a", PendingInfo::default(), 4, async move { a2 })
            .unwrap();
        while det.list().iter().any(|p| p.child_id == "a") {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        _ = det.collect_all(Duration::from_mins(10)) => panic!("b never settles"),
        () = replace_then_wait() => {}
    }
    let a = det.collect("a", Duration::ZERO).await.unwrap();
    assert_eq!(
        (a.status, a.output.as_deref()),
        (ChildStatus::Ok, Some("second run"))
    );
}

#[tokio::test]
async fn parent_cancel_interrupts_a_pending_durable_start() {
    let mem = Arc::new(Mem::hanging("spawn_event"));
    let store: Arc<dyn SwarmStore> = mem.clone();
    let events = Events::default();
    let d = SwarmConfig::default().level_defaults;
    let root = SwarmNode::root("root", "general", &d);
    let policy = SpawnPolicy {
        persist: Some(persist(&store, &events)),
        ..SpawnPolicy::default()
    };
    let runs = AtomicUsize::new(0);
    let plain = SpawnBrief::default();
    let fut = spawn_child_with(&root, req("n", "brief"), &plain, &d, policy, |_| {
        runs.fetch_add(1, Ordering::SeqCst);
        async { Ok("done".to_owned()) }
    });
    tokio::pin!(fut);
    tokio::select! {
        _ = &mut fut => panic!("the hung spawn_event cannot complete"),
        () = mem.reached.notified() => {}
    }
    root.cancel("user stop");
    let r = tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .expect("cancellation interrupts the start writes")
        .unwrap();
    assert_eq!(r.status, ChildStatus::Cancelled);
    assert_eq!(r.node_id, "n");
    assert!(r.notes.as_deref().unwrap().contains("user stop"));
    settled(|| !mem.terminal_events("n").is_empty()).await;
    let row = mem.row("n");
    assert_eq!(row.status, "cancelled");
    assert!(row.error.as_deref().unwrap().contains("user stop"));
    assert_eq!(row.updates, 1);
    assert_eq!(mem.terminal_events("n"), [LedgerEvent::Cancel]);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "never ran");
    assert_eq!(root.budget().fan_out_used, 0);
}

/// KI #65: a spawned worker's egress is judged under every ancestor's role
/// (`withEgressRoleChain`), root first; a root agent has none.
#[test]
fn spawned_workers_carry_their_ancestors_roles_root_first() {
    use octipus_agent::agent_manager::{AgentManager, SpawnOptions};
    let m = AgentManager::new(10);
    let spawn = |role: &str, parent: Option<String>| {
        m.spawn(SpawnOptions {
            session_id: "s".into(),
            user_id: "u".into(),
            role: role.into(),
            root: parent.is_none(),
            parent_agent_id: parent,
            ..SpawnOptions::default()
        })
        .unwrap()
        .id()
    };
    let root = spawn("root", None);
    let researcher = spawn("researcher", Some(root.clone()));
    let worker = spawn("coder", Some(researcher.clone()));
    let unnamed = spawn("", Some(worker.clone()));
    let verifier = spawn("verifier", Some(unnamed.clone()));
    assert!(m.ancestor_roles(&root).is_empty());
    assert_eq!(m.ancestor_roles(&researcher), ["root"]);
    assert_eq!(m.ancestor_roles(&worker), ["root", "researcher"]);
    // A spawn without a role runs as `general`, and is judged as one.
    assert_eq!(
        m.ancestor_roles(&verifier),
        ["root", "researcher", "coder", "general"]
    );
}
