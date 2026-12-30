//! CLI tool bridge regressions found in the item #73 review, Rust only: Node
//! is single-threaded, so these interleavings cannot occur in the peer.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::FutureExt as _;
use octipus_tools::cli_agent::bridge::{self, BridgeOptions, BridgeTool, CliToolBridge};
use serde_json::{Value, json};

async fn start(executions: Arc<AtomicUsize>, sentinel: Arc<()>) -> CliToolBridge {
    let tools: bridge::ToolsFn = Arc::new(|| {
        vec![BridgeTool::new(
            "write",
            "",
            json!({ "type": "object", "properties": {} }),
        )]
    });
    let execute: bridge::ExecuteFn = Arc::new(move |_, _| {
        let (executions, _sentinel) = (executions.clone(), sentinel.clone());
        async move {
            executions.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(json!({ "content": [{ "type": "text", "text": "ok" }] }))
        }
        .boxed()
    });
    bridge::start(BridgeOptions::new(tools, execute, Arc::new(|| true)))
        .await
        .unwrap()
}

async fn call(http: &reqwest::Client, bridge: &CliToolBridge, key: &str) -> Value {
    let res = http
        .post(format!("{}/call", bridge.url))
        .bearer_auth(&bridge.key)
        .json(&json!({ "name": "write", "arguments": { "clientRequestId": key } }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    res.json().await.unwrap()
}

/// Simultaneous retries of one key run the tool once; the rest join it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn simultaneous_same_key_requests_execute_once() {
    const ROUNDS: usize = 50;
    const RETRIES: usize = 8;
    let executions = Arc::new(AtomicUsize::new(0));
    let bridge = start(executions.clone(), Arc::new(())).await;
    let http = reqwest::Client::new();
    for round in 0..ROUNDS {
        let key = format!("k{round}");
        let replies =
            futures_util::future::join_all((0..RETRIES).map(|_| call(&http, &bridge, &key))).await;
        let replays = replies
            .iter()
            .filter(|r| r["content"].as_array().unwrap().len() == 2)
            .count();
        assert_eq!(replays, RETRIES - 1, "round {round}: {replies:?}");
    }
    assert_eq!(executions.load(Ordering::SeqCst), ROUNDS);
    bridge.close().await;
}

/// The retry cache must not keep the bridge (and its executor) alive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_bridge_releases_its_state_after_keyed_calls() {
    let sentinel = Arc::new(());
    let weak: Weak<()> = Arc::downgrade(&sentinel);
    let bridge = start(Arc::default(), sentinel).await;
    let http = reqwest::Client::new();
    for key in ["a", "a", "b"] {
        call(&http, &bridge, key).await;
    }
    bridge.close().await;
    drop(bridge);
    drop(http);
    // Spawned bookkeeping (deadline timers, cache cleanup) ends on its own.
    for _ in 0..50 {
        if weak.upgrade().is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("bridge state still alive after close and drop");
}

/// KI #56: one cancellation per expired approval. While a call waits for a
/// permission decision, concurrent expiries (the run's timer and a racing
/// second timeout) end it exactly once: one `end_approval_wait` wins, the
/// call answers the timeout refusal once, and the next approval wait of a
/// later call is again cancelled exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn each_expired_approval_cancels_its_call_once() {
    const RACERS: usize = 8;
    let started = Arc::new(tokio::sync::Notify::new());
    let executions = Arc::new(AtomicUsize::new(0));
    let tools: bridge::ToolsFn = Arc::new(|| {
        vec![BridgeTool::new(
            "write",
            "",
            json!({ "type": "object", "properties": {} }),
        )]
    });
    let (s, e) = (Arc::clone(&started), Arc::clone(&executions));
    let execute: bridge::ExecuteFn = Arc::new(move |_, _| {
        let (s, e) = (Arc::clone(&s), Arc::clone(&e));
        async move {
            e.fetch_add(1, Ordering::SeqCst);
            s.notify_one();
            // Held by the (never answered) approval; the next round's call
            // queues behind it.
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(json!({ "content": [{ "type": "text", "text": "ran" }] }))
        }
        .boxed()
    });
    let bridge = Arc::new(
        bridge::start(BridgeOptions::new(tools, execute, Arc::new(|| true)))
            .await
            .unwrap(),
    );
    let http = reqwest::Client::new();
    for round in 0..3 {
        let pending = {
            let (b, h) = (Arc::clone(&bridge), http.clone());
            tokio::spawn(async move {
                let res = h
                    .post(format!("{}/call", b.url))
                    .bearer_auth(&b.key)
                    .json(&json!({ "name": "write", "arguments": { "clientRequestId": format!("approval-{round}") } }))
                    .send()
                    .await
                    .unwrap();
                (res.status().as_u16(), res.text().await.unwrap())
            })
        };
        started.notified().await;
        bridge.set_approval_waiting(true);
        let reason = "Approval timed out. The command was not run.";
        let wins = futures_util::future::join_all((0..RACERS).map(|_| {
            let b = Arc::clone(&bridge);
            tokio::spawn(async move { b.end_approval_wait(reason) })
        }))
        .await
        .into_iter()
        .filter(|r| *r.as_ref().unwrap())
        .count();
        assert_eq!(wins, 1, "round {round}");
        let reply = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .expect("the cancelled call did not answer")
            .unwrap();
        let (status, text) = reply;
        println!("round {round}: {status} {text}");
        assert!(text.contains(reason), "round {round}: {text}");
        assert!(!text.contains("\"ran\""), "round {round}: {text}");
        // Nothing waits any more: a late expiry cancels nothing.
        assert!(!bridge.end_approval_wait(reason));
    }
    assert_eq!(executions.load(Ordering::SeqCst), 3);
    bridge.close().await;
}

/// A CLI agent's tools get the whole numbers it sent, it gets theirs, and its
/// retry key tells two of them apart.
#[tokio::test]
async fn whole_numbers_keep_their_digits() {
    let tools: bridge::ToolsFn = Arc::new(|| {
        vec![BridgeTool::new(
            "write",
            "",
            json!({ "type": "object", "properties": {} }),
        )]
    });
    let execute: bridge::ExecuteFn = Arc::new(|_, args| {
        async move { Ok(json!({ "content": [], "got": args, "next": 9_007_199_254_740_995_i64 })) }
            .boxed()
    });
    let bridge = bridge::start(BridgeOptions::new(tools, execute, Arc::new(|| true)))
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let send = async |id: &str| {
        let body = format!(r#"{{"name":"write","arguments":{{"id":{id},"clientRequestId":"k"}}}}"#);
        let res = http
            .post(format!("{}/call", bridge.url))
            .bearer_auth(&bridge.key)
            .body(body)
            .send()
            .await
            .unwrap();
        res.text().await.unwrap()
    };
    let first = send("9007199254740993").await;
    assert!(
        first.contains(r#""got":{"id":9007199254740993},"next":9007199254740995"#),
        "{first}"
    );
    let other = send("9007199254740992").await;
    assert!(other.contains("CLIENT_REQUEST_ID_REUSED"), "{other}");
    bridge.close().await;
}
