//! The relay against a throwaway Postgres: enroll, poll, enqueue, ack, disable.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../crates/octipus-db/tests/common/mod.rs"]
mod common;
mod push;

use std::time::{Duration, Instant};

use octipus_relay::Relay;
use serde_json::{Value, json};

async fn start(pg: &common::Pg) -> (Relay, String) {
    let relay = Relay::connect(&pg.url, "https://relay.test".into())
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(octipus_relay::serve(
        relay.clone(),
        listener,
        std::future::pending(),
    ));
    (relay, base)
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario, in order
async fn enroll_poll_enqueue_ack_and_disable() {
    let pg = common::Pg::start();
    let (relay, base) = start(&pg).await;
    let http = reqwest::Client::new();
    let get = |path: &str, token: &str| http.get(format!("{base}{path}")).bearer_auth(token).send();

    assert_eq!(
        http.get(format!("{base}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Enroll: the invite works once.
    let invite = octipus_relay::create_invite(&relay.db, Duration::from_secs(60), "test")
        .await
        .unwrap();
    let enroll = |invite: String| {
        http.post(format!("{base}/v1/enroll"))
            .json(&json!({"invite": invite, "name": "workstation"}))
            .send()
    };
    let res = enroll(invite.clone()).await.unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    let id = body["instance_id"].as_str().unwrap().to_owned();
    let token = body["token"].as_str().unwrap().to_owned();
    assert_eq!(enroll(invite).await.unwrap().status(), 403, "single use");
    assert_eq!(enroll("nope".into()).await.unwrap().status(), 403);
    assert_eq!(get("/v1/me", "wrong").await.unwrap().status(), 401);
    let me: Value = get("/v1/me", &token).await.unwrap().json().await.unwrap();
    assert_eq!(me["instance_id"], id.as_str());
    assert_eq!(me["name"], "workstation");

    // An empty queue answers after the timeout with no rows.
    let t = Instant::now();
    let empty: Value = get("/v1/poll?timeout=1", &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty, json!({"rows": []}));
    assert!(t.elapsed() >= Duration::from_millis(900));

    // A waiting poll is woken by an enqueue, long before its timeout.
    let waiting = tokio::spawn(get("/v1/poll?timeout=20", &token));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = Instant::now();
    let first = octipus_relay::enqueue_json(&relay.db, &id, "test", &json!({"n": 1}))
        .await
        .unwrap();
    let woke: Value = waiting.await.unwrap().unwrap().json().await.unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert_eq!(
        woke,
        json!({"rows": [{"seq": first, "kind": "test", "body": {"n": 1}}]})
    );

    // Raw bytes come as base64, even when they parse as JSON; `after`
    // acknowledges (deletes) what came before.
    let second = octipus_relay::enqueue(&relay.db, &id, "raw", b"{}")
        .await
        .unwrap();
    let next: Value = get(&format!("/v1/poll?after={first}&timeout=1"), &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        next,
        json!({"rows": [{"seq": second, "kind": "raw", "body_b64": "e30="}]})
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM queue")
        .fetch_one(&relay.db)
        .await
        .unwrap();
    assert_eq!(left, 1, "the first row is acknowledged");

    // A cursor past the relay's last seq (a restored relay database) is
    // refused instead of deleting rows the instance never saw.
    let stale = get("/v1/poll?after=999&timeout=0", &token).await.unwrap();
    assert_eq!(stale.status(), 409);

    // An enqueue that took its seq first holds the instance row until it
    // commits, so a later enqueue cannot commit a higher seq before it.
    let mut held = relay.db.begin().await.unwrap();
    let third: i64 = sqlx::query_scalar(
        "UPDATE instances SET next_seq = next_seq + 1 WHERE id = $1::uuid RETURNING next_seq",
    )
    .bind(&id)
    .fetch_one(&mut *held)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO queue (instance_id, seq, kind, body) VALUES ($1::uuid, $2, 'slow', '')",
    )
    .bind(&id)
    .bind(third)
    .execute(&mut *held)
    .await
    .unwrap();
    let later = tokio::spawn({
        let (db, id) = (relay.db.clone(), id.clone());
        async move { octipus_relay::enqueue(&db, &id, "fast", b"").await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !later.is_finished(),
        "the later enqueue waits for the earlier one"
    );
    held.commit().await.unwrap();
    let fourth = later.await.unwrap().unwrap();
    assert_eq!(fourth, third + 1);
    let both: Value = get(&format!("/v1/poll?after={second}&timeout=0"), &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let seqs: Vec<i64> = both["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, [third, fourth]);
    sqlx::query("DELETE FROM queue WHERE seq > $1")
        .bind(second)
        .execute(&relay.db)
        .await
        .unwrap();

    // A full queue refuses.
    sqlx::query("UPDATE instances SET limits = '{\"queue_depth\": 0}'")
        .execute(&relay.db)
        .await
        .unwrap();
    assert!(matches!(
        octipus_relay::enqueue(&relay.db, &id, "x", b"{}").await,
        Err(octipus_relay::Error::TooMany(_))
    ));

    // Disabled: 403 for its calls and nothing queued for it.
    assert!(
        octipus_relay::set_disabled(&relay.db, &id, true)
            .await
            .unwrap()
    );
    assert_eq!(
        get("/v1/poll?timeout=0", &token).await.unwrap().status(),
        403
    );
    assert!(matches!(
        octipus_relay::enqueue(&relay.db, &id, "x", b"{}").await,
        Err(octipus_relay::Error::Forbidden(_))
    ));
    assert!(
        octipus_relay::set_disabled(&relay.db, &id, false)
            .await
            .unwrap()
    );
    assert_eq!(get("/v1/me", &token).await.unwrap().status(), 200);

    // Leaving removes the instance and its queue.
    let res = http
        .delete(format!("{base}/v1/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 204);
    assert_eq!(get("/v1/me", &token).await.unwrap().status(), 401);
    let (instances, queued): (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM instances), (SELECT count(*) FROM queue)")
            .fetch_one(&relay.db)
            .await
            .unwrap();
    assert_eq!((instances, queued), (0, 0));
    assert_eq!(octipus_relay::list(&relay.db).await.unwrap().len(), 0);
}
