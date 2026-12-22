//! KI #76: model and grader failures, `--integration` against a backend
//! and the `--admit` / `--gate` verdicts, with a fake backend and model.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};

use super::gate;
use super::suites::llm::{Ask, BoxFut, Llm, Reply};
use super::suites::{self, Integration, Models};

/// A model whose every call fails.
struct Broken;

impl Llm for Broken {
    fn default_model(&self) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async { Ok("broken-model".into()) })
    }
    fn complete<'a>(&'a self, _: Ask<'a>) -> BoxFut<'a, Result<Reply, String>> {
        Box::pin(async { Err("provider down".into()) })
    }
}

/// No model at all in the database.
struct Empty;

impl Llm for Empty {
    fn default_model(&self) -> BoxFut<'_, Result<String, String>> {
        Box::pin(async { Err(super::suites::llm::NO_MODELS.into()) })
    }
    fn complete<'a>(&'a self, _: Ask<'a>) -> BoxFut<'a, Result<Reply, String>> {
        Box::pin(async { Err("unused".into()) })
    }
}

fn suite(dir: &std::path::Path, name: &str, yaml: &str) -> Value {
    std::fs::write(dir.join(format!("{name}.yaml")), yaml).unwrap();
    suites::load_suites(dir, Some(name))
        .pop()
        .expect("suite loads")
}

#[tokio::test]
async fn model_and_grader_failures_fail_the_test_not_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let s = suite(
        dir.path(),
        "failing",
        "name: failing\ntests:\n  - id: reply\n    input: say hi\n    assertions:\n      - type: contains\n        value: hi\n      - type: response_quality\n        value: friendly\n",
    );
    let m = Models {
        integration: None,
        llm: Some(&Broken),
        model: None,
        grader: None,
    };
    let r = suites::run_suite(&s, &[], 1, 1, m, &|_| ()).await.unwrap();
    let t = &r["results"][0];
    assert_eq!(t["output"], "[LLM_ERROR] provider down");
    assert_eq!(t["passed"], false);
    assert_eq!(t["assertions"][1]["actual"], "GRADER_ERROR", "{t}");
    assert_eq!(
        t["assertions"][1]["message"],
        "Grader failed: provider down"
    );
    assert_eq!(r["failed"], 1);
    let none = Models {
        llm: Some(&Empty),
        ..m
    };
    assert_eq!(
        suites::run_suite(&s, &[], 1, 1, none, &|_| ())
            .await
            .unwrap_err(),
        super::suites::llm::NO_MODELS,
        "no model to ask is a setup failure (exit 2), not a failed test"
    );
}

