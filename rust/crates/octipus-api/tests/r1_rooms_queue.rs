//! R1 Part A, K2 (D14): the room commands, addressed posts and the spaces
//! requests that used to go to Node (`rooms::to_node`, `spaces::to_node`)
//! are answered by Rust. The Node upstream is `127.0.0.1:1`, so any hand-over
//! would come back as a proxied 502; every answer below is Node's text and
//! status (src/core/rooms/commands.ts, src/api/routes/rooms.ts,
//! src/core/spaces/funding.ts).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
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
) -> (StatusCode, Value, bool) {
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
    let (status, kind) = (
        res.status(),
        res.extensions().get::<RouteKind>() == Some(&RouteKind::Proxied),
    );
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        kind,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn room_commands_addressed_posts_and_spaces_edges_stay_native() {
    let (pg, _url, pool) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{ALICE}', 'default', 'Default', 'a', true, 'personal'),
           ('{BOB}', 'default', 'Default', 'b', true, 'personal');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "tok-alice", ALICE).await;
    session(&pool, "tok-bob", BOB).await;
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    let app = router(Arc::new(state));

    let (status, space, kind) = call(
        &app,
        "POST",
        "/api/spaces",
        "tok-alice",
        Some(r#"{"name":"Team"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{space} {kind:?}");
    let space_id = space["id"].as_str().unwrap().to_owned();
    sqlx::query("INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ($1::uuid, $2::uuid, 'commenter')")
        .bind(&space_id)
        .bind(BOB)
        .execute(&pool)
        .await
        .unwrap();
    let (_, rooms, _) = call(
        &app,
        "GET",
        &format!("/api/spaces/{space_id}/rooms"),
        "tok-alice",
        None,
    )
    .await;
    let room = rooms["rooms"][0]["id"].as_str().unwrap().to_owned();
    let messages = format!("/api/spaces/{space_id}/rooms/{room}/messages");
    let cmd = |token: &'static str, content: &str| {
        let body = json!({ "content": content }).to_string();
        let (app, uri) = (app.clone(), messages.clone());
        async move { call(&app, "POST", &uri, token, Some(&body)).await }
    };

    // Commands: answered to the poster, never stored, never proxied.
    for (token, content, want) in [
        (
            "tok-bob",
            "/status",
            "Octipus is idle in this room.\n0 request(s) waiting.",
        ),
        ("tok-bob", "/cancel", "You have no request waiting."),
        ("tok-bob", "/stop", "Nothing is running in this room."),
        (
            "tok-bob",
            "/stop queue",
            "Only editors and owners can clear the room's queue.",
        ),
        (
            "tok-alice",
            "/STOP all",
            "Nothing was running. Cleared 0 waiting request(s).",
        ),
        (
            "tok-bob",
            "/clear",
            "Only the room's creator or a space owner can clear it.",
        ),
        (
            "tok-bob",
            "/compact",
            "Only the room's creator or a space owner can compact it.",
        ),
        (
            "tok-alice",
            "/model x",
            "Model choice is per member, not per room: pick your model in your settings.",
        ),
    ] {
        let (status, body, kind) = cmd(token, content).await;
        assert_eq!((status, kind), (StatusCode::OK, false), "{content}: {body}");
        assert_eq!(body, json!({ "commandResult": want }), "{content}");
    }
    let (_, body, _) = cmd("tok-alice", "/clear").await;
    assert_eq!(
        body["commandResult"],
        "Octipus starts this room's conversation afresh. The messages stay for everyone to read."
    );
    let cleared: Option<String> =
        sqlx::query_scalar("SELECT context->>'clearedAt' FROM sessions WHERE id = $1::uuid")
            .bind(&room)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(cleared.is_some());
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id = $1::uuid")
            .bind(&room)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, 0, "commands are not posts");

    // A percent escape of an unreserved character is Node's non-canonical
    // path refusal (src/api/http/app.ts), answered before any route.
    let escaped = format!(
        "/api/spaces/{space_id}/rooms/%{:02X}{}/messages",
        room.as_bytes()[0],
        &room[1..]
    );
    let (status, body, kind) = call(
        &app,
        "POST",
        &escaped,
        "tok-bob",
        Some(r#"{"content":"x"}"#),
    )
    .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, false), "{body}");
    assert_eq!(
        body,
        json!({ "error": "Bad request path", "code": "non_canonical_path" })
    );

    // A plain post.
    let (status, body, kind) = call(
        &app,
        "POST",
        &messages,
        "tok-bob",
        Some(r#"{"content":" hi ","clientId":"c1"}"#),
    )
    .await;
    assert_eq!((status, kind), (StatusCode::CREATED, false), "{body}");
    assert_eq!(body["message"]["content"], "hi");
    assert_eq!(
        body["message"]["metadata"],
        json!({ "clientId": "c1", "addressed": false })
    );
    assert_eq!(body["clientId"], "c1");
    assert!(body.get("queuedPosition").is_none() && body.get("notQueued").is_none());

    // An addressed post is stored addressed and queued; with no model the
    // turn fails, posts nothing and the queue drains.
    let (status, body, _) = cmd("tok-alice", "@octipus what now?").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["message"]["metadata"], json!({ "addressed": true }));
    assert_eq!(body["queuedPosition"], 0);
    let idle = json!({ "commandResult": "Octipus is idle in this room.\n0 request(s) waiting." });
    tokio::time::timeout(Duration::from_secs(30), async {
        while cmd("tok-alice", "/status").await.1 != idle {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the failed turn leaves the room idle");
    let answers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE session_id = $1::uuid AND role = 'assistant'",
    )
    .bind(&room)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(answers, 0);

    // A commenter asks the agent too (`can(commenter, run_agent)`).
    let (status, body, _) = call(
        &app,
        "POST",
        &messages,
        "tok-bob",
        Some(r#"{"content":"hey","addressed":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["message"]["metadata"], json!({ "addressed": true }));
    assert!(body["queuedPosition"].is_u64(), "{body}");

    // A view answer naming no block of the room is the post's refusal.
    let block = "5c5c5c5c-5c5c-4c5c-8c5c-5c5c5c5c5c5c";
    let inline = json!({ "content": "ok", "inlineUi": { "action": {
        "blockId": block, "name": "go", "componentId": "b1", "context": {} } } });
    let (status, body, _) = call(
        &app,
        "POST",
        &messages,
        "tok-alice",
        Some(&inline.to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({ "error": format!("The interactive answer was not sent: there is no interactive answer {block} in this conversation"),
            "code": "invalid_input" })
    );

    // Malformed bodies: Node's schema refusal (422), nothing stored.
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    for bad in [
        "{",
        "",
        "[]",
        r#"{"content":"x","extra":1}"#,
        r#"{"content":"x","inlineUi":{"action":{}}}"#,
    ] {
        let (status, body, kind) = call(&app, "POST", &messages, "tok-alice", Some(bad)).await;
        assert_eq!(
            (status, kind),
            (StatusCode::UNPROCESSABLE_ENTITY, false),
            "{bad}: {body}"
        );
    }
    let (status, _, _) = call(
        &app,
        "PUT",
        &format!("/api/spaces/{space_id}/funding"),
        "tok-alice",
        Some("{"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, before);

    // An extension model is never one of the member's own (`getModel`).
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, owner_user_id, is_enabled) VALUES ('ext/x', 'openai', 'x', $1::uuid, true)",
    )
    .bind(ALICE)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body, kind) = call(
        &app,
        "PUT",
        &format!("/api/spaces/{space_id}/funding"),
        "tok-alice",
        Some(r#"{"sponsor":"me","sponsorModels":["ext/x"]}"#),
    )
    .await;
    assert_eq!((status, kind), (StatusCode::BAD_REQUEST, false), "{body}");
    assert_eq!(
        body,
        json!({ "error": "\"ext/x\" is not one of your own models", "code": "invalid_input" })
    );

    pool.close().await;
    drop(pg);
}
