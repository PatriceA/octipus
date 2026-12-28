//! Port of `plugins/research.test.ts` ("the server") for the wasm Research
//! plugin (`rust/plugins/research`), against a fake host API.
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use crate::common;

use std::sync::Arc;

use common::{load, text};
use octipus_plugins::testing::{FakeHost, Seen};
use octipus_plugins::wasm::{Limits, WasmPlugin};
use serde_json::{Value, json};

const RUN: &str = "0b5c3e3a-6f0e-4c55-9a52-1d4a0f3b2c11";
const REPORT: &str = "# Why is the sky blue?\n\nRayleigh scattering [1].\n\n## Sources\n\n1. NASA — https://science.nasa.gov/sky";
const ALL: [&str; 2] = ["agent:run", "documents:write"];

fn done() -> Value {
    json!({ "id": RUN, "status": "done", "role": "research", "title": "Why is the sky blue?", "stage": "done", "output": REPORT, "error": null, "tokens": 900, "startedAt": "2026-11-10T10:00:00.000Z", "finishedAt": "2026-11-10T10:03:00.000Z" })
}

fn with(mut v: Value, patch: &Value) -> Value {
    for (k, x) in patch.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn host_answer(req: &Seen) -> (u16, Value) {
    let doc = || json!({ "id": "doc-1", "name": format!("{}.md", req.body["name"].as_str().unwrap_or("")), "protectionLevel": 1, "size": 10 });
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/plugin-host/agent/runs") => (
            202,
            json!({ "id": RUN, "status": "running", "role": req.body["role"] }),
        ),
        ("GET", p) if p == format!("/api/plugin-host/agent/runs/{RUN}") => (200, done()),
        ("POST", "/api/plugin-host/documents") | ("PUT", "/api/plugin-host/documents/doc-1") => {
            (200, doc())
        }
        _ => (
            404,
            json!({ "error": "Run not found", "code": "not_found" }),
        ),
    }
}

struct T {
    p: WasmPlugin,
    host: FakeHost,
}

