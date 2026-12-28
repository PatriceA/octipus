//! Scheduler ownership boundaries: consume handled types without damaging
//! foreign or malformed rows, and retain atomic ordering under row locks.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::time::{Duration, Instant};

use common::{Pg, repo_root};
use octipus_db::queue;
use serde_json::{Value, json};
use sqlx::PgPool;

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

async fn insert(db: &PgPool, topic: &str, score: i64, payload: &str) {
    sqlx::query("INSERT INTO kv_queue (queue, score, payload) VALUES ($1, $2, $3)")
        .bind(topic)
        .bind(score)
        .bind(payload)
        .execute(db)
        .await
        .unwrap();
}

#[tokio::test]
async fn filtering_preserves_malformed_foreign_and_not_yet_due_rows() {
    let (_pg, db) = migrated().await;
    let types = vec!["test:echo".to_owned(), "quoted'kind".to_owned()];
    let foreign = [
        "",
        "{",
        "undefined",
        "null",
        "[]",
        "42",
        "\"test:echo\"",
        r#"{"type":null}"#,
        r#"{"type":{}}"#,
        r#"{"type":["test:echo"]}"#,
        r#"{"type":"artifact:refresh"}"#,
    ];
    for raw in foreign {
        insert(&db, "tasks:queue", -1, raw).await;
    }
    let due = json!({"type": "test:echo", "id": "due"});
    let future = json!({"type": "quoted'kind", "id": "future"});
    insert(&db, "tasks:queue", 10, &due.to_string()).await;
    insert(&db, "tasks:queue", 11, &future.to_string()).await;
    insert(&db, "other:queue", 0, &due.to_string()).await;
    assert_eq!(
        queue::peek_of_types(&db, "tasks:queue", &[]).await.unwrap(),
        None
    );
    assert_eq!(
        queue::pop_of_types(&db, "tasks:queue", i64::MAX, &[])
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        queue::pop_of_types(&db, "tasks:queue", 9, &types)
            .await
            .unwrap(),
        None
    );
    // Peek is non-destructive and sees future rows; pop uses an inclusive due bound.
    assert_eq!(
        queue::peek_of_types(&db, "tasks:queue", &types)
            .await
            .unwrap(),
        Some(due.clone())
    );
    assert_eq!(
        queue::peek_of_types(&db, "tasks:queue", &types)
            .await
            .unwrap(),
        Some(due.clone())
    );
    assert_eq!(
        queue::pop_of_types(&db, "tasks:queue", 10, &types)
            .await
            .unwrap(),
        Some(due)
    );
    assert_eq!(
        queue::pop_of_types(&db, "tasks:queue", 10, &types)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        queue::peek_of_types(&db, "tasks:queue", &types)
            .await
            .unwrap(),
        Some(future.clone())
    );
    assert_eq!(
        queue::pop_of_types(&db, "tasks:queue", 11, &types)
            .await
            .unwrap(),
        Some(future)
    );
    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT payload FROM kv_queue WHERE queue = 'tasks:queue' ORDER BY seq")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(remaining, foreign);
    assert_eq!(queue::length(&db, "other:queue").await.unwrap(), 1);
    db.close().await;
    assert!(matches!(
        queue::pop_of_types(&db, "tasks:queue", 10, &types).await,
        Err(sqlx::Error::PoolClosed)
    ));
    assert!(matches!(
        queue::peek_of_types(&db, "tasks:queue", &types).await,
        Err(sqlx::Error::PoolClosed)
    ));
}

#[tokio::test]
async fn typed_pop_skips_locked_head_and_preserves_fifo_ties() {
    let (_pg, db) = migrated().await;
    let types = vec!["test:echo".to_owned()];
    for id in ["first", "second", "third"] {
        insert(
            &db,
            "tasks:queue",
            10,
            &json!({"type": "test:echo", "id": id}).to_string(),
        )
        .await;
    }
    let mut lock = db.begin().await.unwrap();
    sqlx::query("SELECT id FROM kv_queue WHERE queue = 'tasks:queue' ORDER BY score, seq LIMIT 1 FOR UPDATE")
        .fetch_one(&mut *lock).await.unwrap();
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        queue::pop_of_types(&db, "tasks:queue", 10, &types),
    )
    .await
    .expect("typed pop blocked on another consumer's row")
    .unwrap()
    .unwrap();
    assert_eq!(second["id"], "second");
    lock.rollback().await.unwrap();
    for id in ["first", "third"] {
        assert_eq!(
            queue::pop_of_types(&db, "tasks:queue", 10, &types)
                .await
                .unwrap()
                .unwrap()["id"],
            id
        );
    }
    assert_eq!(
        queue::pop_of_types(&db, "tasks:queue", 10, &types)
            .await
            .unwrap(),
        None
    );
    db.close().await;
}

#[tokio::test]
#[ignore = "opt-in typed scheduler dequeue timing; no machine-dependent threshold"]
async fn benchmark_typed_pop_behind_foreign_rows() {
    let (_pg, db) = migrated().await;
    for n in 0..128 {
        insert(&db, "tasks:queue", -1, r#"{"type":"artifact:refresh"}"#).await;
        insert(
            &db,
            "tasks:queue",
            0,
            &json!({"type": "test:echo", "id": n}).to_string(),
        )
        .await;
    }
    let types = vec!["test:echo".to_owned()];
    let start = Instant::now();
    for n in 0..128 {
        let task: Value = queue::pop_of_types(&db, "tasks:queue", 0, &types)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(task["id"], n);
    }
    eprintln!(
        "128 typed dequeues behind 128 foreign rows: {:?}",
        start.elapsed()
    );
    assert_eq!(queue::length(&db, "tasks:queue").await.unwrap(), 128);
    db.close().await;
}
