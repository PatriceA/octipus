//! Chat boundaries use isolated databases and model-free slash commands.
use super::*;

async fn counts(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as("SELECT (SELECT count(*) FROM sessions), (SELECT count(*) FROM messages)")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn empty_session_id_creates_personal_one_shot_session() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    let started = std::time::Instant::now();
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message":"/unknown", "sessionId":"", "oneShot":true, "channel":""}),
    )
    .await;
    eprintln!(
        "benchmark: isolated model-free chat turn: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["response"]
            .as_str()
            .unwrap()
            .starts_with("Unknown command:")
    );
    let id = body["sessionId"].as_str().unwrap();
    assert!(!id.is_empty());
    assert_ne!(id, CHAT);
    let row: (String, String, String, String, String) = sqlx::query_as(
        "SELECT user_id::text, workspace_id::text, channel_type, title, context::text FROM sessions WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            row.0.as_str(),
            row.1.as_str(),
            row.2.as_str(),
            row.3.as_str()
        ),
        (ALICE, WS_A, "webchat", "/unknown")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&row.4).unwrap(),
        json!({"oneShot":true})
    );
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    assert_eq!(
        send(
            &app,
            "POST",
            "/api/chat",
            "bob",
            json!({"message":"/help", "sessionId":id})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn refused_chat_turns_do_not_create_sessions_or_messages() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    for (token, body, expected) in [
        (
            "bob",
            json!({"message":"/help", "sessionId":CHAT}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":"/help", "sessionId":SPACE_CHAT}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":"/help", "sessionId":"missing"}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":"/help", "channel":"mobile-voice"}),
            StatusCode::NOT_FOUND,
        ),
        (
            "alice",
            json!({"message":""}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "alice",
            json!({"message":"/help", "renders":vec!["x";5]}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (status, response) = send(&app, "POST", "/api/chat", token, body.clone()).await;
        assert_eq!(status, expected, "{body}: {response}");
        assert_eq!(counts(&pool).await, before, "{body}");
    }
    assert_eq!(
        call(&app, "GET", "/api/chat/commands", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(counts(&pool).await, before);
    pool.close().await;
    drop(pg);
}

async fn keyed(app: &Router, token: &str, body: Value) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/chat")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "chat-qa-isolated-key")
        .body(Body::from(body.to_string()))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn chat_replay_is_once_only_and_key_is_scoped_to_user() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    let before = counts(&pool).await;
    let body = json!({"message":"/unknown"});
    let first = keyed(&app, "alice", body.clone()).await;
    assert_eq!(first.0, StatusCode::OK, "{first:?}");
    assert_eq!(keyed(&app, "alice", body.clone()).await, first);
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    assert_eq!(
        keyed(&app, "alice", json!({"message":"/help"})).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(counts(&pool).await, (before.0 + 1, before.1 + 2));
    let second = keyed(&app, "bob", body).await;
    assert_eq!(second.0, StatusCode::OK, "{second:?}");
    assert_ne!(second.1["sessionId"], first.1["sessionId"]);
    assert_eq!(counts(&pool).await, (before.0 + 2, before.1 + 4));
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn agent_history_paging_and_foreign_mutations_preserve_scope() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["agents", "chat"]);
    for (query, limit, offset, length) in [
        ("limit=0&offset=-1", 50, 0, 1),
        ("limit=-5", 1, 0, 1),
        ("limit=201", 200, 0, 1),
        ("limit=1&offset=1", 1, 1, 0),
    ] {
        let (status, page) =
            call(&app, "GET", &format!("/api/agents?{query}"), Some("alice")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["limit"], limit);
        assert_eq!(page["offset"], offset);
        assert_eq!(page["total"], 1);
        assert_eq!(page["agents"].as_array().unwrap().len(), length);
        assert_eq!(page["hasMore"], false);
    }
    for (method, path) in [
        ("GET", "/api/agents/n-a"),
        ("GET", "/api/agents/n-a/events"),
        ("POST", "/api/agents/n-a/stop"),
        ("DELETE", "/api/agents/n-a"),
    ] {
        assert_eq!(
            call(&app, method, path, Some("bob")).await.1,
            json!({"error":"Agent not found"})
        );
    }
    let status: String = sqlx::query_scalar("SELECT status::text FROM agents WHERE id = 'n-a'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "running");
    let (_, own) = call(&app, "GET", "/api/agents/n-a", Some("alice")).await;
    assert_eq!(own["id"], "n-a", "{own}");
    pool.close().await;
    drop(pg);
}