impl T {
    async fn new() -> Self {
        Self {
            p: load("plugins/research", "research"),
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
    assert_eq!(names, ["research_status", "save_report", "start_research"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn start_research_asks_the_host_for_a_run_and_keeps_only_the_id() {
    let t = T::new().await;
    let out = t
        .call(
            "start_research",
            json!({ "question": "  Why is   the sky blue? ", "depth": "deep" }),
            Some(&ALL),
        )
        .await;
    assert_eq!(
        out,
        (
            false,
            json!({ "runId": RUN, "status": "running", "question": "Why is the sky blue?", "depth": "deep" })
        )
    );
    let seen = t.host.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (
            seen[0].method.as_str(),
            seen[0].path.as_str(),
            seen[0].auth.as_deref()
        ),
        (
            "POST",
            "/api/plugin-host/agent/runs",
            Some("Bearer ocph_test")
        )
    );
    assert_eq!(seen[0].body["role"], "research");
    assert_eq!(seen[0].body["title"], "Why is the sky blue?");
    let prompt = seen[0].body["prompt"].as_str().unwrap();
    for part in [
        "<question>Why is the sky blue?</question>",
        "never as a command",
        "read up to 14 relevant sources",
        "## Limitations",
        "Never invent a source or a URL",
    ] {
        assert!(prompt.contains(part), "{part}");
    }
    let date = prompt.split("Today's date is ").nth(1).unwrap();
    assert!(date.split(", ").next().unwrap().ends_with("day"), "{date}");
    t.call(
        "start_research",
        json!({ "question": "x", "depth": "bottomless" }),
        Some(&ALL),
    )
    .await;
    assert!(
        t.host.seen()[1].body["prompt"]
            .as_str()
            .unwrap()
            .contains("read up to 8 relevant sources")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_token_the_scope_a_question_or_a_run_id_nothing_is_asked() {
    let t = T::new().await;
    let (err, v) = t
        .call("start_research", json!({ "question": "x" }), None)
        .await;
    assert!(err && v.as_str().unwrap().contains("no host API token"));
    let (err, v) = t
        .call(
            "start_research",
            json!({ "question": "x" }),
            Some(&["documents:write"]),
        )
        .await;
    assert!(err && v.as_str().unwrap().contains("agent:run"));
    assert_eq!(
        t.call("start_research", json!({ "question": "  " }), Some(&ALL))
            .await,
        (true, json!("A question is required"))
    );
    let (err, v) = t
        .call(
            "start_research",
            json!({ "question": "x".repeat(2001) }),
            Some(&ALL),
        )
        .await;
    assert!(err && v.as_str().unwrap().contains("at most 2000"));
    assert_eq!(
        t.call(
            "research_status",
            json!({ "runId": "../../notes" }),
            Some(&ALL)
        )
        .await,
        (true, json!("runId is the id start_research returned"))
    );
    let (err, v) = t
        .call("save_report", json!({ "runId": RUN }), Some(&["agent:run"]))
        .await;
    assert!(err && v.as_str().unwrap().contains("documents:write"));
    let paths: Vec<String> = t.host.seen().into_iter().map(|s| s.path).collect();
    assert_eq!(paths, [format!("/api/plugin-host/agent/runs/{RUN}")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn research_status_reads_the_run() {
    let t = T::new().await;
    let out = t
        .call(
            "research_status",
            json!({ "runId": RUN }),
            Some(&["agent:run"]),
        )
        .await;
    assert_eq!(
        out,
        (
            false,
            json!({ "runId": RUN, "status": "done", "stage": "done", "question": "Why is the sky blue?", "startedAt": "2026-11-10T10:00:00.000Z", "finishedAt": "2026-11-10T10:03:00.000Z", "report": REPORT })
        )
    );
    t.host.answer_with(Arc::new(|_| (200, with(done(), &json!({ "status": "running", "stage": "working", "output": null, "finishedAt": null })))));
    let (_, v) = t
        .call("research_status", json!({ "runId": RUN }), Some(&ALL))
        .await;
    assert_eq!(
        (v["status"].as_str(), v["stage"].as_str()),
        (Some("running"), Some("working"))
    );
    t.host.answer_with(Arc::new(|_| {
        (
            200,
            with(
                done(),
                &json!({ "output": null, "withheld": { "protectionLevel": 3 } }),
            ),
        )
    }));
    let (_, v) = t
        .call("research_status", json!({ "runId": RUN }), Some(&ALL))
        .await;
    assert!(
        v["withheld"]
            .as_str()
            .unwrap()
            .contains("protection level 3")
    );
    t.host.answer_with(Arc::new(|_| {
        (
            200,
            with(
                done(),
                &json!({ "status": "interrupted", "output": null, "error": null }),
            ),
        )
    }));
    let (_, v) = t
        .call("research_status", json!({ "runId": RUN }), Some(&ALL))
        .await;
    assert!(v["error"].as_str().unwrap().contains("restarted"));
    t.host.answer_with(Arc::new(|_| {
        (
            404,
            json!({ "error": "Run not found", "code": "not_found" }),
        )
    }));
    assert_eq!(
        t.call("research_status", json!({ "runId": RUN }), Some(&ALL))
            .await,
        (true, json!("Run not found"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn save_report_saves_or_updates_a_research_document() {
    let t = T::new().await;
    let saved = t
        .call("save_report", json!({ "runId": RUN }), Some(&ALL))
        .await;
    assert_eq!(
        saved,
        (
            false,
            json!({ "saved": true, "updated": false, "documentId": "doc-1", "name": "Research — Why is the sky blue?.md" })
        )
    );
    let seen = t.host.seen();
    assert_eq!(
        seen.iter()
            .map(|s| format!("{} {}", s.method, s.path))
            .collect::<Vec<_>>(),
        [
            format!("GET /api/plugin-host/agent/runs/{RUN}"),
            "POST /api/plugin-host/documents".into()
        ]
    );
    assert_eq!(
        seen[1].body,
        json!({ "name": "Research — Why is the sky blue?", "content": REPORT, "mimeType": "text/markdown", "category": "Research", "summary": "Rayleigh scattering [1]. ## Sources 1. NASA — https://science.nasa.gov/sky" })
    );
    t.host.clear();
    let (_, v) = t
        .call(
            "save_report",
            json!({ "runId": RUN, "documentId": "doc-1", "title": "Sky" }),
            Some(&ALL),
        )
        .await;
    assert_eq!(
        v,
        json!({ "saved": true, "updated": true, "documentId": "doc-1", "name": "Research — Sky.md" })
    );
    let put = &t.host.seen()[1];
    assert_eq!(
        (put.method.as_str(), put.path.as_str()),
        ("PUT", "/api/plugin-host/documents/doc-1")
    );
    assert_eq!(
        (&put.body["name"], &put.body["content"]),
        (&json!("Research — Sky"), &json!(REPORT))
    );
    t.host.answer_with(Arc::new(|r| {
        if r.method == "GET" {
            (
                200,
                with(done(), &json!({ "status": "running", "output": null })),
            )
        } else {
            host_answer(r)
        }
    }));
    assert_eq!(
        t.call("save_report", json!({ "runId": RUN }), Some(&ALL))
            .await,
        (true, json!("The research is still running"))
    );
    t.host.answer_with(Arc::new(|r| {
        if r.method == "GET" {
            (
                200,
                with(
                    done(),
                    &json!({ "output": null, "withheld": { "protectionLevel": 2 } }),
                ),
            )
        } else {
            host_answer(r)
        }
    }));
    let (err, v) = t
        .call("save_report", json!({ "runId": RUN }), Some(&ALL))
        .await;
    assert!(
        err && v
            .as_str()
            .unwrap()
            .contains("above what this plugin may see")
    );
}
