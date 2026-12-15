//! Cron topic ownership (plan item 3d): the schedule-hook claim
//! ([`octipus_api::cron`]) beside a real Node backend on the same Postgres.
//!
//! - Node started with `OCTIPUS_BACKGROUND_WORKERS=off` consumes nothing,
//!   and four concurrent Rust consumers claim every due hook exactly once.
//! - Control: Node with its workers on claims the same due hook at boot, and
//!   Rust then finds it taken. Two consumers of one topic stay race-safe, but
//!   the work lands at random, hence one owner per topic.
//!
//! Needs Docker and the repository's `node_modules`. Each test owns a
//! container (label `octipus-rust-test=1`) and a Node process group, both
//! removed on drop, failed or not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chrono::Utc;
use common::{Node, start_pg};
use octipus_api::cron;
use sqlx::PgPool;

const USER: &str = "00000000-0000-4000-8000-0000000003d0";

/// Seed a hook due `minutes` from now (negative: overdue).
async fn hook(
    db: &PgPool,
    name: &str,
    trigger: &str,
    config: &str,
    enabled: bool,
    minutes: i32,
) -> String {
    sqlx::query_scalar(
        "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
         VALUES ($1::uuid, $2, $3::trigger_type, $4::jsonb, 'notify', '{}', $5, now() + $6 * interval '1 minute')
         RETURNING id::text",
    )
    .bind(USER)
    .bind(name)
    .bind(trigger)
    .bind(config)
    .bind(enabled)
    .bind(minutes)
    .fetch_one(db)
    .await
    .unwrap()
}

/// `id → (next_run_at, is_enabled, updated_at)` of every hook.
async fn hooks(db: &PgPool) -> BTreeMap<String, (Option<String>, bool, String)> {
    sqlx::query_as::<_, (String, Option<String>, bool, String)>(
        "SELECT id::text, next_run_at::text, is_enabled, updated_at::text FROM hooks",
    )
    .fetch_all(db)
    .await
    .unwrap()
    .into_iter()
    .map(|(id, n, e, u)| (id, (n, e, u)))
    .collect()
}

async fn executions(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM hook_executions")
        .fetch_one(db)
        .await
        .unwrap()
}

