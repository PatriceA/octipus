//! Storage safety boundaries against isolated, migrated Postgres databases.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Pg, repo_root};
use octipus_db::{kv, pubsub, queue};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Barrier;
use tokio::task::JoinSet;

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let db = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut db.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, db)
}

#[tokio::test]
async fn claims_increments_and_take_are_atomic_under_contention() {
    let (_pg, db) = migrated().await;
    let barrier = Arc::new(Barrier::new(24));
    let mut tasks = JoinSet::new();
    for n in 0..24 {
        let db = db.clone();
        let barrier = barrier.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            kv::set_if_absent(&db, "claim", &n.to_string(), 0)
                .await
                .unwrap()
        });
    }
    let mut winners = 0;
    while let Some(result) = tasks.join_next().await {
        winners += usize::from(result.unwrap());
    }
    assert_eq!(winners, 1);
    assert_eq!(kv::ttl(&db, "claim").await.unwrap(), -1);

    for _ in 0..24 {
        let db = db.clone();
        tasks.spawn(async move { kv::increment(&db, "counter", 1).await.unwrap() > 0 });
    }
    while let Some(result) = tasks.join_next().await {
        assert!(result.unwrap());
    }
    assert_eq!(
        kv::get(&db, "counter").await.unwrap().as_deref(),
        Some("24")
    );

    for _ in 0..24 {
        let db = db.clone();
        tasks.spawn(async move { kv::take(&db, "claim").await.unwrap().is_some() });
    }
    let mut takers = 0;
    while let Some(result) = tasks.join_next().await {
        takers += usize::from(result.unwrap());
    }
    assert_eq!(takers, 1);
    assert_eq!(kv::get(&db, "claim").await.unwrap(), None);
    db.close().await;
}

#[tokio::test]
async fn expired_keys_reset_and_counter_errors_preserve_stored_values() {
    let (_pg, db) = migrated().await;
    kv::set(&db, "counter", "99", 60).await.unwrap();
    kv::expire(&db, "counter", 0).await.unwrap();
    assert_eq!(kv::ttl(&db, "counter").await.unwrap(), -2);
    assert_eq!(kv::increment(&db, "counter", -2).await.unwrap(), -2);
    assert_eq!(kv::ttl(&db, "counter").await.unwrap(), -1);

    // Postgres rejects malformed bigint text and overflow; no partial write.
    for (value, code) in [("--1", "22P02"), ("9223372036854775807", "22003")] {
        kv::set(&db, "bad", value, 0).await.unwrap();
        let error = kv::increment(&db, "bad", 1).await.unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some(code)
        );
        assert_eq!(kv::get(&db, "bad").await.unwrap().as_deref(), Some(value));
    }
    kv::set(&db, "stale", "foreign", 0).await.unwrap();
    kv::expire(&db, "stale", 0).await.unwrap();
    assert!(
        kv::set_if_absent_or_equal(&db, "stale", "new", -1)
            .await
            .unwrap()
    );
    assert_eq!(kv::ttl(&db, "stale").await.unwrap(), -1);
    kv::expire(&db, "stale", 0).await.unwrap();
    assert_eq!(kv::take(&db, "stale").await.unwrap(), None);
    assert_eq!(kv::sweep(&db).await.unwrap(), 0);

    kv::expire(&db, "missing", 10).await.unwrap();
    kv::delete(&db, "missing").await.unwrap();
    assert_eq!(kv::ttl(&db, "missing").await.unwrap(), -2);
    db.close().await;
    assert!(matches!(
        kv::get(&db, "counter").await,
        Err(sqlx::Error::PoolClosed)
    ));
    assert!(matches!(
        queue::pop(&db, "q", None).await,
        Err(sqlx::Error::PoolClosed)
    ));
}

