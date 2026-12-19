//! `PgSwarmStore` against a throwaway Postgres migrated with the repository's
//! SQL migrations (Docker; the container is labelled `octipus-rust-test=1`
//! and removed on drop): spawn rows and ledger, detach collect marks,
//! the result cache, crash restart (ledger reconcile + orphan reaper) and
//! isolation between root sessions and workspaces, and the per-user fan-out
//! window over the shared `kv_store` rate counter.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Pg, repo_root};
use octipus_agent::swarm::{
    Activity, CallGraph, ChildKind, ChildStatus, DetachedChildren, FanOutLimiter, KvFanOutLimiter,
    NewNode, PendingInfo, Persist, PgSwarmStore, SpawnBrief, SpawnMode, SpawnPolicy, SpawnRequest,
    SwarmConfig, SwarmLedger, SwarmNode, SwarmStore, Workers, check_user_fan_out,
    reap_orphaned_swarm_nodes, spawn_child_with,
};
use sqlx::PgPool;

const U1: &str = "00000000-0000-4000-8000-0000000000a1";
const W_A: &str = "00000000-0000-4000-8000-0000000000b1";
const W_B: &str = "00000000-0000-4000-8000-0000000000b2";
const ROOT_A: &str = "00000000-0000-4000-8000-0000000000c1";
const ROOT_B: &str = "00000000-0000-4000-8000-0000000000c2";

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    for sql in [
        format!("INSERT INTO users (id, username, email) VALUES ('{U1}', 'u1', 'u1@example.test')"),
        format!(
            "INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES
             ('{W_A}', '{U1}', 'personal', 'A', 'a', '/w/a'), ('{W_B}', NULL, 'shared', 'B', 'b', '/w/b')"
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }
    (pg, pool)
}

fn persist<'a>(store: &'a Arc<dyn SwarmStore>, root: &'a str, ws: &'a str) -> Persist<'a> {
    Persist {
        store,
        root_session_id: root,
        user_id: Some(U1),
        workspace_id: Some(ws),
        model: "fake/model",
        planned: true,
        events: None,
    }
}

fn req(id: &str, brief: &str) -> SpawnRequest {
    SpawnRequest {
        id: id.into(),
        role: "research".into(),
        task_brief: brief.into(),
    }
}

fn topic(mode: SpawnMode) -> SpawnBrief {
    SpawnBrief {
        topic: "t".into(),
        mode,
        ..SpawnBrief::default()
    }
}

struct NoWorkers;

impl Workers for NoWorkers {
    fn activity(&self, _: &str) -> Option<Activity> {
        None
    }
    fn stop(&self, _: &str) {}
}