async fn seed_user(db: &PgPool) {
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, 'cron3d')")
        .bind(USER)
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rust_is_the_single_consumer_beside_node_with_workers_off() {
    let (_pg, url, db) = start_pg().await;
    seed_user(&db).await;
    let past = -5;
    let mut due = Vec::new();
    for (i, expr) in [
        "* * * * *",
        "*/5 * * * *",
        "0 * * * *",
        "30 9 * * *",
        "0 */2 * * *",
        "every 15",
    ]
    .iter()
    .enumerate()
    {
        due.push(
            hook(
                &db,
                &format!("recurring-{i}"),
                "schedule",
                &format!(r#"{{"cronExpression":"{expr}","timezone":"UTC"}}"#),
                true,
                past,
            )
            .await,
        );
    }
    let mut one_shots = Vec::new();
    for i in 0..3 {
        one_shots.push(
            hook(
                &db,
                &format!("once-{i}"),
                "schedule",
                r#"{"scheduledAt":"2026-11-26T09:00:00.000Z"}"#,
                true,
                past,
            )
            .await,
        );
    }
    due.extend(one_shots.iter().cloned());
    // Never claimed: not due, disabled, another trigger, an invalid cron.
    hook(
        &db,
        "later",
        "schedule",
        r#"{"cronExpression":"* * * * *"}"#,
        true,
        60,
    )
    .await;
    hook(
        &db,
        "off",
        "schedule",
        r#"{"cronExpression":"* * * * *"}"#,
        false,
        past,
    )
    .await;
    hook(
        &db,
        "event",
        "message_received",
        r#"{"cronExpression":"* * * * *"}"#,
        true,
        past,
    )
    .await;
    let invalid = hook(
        &db,
        "invalid",
        "schedule",
        r#"{"cronExpression":"*/0 * * * *"}"#,
        true,
        past,
    )
    .await;
    let before = hooks(&db).await;

    let node = Node::start(&url, Some("off"));
    // Node with workers on claims due hooks in its first tick, at boot (see
    // the control test); give it the same window and more.
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(
        hooks(&db).await,
        before,
        "Node with workers off must not consume the cron topic"
    );
    assert_eq!(executions(&db).await, 0);

    // Four Rust instances (own pools), three ticks each, started together.
    // One fixed cutoff: a later wall clock could pass a rewritten
    // `* * * * *` next_run_at at a minute boundary and re-claim it.
    let cutoff = Utc::now();
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let url = url.clone();
        tasks.push(tokio::spawn(async move {
            let pool = PgPool::connect(&url).await.unwrap();
            let mut got = Vec::new();
            for _ in 0..3 {
                got.extend(cron::claim_due(&pool, cutoff).await.unwrap());
            }
            got
        }));
    }
    let mut claimed: Vec<cron::Claimed> = Vec::new();
    for t in tasks {
        claimed.extend(t.await.unwrap());
    }
    let mut ids: Vec<&str> = claimed.iter().map(|c| c.hook.id.as_str()).collect();
    ids.sort_unstable();
    let mut want: Vec<&str> = due.iter().map(String::as_str).collect();
    want.sort_unstable();
    assert_eq!(
        ids, want,
        "every due hook claimed exactly once across all consumers"
    );

    let after = hooks(&db).await;
    let now = Utc::now().timestamp_millis();
    for c in &claimed {
        let (next, enabled, _) = &after[&c.hook.id];
        if one_shots.contains(&c.hook.id) {
            assert_eq!(
                (next.as_deref(), *enabled),
                (None, false),
                "{}",
                c.hook.name
            );
            assert_eq!(c.next_run_at, None);
        } else {
            assert!(*enabled, "{}", c.hook.name);
            let written = c.next_run_at.as_deref().unwrap();
            let at = chrono::DateTime::parse_from_rfc3339(written)
                .unwrap()
                .timestamp_millis();
            assert!(
                at > now - 60_000 && at <= now + 86_400_000,
                "{}: {written}",
                c.hook.name
            );
        }
    }
    // Unclaimed rows untouched; the invalid cron stays due (Node would throw).
    for (id, row) in &before {
        if !due.contains(id) {
            assert_eq!(&after[id], row, "hook {id}");
        }
    }
    assert!(before.contains_key(&invalid));
    assert!(cron::claim_due(&db, cutoff).await.unwrap().is_empty());
    assert_eq!(executions(&db).await, 0, "Node fired nothing");

    let log = node.log_text();
    assert!(log.contains("OCTIPUS_BACKGROUND_WORKERS=off: cron, monitors, companion, job queues and role heartbeats are not started"), "{log}");
    assert!(!log.contains("Starting cron loop"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_with_workers_on_consumes_the_same_topic() {
    let (_pg, url, db) = start_pg().await;
    seed_user(&db).await;
    let id = hook(
        &db,
        "due",
        "schedule",
        r#"{"cronExpression":"* * * * *","timezone":"UTC"}"#,
        true,
        -5,
    )
    .await;
    let read = cron::due_hooks(&db, Utc::now()).await.unwrap();
    assert_eq!(read.len(), 1);

    let node = Node::start(&url, None);
    let deadline = Instant::now() + Duration::from_mins(1);
    while cron::due_hooks(&db, Utc::now())
        .await
        .unwrap()
        .iter()
        .any(|h| h.id == id)
    {
        assert!(
            Instant::now() < deadline,
            "Node did not claim the due hook:\n{}",
            node.log_text()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Rust's stale read of the same slot loses the compare-and-set.
    assert!(
        !cron::claim_due_hook(
            &db,
            &read[0],
            Some("2030-01-01T00:00:00.000Z"),
            false,
            Utc::now()
        )
        .await
        .unwrap()
    );
    assert!(cron::claim_due(&db, Utc::now()).await.unwrap().is_empty());
    assert!(node.log_text().contains("Starting cron loop"));
}

/// 1f52a043: a port taken between the pick and Node's bind is reported as
/// that collision (so `Node::start` retries on a fresh port), not as a
/// failure of the test under way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_start_reports_a_taken_port_as_a_collision() {
    let (_pg, url, _db) = start_pg().await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let Err(log) = Node::spawn_on(port, &url, Some("off"), &[]) else {
        panic!("Node listened on a taken port");
    };
    assert!(log.contains("EADDRINUSE"), "{log}");
}

#[test]
fn one_shot_handles_every_json_truthiness_class() {
    use serde_json::json;
    let falsy = [json!(null), json!(false), json!(0), json!(-0.0), json!("")];
    let truthy = [
        json!(true),
        json!(1),
        json!(-1),
        json!("0"),
        json!("false"),
        json!([]),
        json!({}),
    ];
    for scheduled in &falsy {
        assert!(!cron::is_one_shot(&json!({"scheduledAt": scheduled})));
    }
    for scheduled in &truthy {
        assert!(cron::is_one_shot(&json!({"scheduledAt": scheduled})));
        for expression in &falsy {
            assert!(cron::is_one_shot(
                &json!({"scheduledAt": scheduled, "cronExpression": expression})
            ));
        }
        for expression in &truthy {
            assert!(!cron::is_one_shot(
                &json!({"scheduledAt": scheduled, "cronExpression": expression})
            ));
        }
    }
    for malformed in [json!(null), json!(false), json!(0), json!("x"), json!([])] {
        assert!(!cron::is_one_shot(&malformed));
    }
}

/// Exact equality is due, one microsecond later is not. Node snapshots lose
/// microseconds; the CAS must still accept a snapshot of the earlier slot.
#[tokio::test]
async fn due_boundary_and_millisecond_claim_are_exact() {
    let (_pg, _url, db) = start_pg().await;
    seed_user(&db).await;
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-26T12:00:00.123Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut due = Vec::new();
    for (name, at, trigger, enabled, want) in [
        (
            "exact",
            Some("2026-11-26T12:00:00.123Z"),
            "schedule",
            true,
            true,
        ),
        (
            "micro-before",
            Some("2026-11-26T12:00:00.122999Z"),
            "schedule",
            true,
            true,
        ),
        (
            "micro-after",
            Some("2026-11-26T12:00:00.123001Z"),
            "schedule",
            true,
            false,
        ),
        ("no-date", None, "schedule", true, false),
        (
            "disabled",
            Some("2026-11-26T12:00:00.122Z"),
            "schedule",
            false,
            false,
        ),
        (
            "event",
            Some("2026-11-26T12:00:00.122Z"),
            "message_received",
            true,
            false,
        ),
    ] {
        let id = hook(
            &db,
            name,
            trigger,
            r#"{"cronExpression":"* * * * *"}"#,
            enabled,
            -5,
        )
        .await;
        sqlx::query("UPDATE hooks SET next_run_at = $2::timestamptz WHERE id = $1::uuid")
            .bind(&id)
            .bind(at)
            .execute(&db)
            .await
            .unwrap();
        if want {
            due.push(id);
        }
    }
    let read = cron::due_hooks(&db, now).await.unwrap();
    let mut ids: Vec<_> = read.iter().map(|h| h.id.clone()).collect();
    ids.sort();
    due.sort();
    assert_eq!(ids, due);
    for h in &read {
        let expected_ms = now.timestamp_millis() - i64::from(h.name != "exact");
        assert_eq!(h.next_run_at_ms, expected_ms);
        let next = "2026-11-26T12:01:00.000Z";
        assert!(
            cron::claim_due_hook(&db, h, Some(next), false, now)
                .await
                .unwrap()
        );
        let after = hooks(&db).await;
        assert!(
            !cron::claim_due_hook(&db, h, Some(next), false, now)
                .await
                .unwrap()
        );
        assert_eq!(hooks(&db).await, after, "losing CAS must not write");
        let exact: bool = sqlx::query_scalar(
            "SELECT next_run_at = $2::timestamptz AND is_enabled FROM hooks WHERE id = $1::uuid",
        )
        .bind(&h.id)
        .bind(next)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(exact, "stored hook: {:?}", hooks(&db).await[&h.id]);
    }
    assert!(cron::due_hooks(&db, now).await.unwrap().is_empty());
}

#[tokio::test]
async fn stale_edits_invalid_configs_and_database_errors_preserve_hooks() {
    let (_pg, _url, db) = start_pg().await;
    seed_user(&db).await;
    let now = Utc::now();
    for edit in [
        "UPDATE hooks SET next_run_at = next_run_at + interval '1 second' WHERE id = $1::uuid",
        "UPDATE hooks SET is_enabled = false WHERE id = $1::uuid",
        "UPDATE hooks SET next_run_at = NULL WHERE id = $1::uuid",
    ] {
        let id = hook(&db, "stale", "schedule", r#"{"scheduledAt":"x"}"#, true, -5).await;
        let h = cron::due_hooks(&db, now)
            .await
            .unwrap()
            .into_iter()
            .find(|h| h.id == id)
            .unwrap();
        sqlx::query(edit).bind(&id).execute(&db).await.unwrap();
        let before = hooks(&db).await;
        assert!(
            !cron::claim_due_hook(&db, &h, None, true, now)
                .await
                .unwrap()
        );
        assert_eq!(hooks(&db).await, before);
        sqlx::query("DELETE FROM hooks WHERE id = $1::uuid")
            .bind(&id)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            !cron::claim_due_hook(&db, &h, None, true, now)
                .await
                .unwrap()
        );
    }
    for config in [
        "null",
        "{}",
        r#"{"cronExpression":null}"#,
        r#"{"cronExpression":42}"#,
        r#"{"cronExpression":[]}"#,
        r#"{"cronExpression":"*/0 * * * *"}"#,
    ] {
        hook(&db, "invalid", "schedule", config, true, -5).await;
    }
    let before = hooks(&db).await;
    assert!(cron::claim_due(&db, now).await.unwrap().is_empty());
    assert_eq!(hooks(&db).await, before);
    let h = cron::due_hooks(&db, now).await.unwrap().remove(0);
    let err = cron::claim_due_hook(&db, &h, Some("invalid timestamp"), false, now)
        .await
        .unwrap_err();
    assert!(matches!(err, sqlx::Error::Database(_)));
    assert_eq!(
        hooks(&db).await,
        before,
        "failed SQL must not partially update"
    );
    let valid = hook(
        &db,
        "valid-after-invalid",
        "schedule",
        r#"{"scheduledAt":"x"}"#,
        true,
        -5,
    )
    .await;
    let claimed = cron::claim_due(&db, now).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].hook.id, valid);
    assert_eq!(claimed[0].next_run_at, None);
    assert_eq!(executions(&db).await, 0);
    db.close().await;
    assert!(matches!(
        cron::due_hooks(&db, now).await,
        Err(sqlx::Error::PoolClosed)
    ));
    assert!(matches!(
        cron::claim_due(&db, now).await,
        Err(sqlx::Error::PoolClosed)
    ));
    assert!(matches!(
        cron::claim_due_hook(&db, &h, None, true, now).await,
        Err(sqlx::Error::PoolClosed)
    ));
}

/// Clients read identical slots before any may claim. Timing is diagnostic;
/// machine speed never decides correctness.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn benchmark_contended_claims_from_identical_snapshots() {
    let (_pg, url, db) = start_pg().await;
    seed_user(&db).await;
    for i in 0..32 {
        hook(
            &db,
            &format!("contended-{i}"),
            "schedule",
            r#"{"scheduledAt":"x"}"#,
            true,
            -5,
        )
        .await;
    }
    let now = Utc::now();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(4));
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let pool = PgPool::connect(&url).await.unwrap();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            let read = cron::due_hooks(&pool, now).await.unwrap();
            assert_eq!(read.len(), 32);
            barrier.wait().await;
            let started = Instant::now();
            let mut won = Vec::new();
            for h in read {
                if cron::claim_due_hook(&pool, &h, None, true, now)
                    .await
                    .unwrap()
                {
                    won.push(h.id);
                }
            }
            (won, started.elapsed())
        }));
    }
    let mut wins = Vec::new();
    let mut elapsed = Duration::ZERO;
    for task in tasks {
        let (won, duration) = task.await.unwrap();
        wins.extend(won);
        elapsed = elapsed.max(duration);
    }
    assert_eq!(wins.len(), 32);
    wins.sort();
    wins.dedup();
    assert_eq!(wins.len(), 32, "one winner per original due slot");
    assert!(cron::due_hooks(&db, now).await.unwrap().is_empty());
    assert!(
        hooks(&db)
            .await
            .values()
            .all(|(next, enabled, _)| next.is_none() && !enabled)
    );
    eprintln!(
        "cron claim benchmark: 4 clients, 32 slots, 128 CAS attempts, 32 winners; slowest client {elapsed:?}"
    );
}

