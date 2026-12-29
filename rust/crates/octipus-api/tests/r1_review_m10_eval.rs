//! Review M10 (D14): `octipus eval` unit mode asks the model natively for
//! response assertions (`runner.ts` unit mode): the database default model
//! answers through the security preamble, `--model` overrides it, and the
//! grader-based `response_quality`, `no_hallucination` and `follows_format`
//! go to the grader with Node's prompt and JSON mode. The model is a fake
//! OpenAI-compatible server. Needs Docker; the container is removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::response::IntoResponse;
use serde_json::{Value, json};

/// Answers every chat call: the grader's JSON when the system prompt is the
/// grader's, else the scripted reply. Records each request body.
async fn fake(reply: &'static str) -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let rec = Arc::clone(&rec);
            async move {
                rec.lock().unwrap().push(body.clone());
                let system = body["messages"][0]["content"].as_str().unwrap_or_default().to_owned();
                let user = body["messages"].as_array().and_then(|m| m.last()).map(|m| m["content"].to_string()).unwrap_or_default();
                let content = if system.starts_with("You are an evaluation grader") {
                    if user.contains("Rate the quality") {
                        r#"{"score": 4, "reason": "helpful"}"#
                    } else if user.contains("hallucinated") {
                        r#"{"has_hallucination": false, "details": "none"}"#
                    } else {
                        r#"{"follows_format": true, "reason": "one sentence"}"#
                    }
                } else {
                    reply
                };
                let usage = json!({"prompt_tokens": 7, "completion_tokens": 5, "total_tokens": 12});
                if body["stream"] == json!(true) {
                    let chunk = json!({"id": "c", "object": "chat.completion.chunk", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "delta": {"role": "assistant", "content": content}, "finish_reason": "stop"}], "usage": usage});
                    ([("content-type", "text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n")).into_response()
                } else {
                    axum::Json(json!({"id": "c", "object": "chat.completion", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                        "usage": usage})).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (root, seen)
}

const SUITE: &str = "name: geo
tests:
  - id: capital
    input: What is the capital of France?
    assertions:
      - type: contains
        value: Paris
      - type: not_contains
        value: Berlin
      - type: matches_regex
        value: \"capital of france is paris\"
      - type: token_count_under
        value: 1000
      - type: response_quality
        value: 3
      - type: no_hallucination
      - type: follows_format
        value: one sentence
";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unit_mode_asks_the_default_model_and_the_grader() {
    let (_pg, url, pool) = common::start_pg().await;
    let (root, seen) = fake("The capital of France is Paris.").await;
    for (name, default) in [("chat-model", true), ("other-model", false)] {
        sqlx::query(
            "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
             VALUES ($1, 'custom-openai', $1, $2, $3::jsonb, true, $4, true)",
        )
        .bind(name)
        .bind(format!("{root}/v1"))
        .bind(json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"}}).to_string())
        .bind(default)
        .execute(&pool)
        .await
        .unwrap();
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("eval")).unwrap();
    std::fs::write(tmp.path().join("eval/geo.yaml"), SUITE).unwrap();
    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

    // The database default model, every assertion passing.
    let code = octipus_api::eval_cli(args(&["geo"]), tmp.path(), Some(&url)).await;
    assert_eq!(code, 0);
    let saved: Vec<_> = std::fs::read_dir(tmp.path().join("eval/results"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(saved.len(), 1);
    let report: Value = serde_json::from_slice(&std::fs::read(saved[0].path()).unwrap()).unwrap();
    assert_eq!(report["summary"]["totalAssertions"], json!(7), "{report}");
    assert_eq!(report["summary"]["passedAssertions"], json!(7), "{report}");
    {
        let calls = seen.lock().unwrap();
        // One answer, three grader calls.
        assert_eq!(calls.len(), 4, "{calls:?}");
        let answer = calls
            .iter()
            .find(|c| {
                !c["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .starts_with("You are an evaluation grader")
            })
            .unwrap();
        assert_eq!(answer["model"], "chat-model");
        let system = answer["messages"][0]["content"].as_str().unwrap();
        assert!(system.ends_with("You are a helpful assistant."), "{system}");
        assert!(
            system.len() > "You are a helpful assistant.".len(),
            "no security preamble: {system}"
        );
        let graders: Vec<&Value> = calls
            .iter()
            .filter(|c| {
                c["messages"][0]["content"]
                    == "You are an evaluation grader. Always respond with valid JSON only."
            })
            .collect();
        assert_eq!(graders.len(), 3);
        for g in graders {
            assert_eq!(g["model"], "chat-model");
            assert_eq!(g["response_format"]["type"], "json_object", "{g}");
        }
    }

    // `--model` picks the answering model and, with no `--grader`, the grader.
    seen.lock().unwrap().clear();
    let code = octipus_api::eval_cli(
        args(&["geo", "--no-save", "--model", "other-model"]),
        tmp.path(),
        Some(&url),
    )
    .await;
    assert_eq!(code, 0);
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|c| c["model"] == "other-model")
    );

    // A reply that misses is a failed verdict, not a setup error.
    let (root2, _) = fake("I am not sure.").await;
    sqlx::query("UPDATE model_config SET endpoint = $1")
        .bind(format!("{root2}/v1"))
        .execute(&pool)
        .await
        .unwrap();
    let code = octipus_api::eval_cli(args(&["geo", "--no-save"]), tmp.path(), Some(&url)).await;
    assert_eq!(code, 1);

    // No database: a suite that needs the model cannot run (Node: exit 2).
    let code = octipus_api::eval_cli(args(&["geo", "--no-save"]), tmp.path(), None).await;
    assert_eq!(code, 2);
}
