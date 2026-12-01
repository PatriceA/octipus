//! Plan item 3d-3: the `tasks:queue` consumer ([`octipus_api::task_queue`])
//! and task wakeups ([`octipus_api::task_wakeups`]) beside a real Node
//! backend on the same Postgres.
//!
//! - `rust_dispatch_files_the_notifications_node_files`: the same closes and
//!   deletes, written by Node (HTTP) in one database and by Rust
//!   (`task_wakeups::dispatch`) in another, leave equal notification rows.
//! - `single_owner_beside_node_with_workers_off`: Node on
//!   `OCTIPUS_BACKGROUND_WORKERS=off` consumes neither topic. A Node close
//!   files its notification once (Node) and its role heartbeat is marked by
//!   the Rust listener; a Rust close files once (Rust) and Node adds nothing.
//!   Four Rust consumers run every queued task of their types exactly once,
//!   with Node's retry, missed-grace and wake-gate outcomes, and leave
//!   Node's own task types queued.
//!
//! Needs Docker and the repository's `node_modules`; containers carry the
//! label `octipus-rust-test=1` and are removed on drop.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::type_complexity
)]

mod common;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Node, start_pg};
use octipus_api::task_queue::{self, Consumer, Handler, Handlers, ScheduleOptions};
use octipus_api::task_wakeups::{self, Cause, WakeTask};
use octipus_db::pubsub::Subscriber;
use serde_json::{Value, json};
use sqlx::PgPool;

const USER: &str = "00000000-0000-4000-8000-0000000003d3";
const TOKEN: &str = "tok-3d3";

fn id(n: u32) -> String {
    format!("00000000-0000-4000-8000-00000000{n:04}")
}

async fn exec(db: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(db)
        .await
        .unwrap();
}

/// The user, a session Node accepts, and the task scenarios.
async fn seed(db: &PgPool) {
    exec(
        db,
        &format!("INSERT INTO users (id, username) VALUES ('{USER}', 'wake3d3')"),
    )
    .await;
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, json_build_object(
           'userId', $2::text, 'username', 'wake3d3', 'isAdmin', false,
           'createdAt', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
           'expiresAt', to_char((now() + interval '1 day') AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
           'lastActivityAt', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'))::text,
           now() + interval '1 day')",
    )
    .bind(octipus_security::tokens::session_cache_key(TOKEN))
    .bind(USER)
    .execute(db)
    .await
    .unwrap();
    // (id, title, status, parent, blocked_by, assignee role, updated minutes ago)
    let tasks: &[(u32, &str, &str, Option<u32>, &[u32], Option<&str>, i32)] = &[
        // 1: the only blocker closes.
        (1, "B1", "open", None, &[], None, 10),
        (2, "X1 unblocked", "open", None, &[1], None, 10),
        // 2: one of two blockers closes: nobody wakes.
        (3, "B2", "open", None, &[], None, 10),
        (4, "B3", "in_progress", None, &[], None, 10),
        (5, "X2 still blocked", "open", None, &[3, 4], None, 10),
        // 3: the last open child closes.
        (6, "P1 parent", "open", None, &[], None, 10),
        (7, "C1 done earlier", "done", Some(6), &[], None, 20),
        (8, "C2", "in_progress", Some(6), &[], None, 10),
        // 4: one close both unblocks and completes the parent.
        (9, "P2 both", "open", None, &[10], None, 10),
        (10, "C3 \"quoted\"", "open", Some(9), &[], None, 10),
        // 5: a deleted blocker.
        (11, "D1 deleted", "open", None, &[], None, 10),
        (12, "X4 freed by delete", "open", None, &[11], None, 10),
        // 6: a role-assigned dependent.
        (13, "B5", "open", None, &[], None, 10),
        (
            14,
            "R1 researcher",
            "open",
            None,
            &[13],
            Some("researcher"),
            10,
        ),
        (15, "B6", "open", None, &[], None, 10),
        (16, "R2 writer", "open", None, &[15], Some("writer"), 10),
        (
            17,
            "Listener readiness",
            "open",
            None,
            &[],
            Some("bridge-probe"),
            10,
        ),
    ];
    for (n, title, status, parent, blocked, role, ago) in tasks {
        let blocked: Vec<String> = blocked.iter().map(|b| id(*b)).collect();
        sqlx::query(
            "INSERT INTO tasks (id, user_id, title, status, parent_id, blocked_by, assignee_kind, assignee_ref, updated_at)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5::uuid, $6::uuid[], $7, $8, now() - $9 * interval '1 minute')",
        )
        .bind(id(*n))
        .bind(USER)
        .bind(title)
        .bind(status)
        .bind(parent.map(id))
        .bind(&blocked)
        .bind(role.map(|_| "role"))
        .bind(role)
        .bind(ago)
        .execute(db)
        .await
        .unwrap();
    }
    for role in ["researcher", "writer", "bridge-probe"] {
        sqlx::query(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
             VALUES ($1::uuid, $2, 'heartbeat', $3::jsonb, 'spawn_agent', '{\"agentPrompt\": \"\"}', true, now() + interval '1 hour')",
        )
        .bind(USER)
        .bind(format!("Heartbeat ({role})"))
        .bind(json!({ "role": role }).to_string())
        .execute(db)
        .await
        .unwrap();
    }
}