/// The "vector index ensure" sweep runs in Rust's cron loop: its first tick
/// pins `embeddings.embedding` and builds the HNSW index (Node's cron tick,
/// with workers off, runs no sweep at all; see the test above).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_cron_loop_runs_the_vector_index_ensure() {
    let (_pg, _url, db) = start_pg().await;
    sqlx::query(
        "INSERT INTO embeddings (id, source_id, content, embedding, model, purpose, content_sha256, embedding_version)
         VALUES (gen_random_uuid(), gen_random_uuid(), 'fixture', '[0.1,0.2,0.3]'::vector, 'test', 'document', md5('a'), 'test/3')",
    )
    .execute(&db)
    .await
    .unwrap();
    let cron = tokio::spawn(cron::run_loop(
        db.clone(),
        std::sync::Arc::new(octipus_core::config::Env::new()),
        Duration::from_mins(1),
    ));
    let deadline = Instant::now() + Duration::from_secs(30);
    let built = loop {
        let valid: Option<bool> = sqlx::query_scalar(
            "SELECT i.indisvalid FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
              WHERE c.relname = 'embeddings_vector_idx'",
        )
        .fetch_optional(&db)
        .await
        .unwrap();
        if valid == Some(true) || Instant::now() > deadline {
            break valid;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    cron.abort();
    assert_eq!(built, Some(true), "first tick builds the HNSW index");
    assert!(
        !cron::SWEEPS_NOT_RUN.contains(&"vector index ensure"),
        "the sweep has a Rust owner now"
    );
}
