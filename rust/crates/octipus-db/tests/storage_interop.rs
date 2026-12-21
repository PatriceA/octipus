//! `kv_store`, `kv_queue` and `LISTEN`/`NOTIFY` shared with Node: what Rust
//! writes, Node's `PostgresStorageProvider` reads, and the reverse
//! (tests/storage-peer.ts). Needs Docker and the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Stdio;
use std::time::Duration;

use common::{Pg, node_command, repo_root};
use octipus_db::{kv, pubsub, queue};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, BufReader};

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

fn peer() -> std::path::PathBuf {
    repo_root().join("rust/crates/octipus-db/tests/storage-peer.ts")
}

/// Run `ops` in Node; one result per op.
fn node(pg: &Pg, ops: &Value) -> Vec<Value> {
    let out = node_command(&pg.url, &peer())
        .arg(ops.to_string())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "storage peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

#[tokio::test]
async fn kv_keys_cross_both_ways() {
    let (pg, db) = migrated().await;
    kv::set(&db, "a", "v1", 0).await.unwrap();
    kv::set(&db, "b", "v2", 60).await.unwrap();
    // TTLs count down while Node starts; under a loaded gate that takes seconds.
    let set_b = std::time::Instant::now();
    assert_eq!(kv::increment(&db, "c:n", 5).await.unwrap(), 5);
    kv::set(&db, "f", "owner-1", 60).await.unwrap();

    let got = node(
        &pg,
        &json!([
            ["get", "a"],
            ["ttl", "b"],
            ["incr", "c", "n", 2],
            ["take", "a"],
            ["get", "a"],
            ["set", "d", "node", 0],
            ["set", "e", "x", 30],
            ["get", "f"]
        ]),
    );
    assert_eq!(got[0], "v1");
    let floor = 59 - i64::try_from(set_b.elapsed().as_secs()).unwrap();
    assert!(
        got[1].as_i64().is_some_and(|t| (floor..=60).contains(&t)),
        "{}",
        got[1]
    );
    assert_eq!(got[2], 7);
    assert_eq!(got[3], "v1");
    assert_eq!(got[4], Value::Null);
    assert_eq!(got[7], "owner-1");

    assert_eq!(kv::get(&db, "a").await.unwrap(), None);
    assert_eq!(kv::get(&db, "d").await.unwrap().as_deref(), Some("node"));
    assert_eq!(kv::ttl(&db, "d").await.unwrap(), -1);
    // Node set "e" after `set_b`, so that bounds its countdown too.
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
    assert_eq!(
        node(&pg, &json!([["get", "b"], ["ttl", "b"]])),
        vec![Value::Null, json!(-2)]
    );
    assert!(kv::set_if_absent(&db, "b", "again", 0).await.unwrap());
    kv::expire(&db, "b", -1).await.unwrap();
    assert_eq!(kv::sweep(&db).await.unwrap(), 1);
    db.close().await;
}

#[tokio::test]
async fn queue_items_cross_both_ways() {
    let (pg, db) = migrated().await;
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
    let got = node(
        &pg,
        &json!([
            ["pop", "jobs", now],
            ["pop", "jobs", now],
            ["pop", "jobs", now],
            ["pop", "jobs", null],
            ["pop", "jobs", null]
        ]),
    );
    assert_eq!(
        got,
        vec![
            json!({"job": "b"}),
            json!({"job": "a"}),
            Value::Null,
            json!({"job": "parked"}),
            Value::Null
        ]
    );

    node(
        &pg,
        &json!([["push", "back", {"n": 1}, 0, null], ["push", "back", "raw", 1, null], ["push", "back", [1, 2], 0, later]]),
    );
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
    db.close().await;
}

#[tokio::test]
async fn pubsub_messages_cross_both_ways_including_spills() {
    let (pg, db) = migrated().await;
    // Hashed channel name (":" is not an identifier char); the big body spills to kv_store.
    let channel = "interop:events";
    let small = json!({"n": 1, "text": "ü"});
    let big = json!({"blob": "x".repeat(8000)});

    // Node publishes, Rust receives.
    let mut sub = pubsub::Subscriber::connect(&db).await.unwrap();
    sub.subscribe(channel).await.unwrap();
    node(
        &pg,
        &json!([
            ["publish", channel, small],
            ["publish", channel, big],
            ["publish", channel, "plain"]
        ]),
    );
    let id = pubsub::channel_identifier(channel);
    let mut recv = async || {
        tokio::time::timeout(Duration::from_secs(30), sub.recv())
            .await
            .expect("no notification from Node within 30 s")
            .unwrap()
    };
    assert_eq!(recv().await, (id.clone(), small.clone()));
    assert_eq!(recv().await, (id.clone(), big.clone()));
    assert_eq!(recv().await, (id, json!("plain")));
    sub.unsubscribe(channel).await.unwrap();
    drop(sub); // holds a pool connection: `db.close()` would wait for it

    // Rust publishes, Node receives.
    let mut child = tokio::process::Command::from(node_command(&pg.url, &peer()))
        .kill_on_drop(true)
        .args(["subscribe", channel, "3"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("Node subscriber not ready within 30 s")
            .unwrap()
            .as_deref(),
        Some("ready")
    );
    for m in [&small, &big, &json!("plain")] {
        pubsub::publish(&db, channel, m).await.unwrap();
    }
    // Node's `dispatch` reads a spill asynchronously, so a later small message
    // can overtake it on the Node side: compare as a multiset.
    let mut got = Vec::new();
    for _ in 0..3 {
        got.push(
            tokio::time::timeout(Duration::from_secs(30), lines.next_line())
                .await
                .expect("Node subscriber did not receive message within 30 s")
                .unwrap()
                .expect("Node subscriber exited before receiving all messages"),
        );
    }
    let mut want: Vec<String> = [small, big, json!("plain")]
        .iter()
        .map(Value::to_string)
        .collect();
    got.sort();
    want.sort();
    assert!(
        got == want,
        "Node received other messages than Rust published"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("Node subscriber did not exit within 30 s")
            .unwrap()
            .success()
    );
    db.close().await;
}
