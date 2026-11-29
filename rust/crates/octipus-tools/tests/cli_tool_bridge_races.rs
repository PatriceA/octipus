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
