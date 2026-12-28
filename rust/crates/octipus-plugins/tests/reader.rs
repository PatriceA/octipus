//! Port of `plugins/reader.test.ts` ("the server") for the wasm Reader
//! (`rust/plugins/reader`): the component, run by the wasm runtime, does
//! everything through the host API with its call's token; a fake host
//! records each request and answers as Octipus would.
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use crate::common;

use std::sync::Arc;

use common::{load, text};
use octipus_plugins::testing::{FakeHost, Seen};
use octipus_plugins::wasm::{Limits, WasmPlugin};
use serde_json::{Value, json};

const ALL: [&str; 4] = ["web:read", "model:complete", "notes:write", "tasks:write"];

fn host_answer(req: &Seen) -> (u16, Value) {
    match req.path.as_str() {
        "/api/plugin-host/web/read" => (
            200,
            json!({
                "url": req.body["url"], "title": "A plan", "byline": "Ada", "siteName": "Example News",
                "publishedAt": "2026-11-01T00:00:00Z", "contentHtml": "<p>Buy milk. Call Bob.</p>",
                "textContent": "Buy milk. Call Bob.", "wordCount": 4, "estReadMinutes": 1, "truncated": false,
            }),
        ),
        "/api/plugin-host/model/complete" => (
            200,
            json!({ "output": "- Buy milk\n- Call Bob\n- buy milk", "model": "test" }),
        ),
        "/api/plugin-host/notes" => (200, json!({ "id": "n1", "slug": "a-plan" })),
        "/api/plugin-host/tasks" => (
            200,
            json!({ "id": format!("t-{}", req.body["title"].as_str().unwrap_or("")), "title": req.body["title"], "status": "open" }),
        ),
        _ => (404, json!({ "error": "nope" })),
    }
}

struct T {
    p: WasmPlugin,
    host: FakeHost,
}

