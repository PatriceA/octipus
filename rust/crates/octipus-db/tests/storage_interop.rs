//! `kv_store`, `kv_queue` and `LISTEN`/`NOTIFY` between two connection pools
//! on one database, as two backend processes share it. Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::time::Duration;

use common::{Pg, repo_root};
use octipus_db::{kv, pubsub, queue};
use serde_json::json;
use sqlx::PgPool;

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    (pg, pool)
}

#[tokio::test]
async fn kv_keys_are_shared_between_pools() {
    let (pg, db) = migrated().await;
    let other = PgPool::connect(&pg.url).await.unwrap();
    kv::set(&db, "a", "v1", 0).await.unwrap();
    kv::set(&db, "b", "v2", 60).await.unwrap();
    // TTLs count down; under a loaded gate a step can take seconds.
    let set_b = std::time::Instant::now();
    assert_eq!(kv::increment(&db, "c:n", 5).await.unwrap(), 5);
    kv::set(&db, "f", "owner-1", 60).await.unwrap();

    assert_eq!(kv::get(&other, "a").await.unwrap().as_deref(), Some("v1"));
    let ttl = kv::ttl(&other, "b").await.unwrap();
    let floor = 59 - i64::try_from(set_b.elapsed().as_secs()).unwrap();
    assert!((floor..=60).contains(&ttl), "{ttl}");
    assert_eq!(kv::increment(&other, "c:n", 2).await.unwrap(), 7);
    assert_eq!(kv::take(&other, "a").await.unwrap().as_deref(), Some("v1"));
    assert_eq!(kv::get(&other, "a").await.unwrap(), None);
    kv::set(&other, "d", "other", 0).await.unwrap();
    kv::set(&other, "e", "x", 30).await.unwrap();
    assert_eq!(
        kv::get(&other, "f").await.unwrap().as_deref(),
        Some("owner-1")
    );

    assert_eq!(kv::get(&db, "a").await.unwrap(), None);
    assert_eq!(kv::get(&db, "d").await.unwrap().as_deref(), Some("other"));
    assert_eq!(kv::ttl(&db, "d").await.unwrap(), -1);
    // The other pool set "e" after `set_b`, so that bounds its countdown too.
    let floor = 29 - i64::try_from(set_b.elapsed().as_secs()).unwrap();
    assert!((floor..=30).contains(&kv::ttl(&db, "e").await.unwrap()));
    assert_eq!(kv::get(&db, "c:n").await.unwrap().as_deref(), Some("7"));
    assert_eq!(kv::take(&db, "e").await.unwrap().as_deref(), Some("x"));
    assert_eq!(kv::take(&db, "e").await.unwrap(), None);
    // Claims: a live foreign value blocks, an equal one renews, an absent one is taken.
    assert!(!kv::set_if_absent(&db, "f", "owner-2", 60).await.unwrap());
    assert!(
        !kv::set_if_absent_or_equal(&db, "f", "owner-2", 60)
            .await
            .unwrap()
    );
    assert!(
        kv::set_if_absent_or_equal(&db, "f", "owner-1", 60)
            .await
            .unwrap()
    );
    assert!(kv::set_if_absent(&db, "e", "mine", 60).await.unwrap());
    // An expired key is absent for reads, claims and the sweep.
    sqlx::query("UPDATE kv_store SET expires_at = now() - interval '1 second' WHERE key = 'b'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(kv::get(&other, "b").await.unwrap(), None);
    assert_eq!(kv::ttl(&other, "b").await.unwrap(), -2);
    assert!(kv::set_if_absent(&db, "b", "again", 0).await.unwrap());
    kv::expire(&db, "b", -1).await.unwrap();
    assert_eq!(kv::sweep(&db).await.unwrap(), 1);
    other.close().await;
    db.close().await;
}

#[tokio::test]
async fn queue_items_are_shared_between_pools() {
    let (pg, db) = migrated().await;
    let other = PgPool::connect(&pg.url).await.unwrap();
    let later = queue::now_ms() + 3_600_000;
    queue::push(&db, "jobs", &json!({"job": "a"}), 0, None)
        .await
        .unwrap();
    queue::push(&db, "jobs", &json!({"job": "b"}), 2, None)
        .await
        .unwrap();
    queue::push(&db, "jobs", &json!({"job": "parked"}), 9, Some(later))
        .await
        .unwrap();
    let now = queue::now_ms();
    for (at, want) in [
        (Some(now), Some(json!({"job": "b"}))),
        (Some(now), Some(json!({"job": "a"}))),
        (Some(now), None),
        (None, Some(json!({"job": "parked"}))),
        (None, None),
    ] {
        assert_eq!(queue::pop(&other, "jobs", at).await.unwrap(), want);
    }

    for (item, priority, at) in [
        (json!({"n": 1}), 0, None),
        (json!("raw"), 1, None),
        (json!([1, 2]), 0, Some(later)),
    ] {
        queue::push(&other, "back", &item, priority, at)
            .await
            .unwrap();
    }
    assert_eq!(queue::length(&db, "back").await.unwrap(), 3);
    assert_eq!(queue::peek(&db, "back").await.unwrap(), Some(json!("raw")));
    assert_eq!(
        queue::pop(&db, "back", Some(queue::now_ms()))
            .await
            .unwrap(),
        Some(json!("raw"))
    );
    assert_eq!(
        queue::pop(&db, "back", Some(queue::now_ms()))
            .await
            .unwrap(),
        Some(json!({"n": 1}))
    );
    assert_eq!(
        queue::pop(&db, "back", Some(queue::now_ms()))
            .await
            .unwrap(),
        None
    );
    queue::clear(&db, "back").await.unwrap();
    assert_eq!(queue::length(&db, "back").await.unwrap(), 0);
    other.close().await;
    db.close().await;
}

#[tokio::test]
async fn pubsub_messages_reach_another_pool_including_spills() {
    let (pg, db) = migrated().await;
    let other = PgPool::connect(&pg.url).await.unwrap();
    // Hashed channel name (":" is not an identifier char); the big body spills to kv_store.
    let channel = "interop:events";
    let small = json!({"n": 1, "text": "ü"});
    let big = json!({"blob": "x".repeat(8000)});

    let mut sub = pubsub::Subscriber::connect(&db).await.unwrap();
    sub.subscribe(channel).await.unwrap();
    for m in [&small, &big, &json!("plain")] {
        pubsub::publish(&other, channel, m).await.unwrap();
    }
    let id = pubsub::channel_identifier(channel);
    let mut recv = async || {
        tokio::time::timeout(Duration::from_secs(30), sub.recv())
            .await
            .expect("no notification within 30 s")
            .unwrap()
    };
    assert_eq!(recv().await, (id.clone(), small.clone()));
    assert_eq!(recv().await, (id.clone(), big.clone()));
    assert_eq!(recv().await, (id, json!("plain")));
    sub.unsubscribe(channel).await.unwrap();
    drop(sub); // holds a pool connection: `db.close()` would wait for it
    other.close().await;
    db.close().await;
}