#[tokio::test]
async fn queue_ties_due_boundary_and_locked_head_preserve_remaining_jobs() {
    let (_pg, db) = migrated().await;
    // Fixed scores avoid clock sleeps and prove the inclusive dueBy boundary.
    for payload in ["first", "second", "third"] {
        sqlx::query("INSERT INTO kv_queue (queue, score, payload) VALUES ('q', 100, $1)")
            .bind(payload)
            .execute(&db)
            .await
            .unwrap();
    }
    assert_eq!(queue::pop(&db, "q", Some(99)).await.unwrap(), None);
    assert_eq!(queue::peek(&db, "q").await.unwrap(), Some(json!("first")));

    let mut tx = db.begin().await.unwrap();
    let _: String = sqlx::query_scalar(
        "SELECT payload FROM kv_queue WHERE queue = 'q' ORDER BY score, seq LIMIT 1 FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let popped = tokio::time::timeout(Duration::from_secs(5), queue::pop(&db, "q", Some(100)))
        .await
        .expect("pop must skip a locked head")
        .unwrap();
    assert_eq!(popped, Some(json!("second")));
    tx.rollback().await.unwrap();
    assert_eq!(
        queue::pop(&db, "q", Some(100)).await.unwrap(),
        Some(json!("first"))
    );
    assert_eq!(
        queue::pop(&db, "q", Some(100)).await.unwrap(),
        Some(json!("third"))
    );
    assert_eq!(queue::pop(&db, "q", None).await.unwrap(), None);
    db.close().await;
}

#[tokio::test]
async fn concurrent_queue_consumers_deliver_each_job_once_and_keep_other_queues() {
    let (_pg, db) = migrated().await;
    for n in 0..24 {
        queue::push(&db, "q", &json!(n), 0, None).await.unwrap();
    }
    queue::push(&db, "other", &json!({"keep": true}), 0, None)
        .await
        .unwrap();
    let barrier = Arc::new(Barrier::new(24));
    let mut tasks = JoinSet::new();
    for _ in 0..24 {
        let db = db.clone();
        let barrier = barrier.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            queue::pop(&db, "q", None)
                .await
                .unwrap()
                .unwrap()
                .as_i64()
                .unwrap()
        });
    }
    let mut received = BTreeSet::new();
    while let Some(result) = tasks.join_next().await {
        assert!(received.insert(result.unwrap()), "duplicate queue delivery");
    }
    assert_eq!(received, (0..24).collect());
    queue::clear(&db, "q").await.unwrap();
    assert_eq!(queue::length(&db, "q").await.unwrap(), 0);
    assert_eq!(
        queue::peek(&db, "other").await.unwrap(),
        Some(json!({"keep": true}))
    );
    db.close().await;
}

async fn receive(sub: &mut pubsub::Subscriber) -> (String, Value) {
    tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .expect("notification deadline exceeded")
        .unwrap()
}

#[tokio::test]
async fn pubsub_spill_threshold_counts_utf8_bytes_and_preserves_raw_string_semantics() {
    let (_pg, db) = migrated().await;
    let mut sub = pubsub::Subscriber::connect(&db).await.unwrap();
    sub.subscribe("edge:events").await.unwrap();
    for (text, spills) in [
        ("ü".repeat(3500), 0_i64),
        (format!("{}x", "ü".repeat(3500)), 1),
    ] {
        pubsub::publish(&db, "edge:events", &json!(text))
            .await
            .unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM kv_store WHERE key LIKE 'pubsub:spill:%'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, spills);
        assert_eq!(
            receive(&mut sub).await,
            (pubsub::channel_identifier("edge:events"), json!(text))
        );
    }
    for (wire, decoded) in [
        ("null", Value::Null),
        ("false", json!(false)),
        ("", json!("")),
        ("[1]", json!([1])),
    ] {
        pubsub::publish(&db, "edge:events", &json!(wire))
            .await
            .unwrap();
        assert_eq!(receive(&mut sub).await.1, decoded);
    }
    drop(sub);
    db.close().await;
}

#[tokio::test]
async fn pubsub_skips_missing_or_expired_spills_and_honors_unsubscribe() {
    let (_pg, db) = migrated().await;
    let mut sub = pubsub::Subscriber::connect(&db).await.unwrap();
    sub.subscribe("events").await.unwrap();
    kv::set(&db, "expired-spill", "must not arrive", 0)
        .await
        .unwrap();
    kv::expire(&db, "expired-spill", 0).await.unwrap();
    pubsub::publish(&db, "events", &json!({"__spill": "missing"}))
        .await
        .unwrap();
    pubsub::publish(&db, "events", &json!({"__spill": "expired-spill"}))
        .await
        .unwrap();
    pubsub::publish(&db, "events", &json!({"sentinel": 1}))
        .await
        .unwrap();
    assert_eq!(
        receive(&mut sub).await,
        ("events".into(), json!({"sentinel": 1}))
    );
    sub.unsubscribe("events").await.unwrap();
    sub.subscribe("live").await.unwrap();
    pubsub::publish(&db, "events", &json!({"must_not": "arrive"}))
        .await
        .unwrap();
    pubsub::publish(&db, "live", &json!({"sentinel": 2}))
        .await
        .unwrap();
    assert_eq!(
        receive(&mut sub).await,
        ("live".into(), json!({"sentinel": 2}))
    );
    drop(sub);
    db.close().await;
}

