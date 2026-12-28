//! Look-around (`companion_lookaround`): a due owner gets one tool-less call
//! to their Companion model over what is open, the cards it proposes are
//! theirs to accept or dismiss, and a dismissed one is not proposed again.
//! Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, companion_dispatch, router};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const TASK: &str = "bbbbbbbb-0000-4000-8000-000000000001";
const OPEN_CHAT: &str = "cccccccc-0000-4000-8000-000000000001";
const PRIVATE_CHAT: &str = "cccccccc-0000-4000-8000-000000000002";
const MARKED_CHAT: &str = "cccccccc-0000-4000-8000-000000000003";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// A provider that answers every chat call with `answer` and keeps the bodies.
async fn model(answer: &str) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (rec, answer) = (seen.clone(), answer.to_owned());
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            rec.lock().unwrap().push(body);
            let answer = answer.clone();
            async move {
                axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": "chat-model",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": answer}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (root, seen, server)
}

async fn seed(pool: &PgPool, endpoint: &str) {
    sql(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, flow_label) VALUES
               ('{MARKED_CHAT}', '{ALICE}', '{WS}', 'webchat', 'c3', 'chat', 'Forwarded offer', '{{\"suspicious\": true}}');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, protection_level) VALUES
               ('{OPEN_CHAT}', '{ALICE}', '{WS}', 'webchat', 'c1', 'chat', 'Release planning', NULL),
               ('{PRIVATE_CHAT}', '{ALICE}', '{WS}', 'webchat', 'c2', 'chat', 'Salary talk', 3);
             INSERT INTO tasks (id, user_id, workspace_id, title, due_at) VALUES
               ('{TASK}', '{ALICE}', '{WS}', 'Publish the release notes', now() + interval '1 day');
             INSERT INTO tasks (user_id, workspace_id, title, source_ref) VALUES
               ('{ALICE}', '{WS}', 'Ask about the diagnosis', '{{\"protectionLevel\": 3}}'),
               ('{ALICE}', '{WS}', 'Reply to the lawyer', '{{\"sessionId\": \"{PRIVATE_CHAT}\", \"protectionLevel\": 1}}'),
               ('{ALICE}', '{WS}', 'Wire the deposit', '{{\"flowLabel\": {{\"suspicious\": \"mail\"}}}}');
             INSERT INTO companion_settings (user_id, workspace_id, enabled, model_name, options) VALUES
               ('{ALICE}', '{WS}', true, 'chat-model', '{{\"quietHoursStart\": 0, \"quietHoursEnd\": 0}}');"
        ),
    )
    .await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ('chat-model', 'custom-openai', 'chat-model', $1, $2::jsonb, true, true, true)",
    )
    .bind(endpoint)
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": "cloud"}})
        .to_string(),
    )
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("alice"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The sweep runs on its own task: wait for what it leaves.
async fn until(app: &Router, ready: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let (status, body) = request(app, "GET", "/api/companion/suggestions", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if ready(&body) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the look-around did not finish");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_due_owner_gets_cards_and_a_dismissed_one_stays_away() {
    let (pg, _url, pool) = common::start_pg().await;
    let cards = json!([
        {"title": "Draft the release notes", "why": "Due tomorrow.", "ask": "Draft the release notes for me",
         "link": format!("/today?task={TASK}")},
        {"title": "Plan the announcement", "why": "The release is close.", "ask": "Help me plan the announcement",
         "link": "https://example.invalid/steal"},
    ]);
    let (endpoint, seen, server) = model(&cards.to_string()).await;
    seed(&pool, &endpoint).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let app = router(state.clone());

    // Off until the owner turns it on: a tick asks the model nothing.
    let (status, body) = request(&app, "GET", "/api/companion/suggestions", Value::Null).await;
    assert_eq!(
        (status, &body["enabled"], &body["suggestions"]),
        (StatusCode::OK, &json!(false), &json!([]))
    );
    companion_dispatch::tick(&state).await.unwrap();
    assert!(seen.lock().unwrap().is_empty());

    let (status, body) = request(
        &app,
        "PUT",
        "/api/companion/suggestions",
        json!({"enabled": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    companion_dispatch::tick(&state).await.unwrap();
    let body = until(&app, |b| {
        b["suggestions"].as_array().is_some_and(|a| a.len() == 2)
    })
    .await;
    assert_eq!(body["suggestions"][0]["title"], "Draft the release notes");
    assert_eq!(
        body["suggestions"][0]["link"],
        format!("/today?task={TASK}")
    );
    // A link the material did not give is dropped.
    assert_eq!(body["suggestions"][1]["link"], Value::Null);

    // One call, without tools, over what is open; nothing that is protected.
    let asked = seen.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0]
            .get("tools")
            .is_none_or(|t| t.as_array().is_some_and(Vec::is_empty)),
        "{}",
        asked[0]
    );
    let prompt = asked[0]["messages"].to_string();
    assert!(
        prompt.contains("Publish the release notes") && prompt.contains("Release planning"),
        "{prompt}"
    );
    for kept_out in [
        "Salary talk",
        "Forwarded offer",
        "diagnosis",
        "lawyer",
        "deposit",
    ] {
        assert!(!prompt.contains(kept_out), "{kept_out}: {prompt}");
    }
    let used: (i64, String) = sqlx::query_as(
        "SELECT count(*), min(funding) FROM cost_log WHERE request_type = 'companion-lookaround' AND user_id = $1::uuid",
    )
    .bind(ALICE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(used, (1, "own".to_owned()));

    // Not due again for twelve hours.
    companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);

    let first = body["suggestions"][0]["id"].as_str().unwrap().to_owned();
    let second = body["suggestions"][1]["id"].as_str().unwrap().to_owned();
    let (status, accepted) = request(
        &app,
        "POST",
        &format!("/api/companion/suggestions/{first}"),
        json!({"action": "accept"}),
    )
    .await;
    assert_eq!(
        (status, &accepted["ask"]),
        (StatusCode::OK, &json!("Draft the release notes for me"))
    );
    let (status, _) = request(
        &app,
        "POST",
        &format!("/api/companion/suggestions/{first}"),
        json!({"action": "accept"}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(
        &app,
        "POST",
        &format!("/api/companion/suggestions/{second}"),
        json!({"action": "dismiss"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The next one hears of both, and the dismissed title does not come back.
    sql(
        &pool,
        "UPDATE companion_lookaround SET last_run_at = now() - interval '13 hours'",
    )
    .await;
    companion_dispatch::tick(&state).await.unwrap();
    let body = until(&app, |b| {
        b["suggestions"].as_array().is_some_and(|a| !a.is_empty())
    })
    .await;
    let titles: Vec<&str> = body["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["title"].as_str())
        .collect();
    assert_eq!(titles, ["Draft the release notes"]);
    let prompt = seen.lock().unwrap()[1]["messages"].to_string();
    assert!(
        prompt.contains("Dismissed before, never again:\\n- Plan the announcement"),
        "{prompt}"
    );

    // Off clears the cards.
    request(
        &app,
        "PUT",
        "/api/companion/suggestions",
        json!({"enabled": false}),
    )
    .await;
    let (_, body) = request(&app, "GET", "/api/companion/suggestions", Value::Null).await;
    assert_eq!(body["suggestions"], json!([]));

    server.abort();
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_one_says_why_and_is_not_retried_at_once() {
    let (pg, _url, pool) = common::start_pg().await;
    let (endpoint, seen, server) = model("I would rather not.").await;
    seed(&pool, &endpoint).await;
    sql(&pool, &format!("INSERT INTO companion_lookaround (user_id, workspace_id, enabled) VALUES ('{ALICE}', '{WS}', true)")).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let app = router(state.clone());

    companion_dispatch::tick(&state).await.unwrap();
    let body = until(&app, |b| !b["lastError"].is_null()).await;
    assert_eq!(
        body["lastError"],
        "The model did not answer with a list of suggestions"
    );
    companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);

    server.abort();
    drop(pg);
}