/// Node's close / delete through its HTTP API.
async fn node_write(node: &Node, method: reqwest::Method, task: u32) {
    let url = format!("http://127.0.0.1:{}/api/tasks/{}", node.port, id(task));
    let mut req = reqwest::Client::new()
        .request(method.clone(), url)
        .bearer_auth(TOKEN);
    if method == reqwest::Method::PATCH {
        req = req.json(&json!({ "status": "done" }));
    }
    let res = req.send().await.unwrap();
    let status = res.status();
    assert!(
        status.is_success(),
        "{method} task {task}: {status} {}",
        res.text().await.unwrap()
    );
}

async fn row(db: &PgPool, sql: &str, task: u32) -> WakeTask {
    let (id, user_id, workspace_id, title, status, parent_id, blocked_by, ms, kind, r): (
        String,
        String,
        Option<String>,
        String,
        String,
        Option<String>,
        Vec<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{sql} RETURNING id::text, user_id::text, workspace_id::text, title, status, parent_id::text,
           blocked_by::text[], floor(extract(epoch FROM updated_at) * 1000)::bigint, assignee_kind, assignee_ref"
    )))
    .bind(id(task))
    .fetch_one(db)
    .await
    .unwrap();
    WakeTask {
        id,
        user_id,
        workspace_id,
        title,
        status,
        parent_id,
        blocked_by,
        updated_at_ms: ms,
        assignee_kind: kind,
        assignee_ref: r,
    }
}

/// Rust's close (`ScopedTaskRepo.update` to done) and wakeups.
async fn rust_close(db: &PgPool, task: u32) {
    let closed = row(
        db,
        "UPDATE tasks SET status = 'done', completed_at = now(), updated_at = now() WHERE id = $1::uuid",
        task,
    )
    .await;
    task_wakeups::dispatch(db, &closed, "open", Cause::Closed, None)
        .await
        .unwrap();
}

async fn rust_delete(db: &PgPool, task: u32) {
    let mut gone = row(db, "DELETE FROM tasks WHERE id = $1::uuid", task).await;
    let previous = gone.status.clone();
    gone.updated_at_ms = Some(octipus_db::queue::now_ms());
    task_wakeups::dispatch(db, &gone, &previous, Cause::Deleted, None)
        .await
        .unwrap();
}

/// Notifications without id and time, sorted.
async fn notifications(
    db: &PgPool,
) -> Vec<(
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Value,
)> {
    let rows: Vec<(String, Option<String>, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, type, title, body, metadata::text FROM notifications",
    )
    .fetch_all(db)
    .await
    .unwrap();
    let mut out: Vec<_> = rows
        .into_iter()
        .map(|(u, w, t, ti, b, m)| (u, w, t, ti, b, serde_json::from_str::<Value>(&m).unwrap()))
        .collect();
    out.sort_by(|a, b| a.3.cmp(&b.3));
    out
}

async fn count_notifications(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM notifications")
        .fetch_one(db)
        .await
        .unwrap()
}