#[tokio::test]
async fn live_subscriber_leaves_a_one_connection_query_pool_usable() {
    let (pg, migrated_db) = migrated().await;
    migrated_db.close().await;
    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&pg.url)
        .await
        .unwrap();
    let mut sub = pubsub::Subscriber::connect(&db).await.unwrap();
    sub.subscribe("starve").await.unwrap();

    let one: i32 = sqlx::query_scalar("SELECT 1").fetch_one(&db).await.unwrap();
    assert_eq!(one, 1);

    // Spill delivery reads kv_store through the same one-connection pool.
    let big = json!("x".repeat(8000));
    pubsub::publish(&db, "starve", &big).await.unwrap();
    assert_eq!(
        receive(&mut sub).await,
        (pubsub::channel_identifier("starve"), big)
    );

    // Closing the query pool must not wait for the live subscriber.
    tokio::time::timeout(Duration::from_secs(5), db.close())
        .await
        .expect("query pool close waited for the subscriber");
    drop(sub);
}

#[tokio::test]
#[ignore = "manual storage latency benchmark; no wall-clock assertion"]
async fn benchmark_storage_round_trips() {
    let (_pg, db) = migrated().await;
    let start = Instant::now();
    for n in 0..100 {
        kv::set(&db, "bench", &n.to_string(), 0).await.unwrap();
        assert_eq!(kv::get(&db, "bench").await.unwrap(), Some(n.to_string()));
        queue::push(&db, "bench", &json!(n), 0, None).await.unwrap();
        assert_eq!(
            queue::pop(&db, "bench", None).await.unwrap(),
            Some(json!(n))
        );
    }
    eprintln!(
        "storage benchmark: 100 set/get/push/pop cycles (400 DB round trips) in {:?}",
        start.elapsed()
    );
    db.close().await;
}

#[tokio::test]
async fn seed_failure_is_reported_without_suppressing_later_steps_and_retry_recovers() {
    let (_pg, db) = migrated().await;
    // Break only presets in this disposable DB. Other seed steps must run.
    sqlx::query("ALTER TABLE pipeline_templates RENAME TO unavailable_templates")
        .execute(&db)
        .await
        .unwrap();
    let failed = octipus_db::seed::seed(&db).await;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, "preset-templates");
    let octipus_db::seed::SeedError::Db(error) = &failed[0].1 else {
        panic!("missing table must surface a database error");
    };
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("42P01")
    );
    let roles: i64 = sqlx::query_scalar("SELECT count(*) FROM roles WHERE is_system")
        .fetch_one(&db)
        .await
        .unwrap();
    let skills: i64 = sqlx::query_scalar("SELECT count(*) FROM skills WHERE is_system")
        .fetch_one(&db)
        .await
        .unwrap();
    let assignments: i64 = sqlx::query_scalar("SELECT count(*) FROM skill_topic_assignments")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!((roles, skills, assignments), (16, 23, 53));
    sqlx::query("ALTER TABLE unavailable_templates RENAME TO pipeline_templates")
        .execute(&db)
        .await
        .unwrap();
    assert!(octipus_db::seed::seed(&db).await.is_empty());
    assert!(octipus_db::seed::seed(&db).await.is_empty());
    let presets: i64 = sqlx::query_scalar("SELECT count(*) FROM pipeline_templates")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(presets, 3);
    db.close().await;
    let failures = octipus_db::seed::seed(&db).await;
    assert_eq!(
        failures.iter().map(|(step, _)| *step).collect::<Vec<_>>(),
        [
            "preset-templates",
            "skills",
            "skill-topic-assignments",
            "roles"
        ]
    );
    for (_, error) in failures {
        assert!(matches!(
            error,
            octipus_db::seed::SeedError::Db(sqlx::Error::PoolClosed)
        ));
    }
}
