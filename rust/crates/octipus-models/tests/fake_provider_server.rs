//! The shared scripted provider (`tests/common/fake_provider.rs`) answers as
//! recorded in `tests/fixtures/fake-provider.json`: status, content type and
//! body byte for byte, the request log and the unmatched requests.
//!
//! Recorded twice with equal results from the port's TypeScript fake provider
//! at 1375058221fc9d4b766ced6450cf7d1bac20226f, the server it replaces.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/fake_provider.rs"]
mod fake_provider;

use std::time::{Duration, Instant};

use fake_provider::FakeProvider;
use serde_json::{Value, json};

/// JSON with every number as a double: a vector's zero prints as `0` or `0.0`.
fn numbers(text: &str) -> Value {
    fn walk(v: &mut Value) {
        match v {
            Value::Number(n) => *v = json!(n.as_f64().unwrap()),
            Value::Array(a) => a.iter_mut().for_each(walk),
            Value::Object(o) => o.values_mut().for_each(walk),
            _ => {}
        }
    }
    let mut v = serde_json::from_str(text).unwrap();
    walk(&mut v);
    v
}

#[tokio::test]
async fn answers_as_recorded() {
    let groups: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/fake-provider.json")).unwrap();
    let client = reqwest::Client::new();
    let mut count = 0;
    for g in groups {
        let name = g["name"].as_str().unwrap();
        let fake = FakeProvider::start(g["script"].clone()).await;
        for x in g["exchanges"].as_array().unwrap() {
            let (method, path) = (x["method"].as_str().unwrap(), x["path"].as_str().unwrap());
            let mut request =
                client.request(method.parse().unwrap(), format!("{}{path}", fake.url));
            if let Some(body) = x["body"].as_str() {
                request = request.body(body.to_owned());
            }
            let r = request.send().await.unwrap();
            let at = format!("{name}: {method} {path} {}", x["body"]);
            assert_eq!(json!(r.status().as_u16()), x["status"], "{at}");
            assert_eq!(
                r.headers()["content-type"],
                x["contentType"].as_str().unwrap(),
                "{at}"
            );
            let (got, want) = (r.text().await.unwrap(), x["reply"].as_str().unwrap());
            if path.contains("/embed") && x["status"] == 200 {
                // Not assert_eq: a vector has 512 numbers.
                assert!(numbers(&got) == numbers(want), "{at}: another vector");
            } else {
                assert_eq!(got, want, "{at}");
            }
            count += 1;
        }
        let report = fake.report();
        assert_eq!(report["log"], g["log"], "{name}");
        assert_eq!(report["unmatched"], g["unmatched"], "{name}");
    }
    assert_eq!(count, 169);
}

#[tokio::test]
async fn a_delayed_reply_does_not_hold_up_another() {
    let fake = FakeProvider::start(json!({ "rules": [
        { "match": { "lastUser": "slow" }, "reply": { "text": "slow", "delayMs": 300 } },
        { "reply": { "text": "fast" } },
    ] }))
    .await;
    let ask = async |q: &str| {
        let body = json!({ "model": "m", "messages": [{ "role": "user", "content": q }] });
        let sent = reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", fake.url))
            .body(body.to_string());
        let text = sent.send().await.unwrap().text().await.unwrap();
        (text, Instant::now())
    };
    let start = Instant::now();
    let ((slow, slow_at), (fast, fast_at)) = tokio::join!(ask("slow"), ask("quick"));
    assert!(slow.contains("slow") && fast.contains("fast"));
    assert!(fast_at < slow_at);
    assert!(slow_at - start >= Duration::from_millis(300));
    assert_eq!(fake.finish().len(), 2);
}

#[tokio::test]
#[should_panic(expected = "unmatched requests")]
async fn finish_refuses_unmatched_requests() {
    let fake = FakeProvider::start(json!({ "rules": [] })).await;
    let answer = reqwest::get(format!("{}/unexpected", fake.url)).await;
    assert_eq!(answer.unwrap().status(), 404);
    fake.finish();
}
