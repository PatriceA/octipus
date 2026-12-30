//! KI #77: a room turn in a sponsored space runs natively on the sponsor's
//! own model (`fundingFor('room')`, src/core/agent/context.ts), the funding
//! permission matrix holds, and a sponsor who is no longer an active local
//! account funds nothing (`spaceFunding`, src/core/spaces/funding.ts).
//!
//! Accepted disposition for `ext/` sponsor models: in Node an extension row
//! has no owner, so `assertOwnModels` refuses it as a sponsor model; there is
//! no success case to port, and the extensions that register such rows are
//! trusted JavaScript, which the Rust server does not run (D14). The refusal
//! is pinned by `r1_rooms_queue.rs::room_commands_addressed_posts_and_spaces_edges_stay_native`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, RouteKind, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let mut req = req
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    assert_ne!(
        res.extensions().get::<RouteKind>(),
        Some(&RouteKind::Proxied),
        "{method} {uri} was handed to Node"
    );
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn session(pool: &PgPool, token: &str, user: &str) {
    let value = json!({
        "userId": user, "username": "x", "isAdmin": false,
        "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z",
        "lastActivityAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

/// An OpenAI-compatible provider answering every chat call with the model
/// it was upstream for, but those with `FAILS-HERE`; records the requested
/// model ids.
async fn provider() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let rec = Arc::clone(&rec);
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_owned();
                rec.lock().unwrap().push(model.clone());
                let text = body["messages"].to_string();
                if text.contains("FAILS-HERE") {
                    return (StatusCode::BAD_REQUEST, "no").into_response();
                }
                let news = text.contains("Changes you proposed") && text.contains("- #7 in");
                let told = if news { " with news" } else { "" };
                let content = format!("Answered on {model}{told}");
                let usage = json!({"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12});
                if body["stream"] == json!(true) {
                    let chunk = |delta: Value, finish: Value| {
                        json!({"id": "c1", "object": "chat.completion.chunk", "created": 0, "model": model,
                               "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                    };
                    let mut tail = chunk(json!({}), Value::Null);
                    tail["choices"] = json!([]);
                    tail["usage"] = usage;
                    let body = [
                        chunk(json!({"role": "assistant", "content": content}), Value::Null),
                        chunk(json!({}), json!("stop")),
                        tail,
                    ]
                    .iter()
                    .fold(String::new(), |mut out, c| {
                        let _ = write!(out, "data: {c}\n\n");
                        out
                    }) + "data: [DONE]\n\n";
                    ([("content-type", "text/event-stream")], body).into_response()
                } else {
                    axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": model,
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
                        "usage": usage}))
                    .into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (root, seen)
}

async fn assistant_rows(pool: &PgPool, room: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT content FROM messages WHERE session_id = $1::uuid AND role = 'assistant' ORDER BY created_at",
    )
    .bind(room)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sponsored_room_turn_runs_on_the_sponsors_model() {
    let (pg, _url, pool) = common::start_pg().await;
    let (base, upstream) = provider().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{ALICE}', 'default', 'Default', 'a', true, 'personal'),
           ('{BOB}', 'default', 'Default', 'b', true, 'personal');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    // Alice's own API model; the install has none, Bob has none.
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, owner_user_id, is_enabled, supports_tools)
         VALUES ('alice-model', 'custom-openai', 'alice-upstream', $1, $2::jsonb, $3::uuid, true, true)",
    )
    .bind(format!("{base}/v1"))
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": "cloud"}})
        .to_string(),
    )
    .bind(ALICE)
    .execute(&pool)
    .await
    .unwrap();
    // Her personal lanes: what a sponsored turn's payer resolves.
    sqlx::query(
        "INSERT INTO user_model_bindings (user_id, topic, model_name)
         SELECT $1::uuid, t, 'alice-model' FROM unnest(ARRAY['build','everyday','verify','research']) t",
    )
    .bind(ALICE)
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "tok-alice", ALICE).await;
    session(&pool, "tok-bob", BOB).await;
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    let app = router(Arc::new(state));

    let (status, space) = call(
        &app,
        "POST",
        "/api/spaces",
        "tok-alice",
        Some(r#"{"name":"Team"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{space}");
    let space_id = space["id"].as_str().unwrap().to_owned();
    sqlx::query("INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'commenter')")
        .bind(&space_id)
        .bind(BOB)
        .execute(&pool)
        .await
        .unwrap();
    let (_, rooms) = call(
        &app,
        "GET",
        &format!("/api/spaces/{space_id}/rooms"),
        "tok-alice",
        None,
    )
    .await;
    let room = rooms["rooms"][0]["id"].as_str().unwrap().to_owned();
    let messages = format!("/api/spaces/{space_id}/rooms/{room}/messages");
    let funding = format!("/api/spaces/{space_id}/funding");
    let idle = json!({ "commandResult": "Octipus is idle in this room.\n0 request(s) waiting." });
    let ask = |content: &'static str| {
        let (app, uri, idle) = (app.clone(), messages.clone(), idle.clone());
        async move {
            let body = json!({ "content": content, "addressed": true }).to_string();
            let (status, posted) = call(&app, "POST", &uri, "tok-bob", Some(&body)).await;
            assert_eq!(status, StatusCode::CREATED, "{posted}");
            assert!(posted["queuedPosition"].is_u64(), "{posted}");
            let status_cmd = json!({ "content": "/status" }).to_string();
            tokio::time::timeout(Duration::from_mins(1), async {
                // Queued, then idle again once the turn ended.
                tokio::time::sleep(Duration::from_millis(200)).await;
                while call(&app, "POST", &uri, "tok-bob", Some(&status_cmd))
                    .await
                    .1
                    != idle
                {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .expect("the turn ends");
        }
    };

    // Own funding: Bob has no model of his own, so nothing answers.
    ask("hello there").await;
    assert!(assistant_rows(&pool, &room).await.is_empty());
    assert!(upstream.lock().unwrap().is_empty());

    // Funding permissions: a commenter cannot manage the space, and only the
    // sponsor chooses the sponsor models.
    let (status, body) = call(
        &app,
        "PUT",
        &funding,
        "tok-bob",
        Some(r#"{"mode":"sponsored"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "forbidden_role", "{body}");
    let (status, body) = call(
        &app,
        "PUT",
        &funding,
        "tok-alice",
        Some(r#"{"sponsorModels":["alice-model"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body,
        json!({ "error": "Only the sponsor chooses the sponsor models", "code": "forbidden_role" })
    );
    let (status, body) = call(
        &app,
        "PUT",
        &funding,
        "tok-alice",
        Some(r#"{"mode":"sponsored","sponsor":"me","sponsorModels":[" alice-model ","alice-model"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({ "mode": "sponsored", "sponsorUserId": ALICE, "sponsorModels": ["alice-model"] })
    );

    // Sponsored: Bob's room turn runs on Alice's model and is answered.
    ask("hello again").await;
    assert_eq!(
        assistant_rows(&pool, &room).await,
        ["Answered on alice-upstream"]
    );
    assert!(
        upstream
            .lock()
            .unwrap()
            .iter()
            .all(|m| m == "alice-upstream"),
        "{upstream:?}"
    );

    // What became of Bob's change is told once, with the first turn of his
    // that has an answer.
    let ended = "INSERT INTO space_changes (workspace_id, number, connection_id, connection_name, endpoint_revision,
           protection_level, requester_id, session_id, reason, digest, expires_at, state, finished_at)
         VALUES ($1::uuid, 7, gen_random_uuid(), 'Plants', 1, 1, $2::uuid, $3::uuid, 'r', 'd', now(), 'rejected', now())";
    sqlx::query(ended)
        .bind(&space_id)
        .bind(BOB)
        .bind(&room)
        .execute(&pool)
        .await
        .unwrap();
    let is_told = async || -> bool {
        sqlx::query_scalar("SELECT told_at IS NOT NULL FROM space_changes")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    ask("FAILS-HERE").await;
    assert_eq!(assistant_rows(&pool, &room).await.len(), 1);
    assert!(!is_told().await, "the turn failed");
    sqlx::query("DELETE FROM messages WHERE content = 'FAILS-HERE'")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        ask("anything new?").await;
        assert!(is_told().await);
    }
    assert_eq!(
        assistant_rows(&pool, &room).await[1..],
        [
            "Answered on alice-upstream with news",
            "Answered on alice-upstream"
        ]
    );

    // A deactivated sponsor funds nothing: the turn is refused, unanswered.
    sqlx::query("UPDATE users SET is_active = false WHERE id = $1::uuid")
        .bind(ALICE)
        .execute(&pool)
        .await
        .unwrap();
    let calls = upstream.lock().unwrap().len();
    ask("and now?").await;
    assert_eq!(assistant_rows(&pool, &room).await.len(), 3);
    assert_eq!(upstream.lock().unwrap().len(), calls);

    pool.close().await;
    drop(pg);
}