/// Wait until `count` notifications exist, then make sure no more arrive.
async fn settle_notifications(db: &PgPool, count: i64) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while count_notifications(db).await < count {
        assert!(
            Instant::now() < deadline,
            "only {} of {count} notifications",
            count_notifications(db).await
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        count_notifications(db).await,
        count,
        "extra notifications appeared"
    );
}

/// Whether the role's heartbeat hook is due (marked).
async fn hook_due(db: &PgPool, role: &str) -> bool {
    sqlx::query_scalar("SELECT next_run_at <= now() FROM hooks WHERE trigger = 'heartbeat' AND trigger_config->>'role' = $1")
        .bind(role)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_dispatch_files_the_notifications_node_files() {
    let (_pg_node, url_node, db_node) = start_pg().await;
    let (_pg_rust, _, db_rust) = start_pg().await;
    seed(&db_node).await;
    seed(&db_rust).await;
    let node = Node::start(&url_node, Some("off"));

    for t in [1, 3, 8, 10, 13] {
        node_write(&node, reqwest::Method::PATCH, t).await;
    }
    node_write(&node, reqwest::Method::DELETE, 11).await;
    for t in [1, 3, 8, 10, 13] {
        rust_close(&db_rust, t).await;
    }
    rust_delete(&db_rust, 11).await;

    // X1, P1, P2 (combined), X4, R1.
    settle_notifications(&db_node, 5).await;
    let (n, r) = (notifications(&db_node).await, notifications(&db_rust).await);
    assert_eq!(n, r, "Rust notifications differ from Node's");
    let titles: Vec<&str> = r.iter().map(|x| x.3.as_str()).collect();
    assert_eq!(
        titles,
        [
            "All sub-tasks of “P1 parent” are done",
            "“P2 both” is unblocked and all its sub-tasks are done",
            "“R1 researcher” is unblocked",
            "“X1 unblocked” is unblocked",
            "“X4 freed by delete” is unblocked",
        ]
    );
    assert_eq!(
        r[1].4.as_deref(),
        Some("Triggered by closing “C3 \"quoted\"”.")
    );
    assert_eq!(
        r[1].5["wakeups"],
        json!(["task.unblocked", "task.children_completed"])
    );
    assert_eq!(r[4].5["cause"], json!("deleted"));
    // Rust marks the role heartbeat of its own close; Node (workers off) did not.
    assert!(hook_due(&db_rust, "researcher").await);
    assert!(!hook_due(&db_node, "researcher").await);
}

fn handler(f: impl Fn(Value) -> Result<Option<Value>, String> + Send + Sync + 'static) -> Handler {
    let f = Arc::new(f);
    Arc::new(move |task| {
        let f = Arc::clone(&f);
        Box::pin(async move { f(task) })
    })
}

#[tokio::test]
async fn consumer_parks_legacy_future_rows_and_defaults_node_drift_fields() {
    let (_pg, _, db) = start_pg().await;
    let future = octipus_db::queue::now_ms() + 3_600_000;
    let mut handlers = Handlers::new();
    handlers.insert("test:echo".into(), handler(|_| Ok(None)));
    let consumer = Consumer::new(db.clone(), handlers);
    // Old producers sorted by push time rather than scheduledAt. A due
    // queue score alone must not cause an early run, even with zero grace.
    sqlx::query("INSERT INTO kv_queue (queue, score, payload) VALUES ('tasks:queue', 0, $1)")
        .bind(
            json!({"id": "future", "type": "test:echo", "scheduledAt": future, "missedGraceMs": 0})
                .to_string(),
        )
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(consumer.next_task().await.unwrap(), None);
    let parked: i64 = sqlx::query_scalar("SELECT score FROM kv_queue WHERE queue = 'tasks:queue'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(parked, future);
    // Invalid dates compare false in JS and therefore count as due. Null
    // and absent drift counters are defaulted for Node-era stored objects.
    octipus_db::queue::push(
        &db,
        task_queue::QUEUE,
        &json!({
            "id": "legacy", "type": "test:echo", "scheduledAt": "invalid",
            "consecutiveDriftSkips": null,
        }),
        0,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        Consumer::new(db.clone(), Handlers::new())
            .next_task()
            .await
            .unwrap(),
        None
    );
    let due = consumer.next_task().await.unwrap().unwrap();
    assert_eq!(due["id"], "legacy");
    assert_eq!(due["consecutiveDriftSkips"], 0);
    assert_eq!(due["maxDriftSkips"], 10);
    assert_eq!(consumer.next_task().await.unwrap(), None);
    assert_eq!(
        octipus_db::queue::length(&db, task_queue::QUEUE)
            .await
            .unwrap(),
        1
    );
    db.close().await;
    assert!(matches!(
        consumer.next_task().await,
        Err(sqlx::Error::PoolClosed)
    ));
}

/// Review of item #49: a stored command gate with `timeoutMs: 1e308` once
/// panicked in `Duration::from_secs_f64`, losing the popped task and the
/// worker. Node clamps it to 1 ms; the single worker must go on to the next.
#[tokio::test]
async fn huge_gate_timeout_neither_panics_nor_stops_the_worker() {
    let (_pg, _, db) = start_pg().await;
    let ran = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&ran);
    let mut handlers = Handlers::new();
    handlers.insert(
        "test:echo".into(),
        handler(move |t| {
            seen.lock()
                .unwrap()
                .push(t["id"].as_str().unwrap().to_owned());
            Ok(None)
        }),
    );
    let gate = json!({"kind": "command", "cmd": "true", "timeoutMs": 1e308});
    // Higher priority pops first (score = now - 1000 * priority), so the
    // worker normally settles the gated task before the plain one. The wait
    // below does not rely on that order: a gated task that is popped but not
    // yet ran or re-queued is mid-gate, not lost, so it is waited for too.
    for (score, task) in [
        (
            1,
            json!({"id": "gated", "type": "test:echo", "wakeGate": gate}),
        ),
        (0, json!({"id": "plain", "type": "test:echo"})),
    ] {
        octipus_db::queue::push(&db, task_queue::QUEUE, &task, score, None)
            .await
            .unwrap();
    }
    let worker = tokio::spawn(Consumer::new(db.clone(), handlers).run(1));
    // The gated task either ran (gate exited 0 within 1 ms) or was deferred
    // back onto the queue for 30 s (killed after 1 ms); it is never lost.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        // Read the handler log first: a task that already ran is never
        // queued again, so the count below cannot race with it. Only the
        // deferred copy carries `consecutiveDriftSkips`, not the pushed one.
        let (plain_ran, gated_ran) = {
            let ran = ran.lock().unwrap();
            (
                ran.contains(&"plain".to_owned()),
                ran.contains(&"gated".to_owned()),
            )
        };
        let requeued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM kv_queue WHERE queue = 'tasks:queue'
               AND payload::jsonb->>'id' = 'gated' AND payload::jsonb ? 'consecutiveDriftSkips'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!(gated_ran && requeued > 0), "gated ran and is queued");
        if plain_ran && (gated_ran || requeued == 1) {
            break;
        }
        assert!(
            !worker.is_finished(),
            "worker stopped: {:?}",
            ran.lock().unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "plain ran={plain_ran}, gated ran={gated_ran} requeued={requeued}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    worker.abort();
    db.close().await;
}

#[tokio::test]
async fn relayed_wakeups_do_not_postpone_due_hooks_or_cross_owner_boundaries() {
    let (_pg, _, db) = start_pg().await;
    seed(&db).await;
    let event = task_wakeups::Event {
        kind: task_wakeups::Kind::Unblocked,
        user_id: USER.into(),
        workspace_id: None,
        task_id: id(16),
        title: String::new(),
        triggered_by: id(15),
        cause: Cause::Closed,
    };
    let payload: Value = serde_json::from_str(
        &task_wakeups::encode_wakeups(
            "node-peer",
            &[event.clone(), event],
            task_wakeups::MAX_PAYLOAD_BYTES,
        )[0],
    )
    .unwrap();
    let marked = task_wakeups::receive(&db, "rust-owner", &payload)
        .await
        .unwrap();
    assert_eq!(marked.len(), 1, "duplicate events must mark one hook");
    assert!(!hook_due(&db, "researcher").await);
    let due =
        sqlx::query_scalar::<_, String>("SELECT next_run_at::text FROM hooks WHERE id = $1::uuid")
            .bind(&marked[0])
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(
        task_wakeups::receive(&db, "rust-owner", &payload)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT next_run_at::text FROM hooks WHERE id = $1::uuid")
            .bind(&marked[0])
            .fetch_one(&db)
            .await
            .unwrap(),
        due
    );

    exec(&db, "UPDATE hooks SET next_run_at = NULL, is_enabled = false WHERE trigger_config->>'role' = 'writer'").await;
    assert!(
        task_wakeups::receive(&db, "rust-owner", &payload)
            .await
            .unwrap()
            .is_empty()
    );
    exec(
        &db,
        "UPDATE hooks SET is_enabled = true WHERE trigger_config->>'role' = 'writer'",
    )
    .await;
    let mut foreign = payload.clone();
    for event in foreign["e"].as_array_mut().unwrap() {
        event["u"] = json!(id(99));
    }
    assert!(
        task_wakeups::receive(&db, "rust-owner", &foreign)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        task_wakeups::receive(&db, "rust-owner", &payload)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        task_wakeups::mark_role_heartbeat_due(&db, USER, &id(1), octipus_db::queue::now_ms())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        count_notifications(&db).await,
        0,
        "relay must not file notifications"
    );
    db.close().await;
    // Invalid or own-origin messages never consult even a closed database.
    assert!(
        task_wakeups::receive(&db, "node-peer", &payload)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        task_wakeups::receive(&db, "rust-owner", &json!({"v": 2}))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        task_wakeups::receive(&db, "rust-owner", &payload).await,
        Err(sqlx::Error::PoolClosed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn single_owner_beside_node_with_workers_off() {
    let (_pg, url, db) = start_pg().await;
    seed(&db).await;
    let node = Node::start(&url, Some("off"));
    let listener = tokio::spawn(task_wakeups::run_listener(db.clone()));
    // Observe LISTEN readiness through a dedicated role, without changing
    // either role whose real Node/Rust wakeup ownership we assert below.
    let probe = task_wakeups::encode_wakeups(
        "readiness-probe",
        &[task_wakeups::Event {
            kind: task_wakeups::Kind::Unblocked,
            user_id: USER.into(),
            workspace_id: None,
            task_id: id(17),
            title: String::new(),
            triggered_by: id(13),
            cause: Cause::Closed,
        }],
        task_wakeups::MAX_PAYLOAD_BYTES,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !hook_due(&db, "bridge-probe").await {
        assert!(Instant::now() < deadline, "Task wakeup listener not ready");
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(task_wakeups::TASK_WAKEUP_CHANNEL)
            .bind(&probe[0])
            .execute(&db)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Node closes B5: Node files the notification, Rust marks R1's heartbeat.
    node_write(&node, reqwest::Method::PATCH, 13).await;
    settle_notifications(&db, 1).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    while !hook_due(&db, "researcher").await {
        assert!(
            Instant::now() < deadline,
            "Rust did not mark the relayed wakeup"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!hook_due(&db, "writer").await);

    // Rust closes B6: Rust files and marks; Node files nothing more.
    rust_close(&db, 15).await;
    settle_notifications(&db, 2).await;
    assert!(hook_due(&db, "writer").await);

    // The listener's own payloads are skipped; another origin's are marked.
    exec(
        &db,
        "UPDATE hooks SET next_run_at = now() + interval '1 hour' WHERE trigger = 'heartbeat'",
    )
    .await;
    let event = task_wakeups::Event {
        kind: task_wakeups::Kind::Unblocked,
        user_id: USER.into(),
        workspace_id: None,
        task_id: id(16),
        title: String::new(),
        triggered_by: id(15),
        cause: Cause::Closed,
    };
    let own = &task_wakeups::encode_wakeups(
        task_wakeups::process_origin(),
        std::slice::from_ref(&event),
        4000,
    )[0];
    let own: Value = serde_json::from_str(own).unwrap();
    assert!(
        task_wakeups::receive(&db, task_wakeups::process_origin(), &own)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!hook_due(&db, "writer").await);
    let other: Value =
        serde_json::from_str(&task_wakeups::encode_wakeups("node-x", &[event], 4000)[0]).unwrap();
    assert_eq!(
        task_wakeups::receive(&db, task_wakeups::process_origin(), &other)
            .await
            .unwrap()
            .len(),
        1
    );
    listener.abort();

    // ── tasks:queue ──
    let mut sub = Subscriber::connect(&db).await.unwrap();
    sub.subscribe(task_queue::EVENTS).await.unwrap();
    let calls: Arc<Mutex<HashMap<String, u32>>> = Arc::default();
    let record = |calls: &Arc<Mutex<HashMap<String, u32>>>, task: &Value| {
        let id = task["id"].as_str().unwrap().to_owned();
        let mut c = calls.lock().unwrap();
        *c.entry(id).or_default() += 1;
    };
    let mut handlers: Handlers = HashMap::new();
    let c = Arc::clone(&calls);
    handlers.insert(
        "test:echo".into(),
        handler(move |t| {
            record(&c, &t);
            Ok(Some(json!({ "echo": t["payload"]["n"] })))
        }),
    );
    let c = Arc::clone(&calls);
    handlers.insert(
        "test:flaky".into(),
        handler(move |t| {
            record(&c, &t);
            if t["attempts"] == json!(1) {
                Err("first try fails".into())
            } else {
                Ok(None)
            }
        }),
    );
    let c = Arc::clone(&calls);
    handlers.insert(
        "test:fail".into(),
        handler(move |t| {
            record(&c, &t);
            Err("boom".into())
        }),
    );

    let mut echo = Vec::new();
    for n in 0..40 {
        let opts = ScheduleOptions {
            priority: n % 3,
            ..Default::default()
        };
        echo.push(
            task_queue::schedule(&db, "agent-3d3", "test:echo", json!({ "n": n }), &opts)
                .await
                .unwrap(),
        );
    }
    let mut flaky = Vec::new();
    for n in 0..2 {
        flaky.push(
            task_queue::schedule(
                &db,
                "agent-3d3",
                "test:flaky",
                json!({ "n": n }),
                &ScheduleOptions::default(),
            )
            .await
            .unwrap(),
        );
    }
    let fail_opts = ScheduleOptions {
        max_attempts: Some(2),
        ..Default::default()
    };
    let fail = task_queue::schedule(&db, "agent-3d3", "test:fail", json!({}), &fail_opts)
        .await
        .unwrap();
    let gated = |g: Value, drift: Option<i64>| ScheduleOptions {
        wake_gate: Some(g),
        max_drift_skips: drift,
        ..Default::default()
    };
    let deferred = task_queue::schedule(
        &db,
        "agent-3d3",
        "test:echo",
        json!({}),
        &gated(json!({"kind": "command", "cmd": "exit 1"}), None),
    )
    .await
    .unwrap();
    let closed_gate = task_queue::schedule(
        &db,
        "agent-3d3",
        "test:echo",
        json!({}),
        &gated(
            json!({"kind": "tool", "toolName": "t", "params": {}}),
            Some(1),
        ),
    )
    .await
    .unwrap();
    // A task Node queued before its time window lapsed (Node's JSON shape).
    let missed = json!({
        "id": "missed-3d3", "agentId": "agent-3d3", "type": "test:echo", "priority": 0, "payload": {},
        "status": "pending", "createdAt": "2026-01-01T00:00:00.000Z", "scheduledAt": "2026-01-01T00:00:00.000Z",
        "attempts": 0, "maxAttempts": 3, "backoffMs": 1000, "missedGraceMs": 1000,
    });
    octipus_db::queue::push(&db, task_queue::QUEUE, &missed, 0, None)
        .await
        .unwrap();
    let before = octipus_db::queue::length(&db, task_queue::QUEUE)
        .await
        .unwrap();
    let node_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM kv_queue WHERE queue = 'tasks:queue' AND payload::jsonb->>'type' LIKE 'artifact:%'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(node_rows >= 1, "Node queued no artifact task at boot");
    assert_eq!(before, 40 + 2 + 1 + 2 + 1 + node_rows);

    let consumers: Vec<_> = (0..4)
        .map(|_| {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(5)
                .connect_lazy(&url)
                .unwrap();
            tokio::spawn(Consumer::new(pool, handlers.clone()).run(5))
        })
        .collect();

    let mut events: Vec<Value> = Vec::new();
    let done = |events: &[Value]| {
        let n = |kind: &str| events.iter().filter(|e| e["type"] == kind).count();
        n("completed") >= 42
            && n("failed") >= 2
            && n("skipped_missed") >= 1
            && n("skipped_by_wakegate") >= 1
    };
    let deadline = Instant::now() + Duration::from_mins(1);
    while !done(&events) {
        assert!(Instant::now() < deadline, "queue not drained: {events:#?}");
        if let Ok(Ok((_, e))) = tokio::time::timeout(Duration::from_millis(500), sub.recv()).await {
            events.push(e);
        }
    }
    // Anything late (a second run would show here).
    let tail = Instant::now() + Duration::from_secs(3);
    while Instant::now() < tail {
        if let Ok(Ok((_, e))) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await {
            events.push(e);
        }
    }
    for c in consumers {
        c.abort();
    }

    let calls = calls.lock().unwrap().clone();
    for t in &echo {
        assert_eq!(
            calls.get(t),
            Some(&1),
            "echo task {t} ran {:?} times",
            calls.get(t)
        );
    }
    for t in &flaky {
        assert_eq!(calls.get(t), Some(&2));
    }
    assert_eq!(calls.get(&fail), Some(&2));
    for t in [&deferred, &closed_gate, &"missed-3d3".to_owned()] {
        assert_eq!(calls.get(t), None);
    }
    let of = |task: &str, kind: &str| {
        events
            .iter()
            .filter(|e| e["taskId"] == task && e["type"] == kind)
            .cloned()
            .collect::<Vec<_>>()
    };
    for t in &echo {
        assert_eq!(of(t, "started").len(), 1);
        let completed = of(t, "completed");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0]["agentId"], "agent-3d3");
        assert!(completed[0]["payload"]["echo"].is_number());
    }
    for t in &flaky {
        assert_eq!(of(t, "retried").len(), 1);
        assert_eq!(of(t, "retried")[0]["payload"]["attempt"], 1);
        assert_eq!(of(t, "completed").len(), 1);
        assert!(of(t, "completed")[0].get("payload").is_none());
    }
    assert_eq!(of(&fail, "retried").len(), 1);
    assert_eq!(
        of(&fail, "failed")[0]["payload"],
        json!({ "error": "boom" })
    );
    let gate_failed = of(&closed_gate, "failed");
    assert_eq!(
        gate_failed[0]["payload"],
        json!({ "error": "wake-gate unevaluable 1× (last: no tool evaluator registered)", "driftSkips": 1 })
    );
    let skipped = of(&deferred, "skipped_by_wakegate");
    assert_eq!(skipped.len(), 1);
    assert_eq!(
        skipped[0]["payload"],
        json!({ "reason": "command exit 1", "drift": false, "driftSkips": 0 })
    );
    assert_eq!(
        of("missed-3d3", "skipped_missed")[0]["payload"]["missedGraceMs"],
        1000
    );

    // Left queued: Node's own artifact tasks and the deferred gate task.
    let left: BTreeMap<String, i64> = sqlx::query_as::<_, (String, i64)>(
        "SELECT payload::jsonb->>'type', count(*) FROM kv_queue WHERE queue = 'tasks:queue' GROUP BY 1",
    )
    .fetch_all(&db)
    .await
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(left.get("test:echo"), Some(&1));
    assert_eq!(left.values().sum::<i64>(), 1 + node_rows);
    assert!(
        octipus_db::kv::get(&db, task_queue::HEARTBEAT_KEY)
            .await
            .unwrap()
            .is_some()
    );

    let log = node.log_text();
    assert!(log.contains("OCTIPUS_BACKGROUND_WORKERS=off"));
    assert!(!log.contains("Scheduler worker loop started"));
    assert!(!log.contains("Role heartbeat marked due"));
}