/// `/api/chat` routing to `coder` with the shell tool, or to `writer`
/// once `drift` is set; 401 without the token.
async fn backend(drift: Arc<AtomicBool>) -> String {
    let app = axum::Router::new().route(
        "/api/chat",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, axum::Json(body): axum::Json<Value>| {
                let drift = Arc::clone(&drift);
                async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer eval-token")
                    {
                        return (axum::http::StatusCode::UNAUTHORIZED, "no token".to_owned());
                    }
                    assert_eq!(body["routedRoles"], true);
                    assert_eq!(body["toolsUsed"], true);
                    let role = if drift.load(Ordering::SeqCst) {
                        "writer"
                    } else {
                        "coder"
                    };
                    let reply = json!({
                        "response": format!("Handled: {}", body["message"].as_str().unwrap()),
                        "classification": { "type": "task", "confidence": 0.9, "topic": "code" },
                        "routedRoles": [role], "toolsUsed": ["shell/run"], "agentId": "a1",
                        "metadata": { "tokens": 12 },
                    });
                    (axum::http::StatusCode::OK, reply.to_string())
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario: run, admit, gate, drift, stale
async fn integration_runs_feed_admission_and_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let s = suite(
        dir.path(),
        "routing",
        "name: routing\ntests:\n  - id: fix-bug\n    input: fix the failing build\n    assertions:\n      - type: routes_to_role\n        value: coder\n      - type: uses_tool\n        value: shell\n      - type: not_uses_tool\n        value: git\n      - type: contains\n        value: Handled\n  - id: remembers\n    input: what is my name\n    memorySetup:\n      - factType: fact\n        content: name is Ada\n    assertions:\n      - type: contains\n        value: Ada\n",
    );
    let drift = Arc::new(AtomicBool::new(false));
    let url = backend(Arc::clone(&drift)).await;
    let live = Integration {
        base_url: url.clone(),
        token: "eval-token".into(),
        http: reqwest::Client::new(),
        workspaces: None,
    };
    let m = Models {
        integration: Some(&live),
        llm: None,
        model: None,
        grader: None,
    };
    let run = |m| {
        let s = s.clone();
        async move { suites::run_suite(&s, &[], 5, 5, m, &|_| ()).await.unwrap() }
    };
    let first = run(m).await;
    let attempts = first["results"].as_array().unwrap();
    let fix: Vec<&Value> = attempts
        .iter()
        .filter(|r| r["testId"] == "fix-bug")
        .collect();
    assert_eq!(fix.len(), 5);
    assert!(fix.iter().all(|r| r["passed"] == true), "{}", fix[0]);
    assert_eq!(fix[0]["metadata"]["mode"], "integration");
    assert_eq!(fix[0]["assertions"][0]["actual"], "coder");
    let fixtures = attempts
        .iter()
        .find(|r| r["testId"] == "remembers")
        .unwrap();
    assert!(
        fixtures["metadata"]["setupError"]
            .as_str()
            .is_some_and(|e| e.starts_with("Memory and end-state fixtures")),
        "{fixtures}"
    );

    let (members, change) = gate::admit(
        &gate::Members::new(),
        std::slice::from_ref(&s),
        std::slice::from_ref(&first),
        dir.path(),
        "2026-12-19",
    );
    assert_eq!(change.admitted, ["routing/fix-bug"]);
    assert_eq!(members["routing/fix-bug"]["proof"], "5/5 on 2026-12-19");
    let go = gate::decide(
        &members,
        std::slice::from_ref(&s),
        &[first],
        dir.path(),
        None,
        &[],
    );
    assert_eq!(go.outcome, "GO", "{}", gate::report(&go));
    let saved = dir.path().join("gate.json");
    std::fs::write(&saved, gate::serialize(&members)).unwrap();
    assert_eq!(gate::read(&saved).unwrap(), members);

    drift.store(true, Ordering::SeqCst);
    let second = run(m).await;
    let nogo = gate::decide(
        &members,
        std::slice::from_ref(&s),
        std::slice::from_ref(&second),
        dir.path(),
        None,
        &[],
    );
    assert_eq!(nogo.outcome, "NO-GO");
    assert_eq!(
        nogo.blocking,
        ["routing/fix-bug dropped from its admitted 100% to 0/5."]
    );
    assert!(gate::report(&nogo).contains("  routing/fix-bug  0/5  (regressed)"));
    let (after, change) = gate::admit(
        &members,
        std::slice::from_ref(&s),
        &[second],
        dir.path(),
        "2026-12-19",
    );
    assert_eq!(change.removed, ["routing/fix-bug"]);
    assert!(after.is_empty());

    let edited = suite(
        dir.path(),
        "routing",
        &std::fs::read_to_string(dir.path().join("routing.yaml"))
            .unwrap()
            .replace("fix the failing build", "fix the build"),
    );
    let stale = gate::decide(&members, &[edited], &[], dir.path(), None, &[]);
    assert_eq!(
        stale.stale,
        ["routing/fix-bug"],
        "an edited test is no longer gated"
    );

    let unauthorized = Integration {
        base_url: url,
        token: "wrong".into(),
        http: reqwest::Client::new(),
        workspaces: None,
    };
    let refused = suites::run_suite(
        &s,
        &[],
        1,
        1,
        Models {
            integration: Some(&unauthorized),
            ..m
        },
        &|_| (),
    )
    .await
    .unwrap();
    assert_eq!(
        refused["results"][0]["output"],
        "[INTEGRATION_ERROR] API returned 401: no token"
    );
}