#[tokio::test]
async fn persistence_restart_and_isolation_on_postgres() {
    let (_pg, pool) = migrated().await;
    let pg_store = PgSwarmStore::new(pool.clone());
    let store: Arc<dyn SwarmStore> = Arc::new(pg_store.clone());
    let d = SwarmConfig::default().level_defaults;

    // ── Await child in root A / workspace A: row, ledger, result ─────
    let root_a = SwarmNode::root_on("ra", "general", "root", &d);
    let graph_a = CallGraph::new(ROOT_A);
    let policy_a = SpawnPolicy {
        graph: Some(&graph_a),
        cache: Some(&pg_store),
        persist: Some(persist(&store, ROOT_A, W_A)),
        ..SpawnPolicy::default()
    };
    let r = spawn_child_with(
        &root_a,
        req("a1", "find the docs"),
        &topic(SpawnMode::Await),
        &d,
        policy_a,
        |n| async move {
            n.record_spend(321);
            Ok("docs found".to_owned())
        },
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::Ok);
    let row = pg_store.find_node("a1").await.unwrap().unwrap();
    assert_eq!(row.status, "completed");
    assert_eq!(row.root_session_id, ROOT_A);
    assert_eq!(row.workspace_id.as_deref(), Some(W_A));
    assert_eq!(row.parent_node_id.as_deref(), Some("ra"));
    assert_eq!(row.spawn_mode, "await");
    assert_eq!(row.tokens_used, 321);
    assert!(row.completed && !row.collected);
    assert_eq!(row.result.as_ref().unwrap()["output"], "docs found");
    let planned: (bool, String) =
        sqlx::query_as("SELECT planned, model FROM swarm_nodes WHERE id = 'a1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(planned, (true, "fake/model".to_owned()));
    let ledger = SwarmLedger::new(store.as_ref(), Duration::ZERO);
    let state = ledger.replay(ROOT_A).await.unwrap();
    assert_eq!(state.nodes["a1"].status.as_deref(), Some("completed"));
    assert_eq!(state.nodes["a1"].role.as_deref(), Some("research"));

    // ── Result cache: same brief in a fresh graph of root A hits; root B misses
    let graph_a2 = CallGraph::new(ROOT_A);
    let hit = spawn_child_with(
        &root_a,
        req("a2", "find the docs"),
        &topic(SpawnMode::Await),
        &d,
        SpawnPolicy {
            graph: Some(&graph_a2),
            ..policy_a
        },
        |_| async { panic!("a cache hit must not run") },
    )
    .await
    .unwrap();
    assert_eq!(hit.status, ChildStatus::CacheHit);
    assert_eq!(hit.node_id, "a1");
    assert_eq!(hit.output.as_deref(), Some("docs found"));
    assert_eq!(
        pg_store.find_node("a1").await.unwrap().unwrap().cache_hits,
        1
    );

    let root_b = SwarmNode::root_on("rb", "general", "root", &d);
    let graph_b = CallGraph::new(ROOT_B);
    let policy_b = SpawnPolicy {
        graph: Some(&graph_b),
        cache: Some(&pg_store),
        persist: Some(persist(&store, ROOT_B, W_B)),
        ..SpawnPolicy::default()
    };
    let r = spawn_child_with(
        &root_b,
        req("b1", "find the docs"),
        &topic(SpawnMode::Await),
        &d,
        policy_b,
        |_| async { Ok("b's own".to_owned()) },
    )
    .await
    .unwrap();
    assert_eq!(
        r.status,
        ChildStatus::Ok,
        "another root session never sees A's cache"
    );

    // ── Detach + collect in root B marks collected ──────────────────
    let det = DetachedChildren::new(Arc::clone(&root_b));
    let (parent, st): (Arc<SwarmNode>, &'static Arc<dyn SwarmStore>) =
        (Arc::clone(&root_b), Box::leak(Box::new(Arc::clone(&store))));
    det.detach("b2", PendingInfo::default(), det.cap(3), async move {
        let g = CallGraph::new(ROOT_B);
        let p = SpawnPolicy {
            graph: Some(&g),
            persist: Some(persist(st, ROOT_B, W_B)),
            ..SpawnPolicy::default()
        };
        spawn_child_with(
            &parent,
            req("b2", "background"),
            &topic(SpawnMode::Detach),
            &d,
            p,
            |_| async { Ok("bg".to_owned()) },
        )
        .await
        .unwrap()
    })
    .unwrap();
    let text = det.collect_children(Some(store.as_ref()), &d, None).await;
    assert!(text.contains("<output>bg</output>"), "{text}");
    let b2 = pg_store.find_node("b2").await.unwrap().unwrap();
    assert_eq!((b2.spawn_mode.as_str(), b2.collected), ("detach", true));

    // ── Crash: nodes in flight in both roots, the process dies ──────
    let crash = |id: &str, root: &str, parent: &str, mode: SpawnMode| NewNode {
        id: id.into(),
        root_session_id: root.into(),
        user_id: Some(U1.into()),
        workspace_id: Some(if root == ROOT_A { W_A } else { W_B }.into()),
        parent_node_id: Some(parent.into()),
        depth: 1,
        kind: ChildKind::Agent,
        role: "research".into(),
        expert_id: None,
        topic_path: "root/t".into(),
        subtopic: None,
        model: "m".into(),
        token_cap: 1_000,
        wall_clock_cap_ms: 60_000,
        fan_out_cap: 0,
        brief_hash: "h".into(),
        task_brief_preview: "p".into(),
        spawn_mode: mode,
        planned: false,
    };
    for (id, root) in [("a-lost", ROOT_A), ("b-lost", ROOT_B)] {
        store
            .create_node(&crash(id, root, "x", SpawnMode::Await))
            .await
            .unwrap();
        ledger
            .record_spawn(root, id, Some("x"), "root/t", "research", 1)
            .await
            .unwrap();
    }
    // A detached child of a1 (completed) that nobody collected.
    store
        .create_node(&crash("a-forgot", ROOT_A, "a1", SpawnMode::Detach))
        .await
        .unwrap();

    // Restart, root A only first: B is untouched.
    let a_ids = ledger.reconcile(ROOT_A, 0).await.unwrap();
    assert_eq!(a_ids, ["a-lost"]);
    let a_lost = pg_store.find_node("a-lost").await.unwrap().unwrap();
    assert_eq!(
        (a_lost.status.as_str(), a_lost.error.as_deref()),
        ("cancelled", Some("orphaned_at_resume"))
    );
    assert_eq!(
        pg_store.find_node("b-lost").await.unwrap().unwrap().status,
        "running"
    );
    // Boot pass over everything left: only B remains; then nothing.
    assert_eq!(ledger.reconcile_all_incomplete(0).await, (1, 1));
    assert_eq!(ledger.reconcile_all_incomplete(0).await, (0, 0));
    assert_eq!(
        pg_store.find_node("b-lost").await.unwrap().unwrap().status,
        "cancelled"
    );

    // The reaper: the forgotten detached child; an age pass with a young
    // threshold finds nothing else running.
    let r =
        reap_orphaned_swarm_nodes(store.as_ref(), &NoWorkers, Duration::from_mins(10), None).await;
    assert_eq!((r.reaped, r.uncollected_detached), (0, 1));
    let forgot = pg_store.find_node("a-forgot").await.unwrap().unwrap();
    assert_eq!(
        forgot.error.as_deref(),
        Some("detached_parent_terminated_without_collect")
    );
    // An old zombie row is reaped by age.
    store
        .create_node(&crash("zombie", ROOT_B, "rb", SpawnMode::Await))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE swarm_nodes SET created_at = now() - interval '1 hour' WHERE id = 'zombie'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let r =
        reap_orphaned_swarm_nodes(store.as_ref(), &NoWorkers, Duration::from_mins(10), None).await;
    assert_eq!((r.reaped, r.uncollected_detached), (1, 0));
    assert_eq!(
        pg_store
            .find_node("zombie")
            .await
            .unwrap()
            .unwrap()
            .error
            .as_deref(),
        Some("orphaned_stale")
    );
    // Completed rows of either root were never touched.
    for id in ["a1", "b1", "b2"] {
        assert_eq!(
            pg_store.find_node(id).await.unwrap().unwrap().status,
            "completed",
            "{id}"
        );
    }
    let ws: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, workspace_id::text FROM swarm_nodes WHERE id IN ('a1','b1') ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        ws,
        [
            ("a1".to_owned(), W_A.to_owned()),
            ("b1".to_owned(), W_B.to_owned())
        ]
    );
}

/// `checkSwarmFanOutBudget` over `kv_store`: Node's key
/// (`ratecount:swarmFanOutBudget:<user>`, 60 s window opened by the first
/// hit), exact admission under concurrency, refused hits counted without
/// extending the window, a lost expiry repaired, users independent and an
/// unidentified user never counted.
#[tokio::test]
async fn kv_fan_out_limiter_shares_nodes_window() {
    let (_pg, pool) = migrated().await;
    let limiter = Arc::new(KvFanOutLimiter::new(pool.clone()));
    let key = format!("ratecount:swarmFanOutBudget:{U1}");

    let mut seen = Vec::new();
    for _ in 0..3 {
        let d = limiter.check(U1, 3).await.unwrap();
        seen.push((d.allowed, d.remaining));
    }
    assert_eq!(seen, [(true, 2), (true, 1), (true, 0)]);
    let original_expiry: String =
        sqlx::query_scalar("SELECT expires_at::text FROM kv_store WHERE key = $1")
            .bind(&key)
            .fetch_one(&pool)
            .await
            .unwrap();
    let refused = limiter.check(U1, 3).await.unwrap();
    assert!(!refused.allowed);
    assert!((1..=60).contains(&refused.retry_after_s), "{refused:?}");
    let (value, ttl): (String, f64) = sqlx::query_as(
        "SELECT value, EXTRACT(EPOCH FROM expires_at - now())::float8 FROM kv_store WHERE key = $1",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(value, "4", "a refused hit still counts");
    assert!(ttl > 0.0 && ttl <= 60.0, "window not extended: {ttl}");
    let refused_expiry: String =
        sqlx::query_scalar("SELECT expires_at::text FROM kv_store WHERE key = $1")
            .bind(&key)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        refused_expiry, original_expiry,
        "refusal must not refresh TTL"
    );

    // The parent's refusal carries Node's note.
    let r = check_user_fan_out(limiter.as_ref(), U1, 3, "p", "a/b")
        .await
        .unwrap();
    assert_eq!(r.status, ChildStatus::ConcurrencyLimit);
    assert!(
        r.notes
            .as_deref()
            .unwrap()
            .starts_with("user_rate_limit: max 3 spawns/minute per user (retry in "),
        "{r:?}"
    );

    // A counter that lost its expiry gets one instead of refusing for good.
    sqlx::query("UPDATE kv_store SET expires_at = NULL WHERE key = $1")
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    let d = limiter.check(U1, 3).await.unwrap();
    assert!(!d.allowed);
    assert_eq!(d.retry_after_s, 60);

    // An expired window restarts.
    sqlx::query("UPDATE kv_store SET expires_at = now() - interval '1 second' WHERE key = $1")
        .bind(&key)
        .execute(&pool)
        .await
        .unwrap();
    assert!(limiter.check(U1, 3).await.unwrap().allowed);

    // Concurrent spawns of another user: exactly `limit` admitted.
    let other = "00000000-0000-4000-8000-0000000000a2";
    let checks = (0..20).map(|_| {
        let l = Arc::clone(&limiter);
        tokio::spawn(async move { l.check(other, 5).await.unwrap().allowed })
    });
    let admitted = futures_util::future::join_all(checks)
        .await
        .into_iter()
        .filter(|r| *r.as_ref().unwrap())
        .count();
    assert_eq!(admitted, 5);

    // Both numeric boundaries use the same persisted counter; a zero
    // budget refuses its first hit, while the largest u32 never overflows.
    let boundary_user = "qa-boundary-user";
    let zero = limiter.check(boundary_user, 0).await.unwrap();
    assert!(!zero.allowed);
    assert_eq!(zero.remaining, 0);
    assert!((1..=60).contains(&zero.retry_after_s));
    let maximum = limiter.check(boundary_user, u32::MAX).await.unwrap();
    assert!(maximum.allowed);
    assert_eq!(maximum.remaining, u32::MAX - 2);
    assert_eq!(maximum.retry_after_s, 0);
    let count: String = sqlx::query_scalar("SELECT value FROM kv_store WHERE key = $1")
        .bind(format!("ratecount:swarmFanOutBudget:{boundary_user}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, "2");

    // No user: never limited, nothing written.
    let d = limiter.check("", 1).await.unwrap();
    assert!(d.allowed);
    let blank: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kv_store WHERE key = 'ratecount:swarmFanOutBudget:'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(blank, 0);
}