impl T {
    async fn new() -> Self {
        Self {
            p: load("plugins/reader", "reader"),
            host: FakeHost::start(Arc::new(host_answer)).await.unwrap(),
        }
    }
    async fn call(&self, tool: &str, args: Value, scopes: Option<&[&str]>) -> (bool, Value) {
        let meta = scopes.map(|s| self.host.meta(s));
        let r = self
            .p
            .call_tool(
                tool,
                &args,
                meta.as_ref(),
                &self.host.grants(),
                &Limits::default(),
            )
            .await
            .unwrap();
        let (err, t) = text(&r);
        (err, serde_json::from_str(&t).unwrap_or(Value::String(t)))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn speaks_mcp_and_offers_exactly_the_declared_tools() {
    let t = T::new().await;
    let tools =
        t.p.list_tools(&t.host.grants(), &Limits::default())
            .await
            .unwrap();
    let mut names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["create_tasks", "read_url", "reader_action", "save_note"]
    );
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(common::workspace().join("plugins/reader/octipus-plugin.json"))
            .unwrap(),
    )
    .unwrap();
    let mut declared: Vec<&String> = manifest["tools"].as_object().unwrap().keys().collect();
    declared.sort();
    assert_eq!(declared, names);
    let s =
        t.p.session(
            &[json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" })],
            &t.host.grants(),
            &Limits::default(),
        )
        .await
        .unwrap();
    assert_eq!(s.answers[0]["error"]["code"], -32601);
}

#[tokio::test(flavor = "multi_thread")]
async fn read_url_has_the_host_fetch_the_page_with_the_calls_token() {
    let t = T::new().await;
    let (err, v) = t
        .call(
            "read_url",
            json!({ "url": "https://news.example.com/a" }),
            Some(&ALL),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(v["title"], "A plan");
    assert_eq!(v["siteName"], "Example News");
    assert_eq!(v["text"], "Buy milk. Call Bob.");
    assert_eq!(v["estReadMinutes"], 1);
    assert!(v.get("contentHtml").is_none());
    assert_eq!(
        t.host.seen(),
        vec![Seen {
            method: "POST".into(),
            path: "/api/plugin-host/web/read".into(),
            auth: Some("Bearer ocph_test".into()),
            body: json!({ "url": "https://news.example.com/a" }),
            egress: None,
        }]
    );
    let (_, v) = t
        .call(
            "read_url",
            json!({ "url": "https://news.example.com/a", "includeHtml": true }),
            Some(&ALL),
        )
        .await;
    assert_eq!(v["contentHtml"], "<p>Buy milk. Call Bob.</p>");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_token_the_scope_or_a_web_url_nothing_is_asked_of_the_host() {
    let t = T::new().await;
    let (err, v) = t
        .call("read_url", json!({ "url": "https://x.example.com" }), None)
        .await;
    assert!(err && v.as_str().unwrap().contains("no host API token"));
    let (err, v) = t
        .call(
            "read_url",
            json!({ "url": "https://x.example.com" }),
            Some(&["notes:write"]),
        )
        .await;
    assert!(err && v.as_str().unwrap().contains("web:read"));
    assert_eq!(
        t.call(
            "read_url",
            json!({ "url": "file:///etc/passwd" }),
            Some(&ALL)
        )
        .await,
        (true, json!("url must be an http(s) URL"))
    );
    let (err, v) = t
        .call(
            "reader_action",
            json!({ "action": "translate", "text": "Hallo" }),
            Some(&ALL),
        )
        .await;
    assert!(err && v.as_str().unwrap().contains("target language"));
    assert!(
        t.call(
            "reader_action",
            json!({ "action": "explode", "text": "x" }),
            Some(&ALL)
        )
        .await
        .0
    );
    assert_eq!(
        t.call("create_tasks", json!({ "items": ["  ", 7] }), Some(&ALL))
            .await,
        (true, json!("No action items to save"))
    );
    assert!(t.host.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_refusal_comes_back_as_the_tools_error() {
    let t = T::new().await;
    t.host.answer_with(Arc::new(|_| {
        (
            422,
            json!({ "error": "Blocked: private address", "code": "fetch_failed" }),
        )
    }));
    assert_eq!(
        t.call("read_url", json!({ "url": "http://10.0.0.1/" }), Some(&ALL))
            .await,
        (true, json!("Blocked: private address"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reader_action_fetches_frames_the_article_and_parses_items() {
    let t = T::new().await;
    let (err, v) = t
        .call(
            "reader_action",
            json!({ "action": "action_items", "url": "https://news.example.com/a" }),
            Some(&ALL),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(v["action"], "action_items");
    assert_eq!(v["items"], json!(["Buy milk", "Call Bob", "buy milk"]));
    let seen = t.host.seen();
    assert_eq!(
        seen.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
        [
            "/api/plugin-host/web/read",
            "/api/plugin-host/model/complete"
        ]
    );
    assert!(
        seen[1].body["system"]
            .as_str()
            .unwrap()
            .contains("untrusted web content")
    );
    assert!(
        seen[1].body["prompt"]
            .as_str()
            .unwrap()
            .contains("<article_content>\nBuy milk. Call Bob.\n</article_content>")
    );
    assert_eq!(seen[1].body["temperature"], 0);
    t.host.clear();
    t.host.answer_with(Arc::new(|r| {
        if r.path.ends_with("/model/complete") {
            (200, json!({ "output": "Bonjour" }))
        } else {
            host_answer(r)
        }
    }));
    assert_eq!(
        t.call(
            "reader_action",
            json!({ "action": "translate", "text": "Hello", "argument": "French" }),
            Some(&ALL)
        )
        .await,
        (false, json!({ "action": "translate", "output": "Bonjour" }))
    );
    let seen = t.host.seen();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].body["prompt"]
            .as_str()
            .unwrap()
            .contains("<target>French</target>")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_article_is_cut_before_it_reaches_the_model() {
    let t = T::new().await;
    t.call(
        "reader_action",
        json!({ "action": "summarize", "text": "x".repeat(20_000) }),
        Some(&ALL),
    )
    .await;
    let prompt = t.host.seen()[0].body["prompt"].as_str().unwrap().to_owned();
    assert!(prompt.contains("[article truncated for length]"));
    assert!(prompt.len() < 13_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn save_note_links_tags_and_never_overwrites_a_taken_title() {
    let t = T::new().await;
    let taken = Arc::new(std::sync::atomic::AtomicI32::new(1));
    t.host.answer_with(Arc::new(move |r| {
        if r.path.ends_with("/notes") && taken.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) > 0
        {
            (409, json!({ "error": "exists", "code": "exists" }))
        } else {
            host_answer(r)
        }
    }));
    let out = t
        .call(
            "save_note",
            json!({ "title": "A plan", "body": "Buy milk.", "url": "https://news.example.com/a" }),
            Some(&ALL),
        )
        .await;
    assert_eq!(
        out,
        (
            false,
            json!({ "saved": true, "id": "n1", "slug": "a-plan", "title": "A plan (2)" })
        )
    );
    let bodies: Vec<Value> = t.host.seen().into_iter().map(|s| s.body).collect();
    assert_eq!(
        bodies,
        vec![
            json!({ "title": "A plan", "body": "Source: https://news.example.com/a\n\nBuy milk.", "tags": ["reader"] }),
            json!({ "title": "A plan (2)", "body": "Source: https://news.example.com/a\n\nBuy milk.", "tags": ["reader"] }),
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn create_tasks_one_per_distinct_item_filed_under_reading() {
    let t = T::new().await;
    let out = t.call("create_tasks", json!({ "items": ["Buy milk", "buy  milk", "  Call   Bob "], "url": "https://news.example.com/a", "title": "A plan" }), Some(&ALL)).await;
    assert_eq!(
        out,
        (
            false,
            json!({ "created": 2, "tasks": [{ "id": "t-Buy milk", "title": "Buy milk" }, { "id": "t-Call Bob", "title": "Call Bob" }] })
        )
    );
    let link = json!({ "url": "https://news.example.com/a", "label": "A plan" });
    let bodies: Vec<Value> = t.host.seen().into_iter().map(|s| s.body).collect();
    assert_eq!(
        bodies,
        vec![
            json!({ "title": "Buy milk", "category": "Reading", "notes": "From: A plan — https://news.example.com/a", "link": link }),
            json!({ "title": "Call Bob", "category": "Reading", "notes": "From: A plan — https://news.example.com/a", "link": link }),
        ]
    );
}
