//! The dark `swarm` and `gateway` route groups (3j-3b-5) against a throwaway
//! Postgres migrated with the repository's SQL migrations: access rules,
//! the cancel cascade and the admin gate. Byte parity with Node is the
//! conformance scenario `agents-recording` (docs/handoffs/7da3a509.md).
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const ADMIN: &str = "33333333-3333-4333-8333-333333333333";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const WS_B: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const WS_ADMIN: &str = "aaaaaaaa-0000-4000-8000-00000000000c";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const CHAT: &str = "cccccccc-0000-4000-8000-000000000001";
const SPACE_CHAT: &str = "cccccccc-0000-4000-8000-000000000002";

fn app(pool: &PgPool, groups: &[&str]) -> Router {
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(groups.iter().map(|g| (*g).to_owned()).collect())
        .with_native(Native::new(pool.clone(), Env::default()));
    router(Arc::new(state))
}

async fn call(app: &Router, method: &str, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// A session as `SessionManager.create` stores it.
async fn session(pool: &PgPool, token: &str, user: &str, admin: bool) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": admin, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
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

async fn seed(pool: &PgPool) {
    exec(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false),
               ('{ADMIN}', 'root', true);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
               ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal'),
               ('{WS_ADMIN}', '{ADMIN}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES
               ('{CHAT}', '{ALICE}', '{WS_A}', 'webchat', 'c1', 'chat'),
               ('{SPACE_CHAT}', '{ALICE}', '{SPACE}', 'webchat', 'c2', 'chat');
             INSERT INTO swarm_nodes (id, root_session_id, user_id, parent_node_id, depth, kind, role, topic_path,
                 model, status, token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash, result) VALUES
               ('n-root', '{CHAT}', '{ALICE}', NULL, 0, 'root', 'general', 'everyday', 'm', 'running', 100, 1000, 6, 'h0', NULL),
               ('n-a', '{CHAT}', '{ALICE}', 'n-root', 1, 'agent', 'coder', 'coding', 'm', 'running', 100, 1000, 6, 'h1', NULL),
               ('n-b', '{CHAT}', '{ALICE}', 'n-a', 2, 'agent', 'coder', 'coding', 'm', 'completed', 100, 1000, 6, 'h2', '{{\"ok\": true}}'),
               ('n-space', '{SPACE_CHAT}', '{ALICE}', NULL, 0, 'root', 'general', 'everyday', 'm', 'running', 100, 1000, 6, 'h3', NULL);
             INSERT INTO agents (id, user_id, session_id, role, status, model) VALUES
               ('n-a', '{ALICE}', '{CHAT}', 'coder', 'running', 'm');"
        ),
    )
    .await;
    session(pool, "alice", ALICE, false).await;
    session(pool, "bob", BOB, false).await;
    session(pool, "admin", ADMIN, true).await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: reads, refusals, then the cascade.
async fn dark_swarm_reads_and_cancels_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["swarm"]);
    let list = format!("/api/swarm/nodes?rootSessionId={CHAT}");

    let (s, body) = call(&app, "GET", &list, Some("alice")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let ids: Vec<&str> = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3, "{body}");
    let b = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "n-b")
        .unwrap();
    assert_eq!(b["result"], json!({ "ok": true }));
    assert_eq!(b["parentNodeId"], "n-a");
    assert!(b["createdAt"].as_str().unwrap().ends_with('Z'));

    // Bob: not his session; the admin may read a personal chat, never a space's.
    assert_eq!(
        call(&app, "GET", &list, Some("bob")).await,
        (StatusCode::NOT_FOUND, json!({ "error": "Not authorized" }))
    );
    assert_eq!(
        call(&app, "GET", &list, Some("admin")).await.0,
        StatusCode::OK
    );
    let space = format!("/api/swarm/nodes?rootSessionId={SPACE_CHAT}");
    assert_eq!(
        call(&app, "GET", &space, Some("admin")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/swarm/nodes?rootSessionId=nope",
            Some("alice")
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &app,
            "GET",
            "/api/swarm/nodes?rootSessionId=",
            Some("alice")
        )
        .await,
        (
            StatusCode::OK,
            json!({ "error": "rootSessionId is required" })
        )
    );
    assert_eq!(
        call(&app, "GET", "/api/swarm/nodes", Some("alice")).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(&app, "GET", &list, None).await.0,
        StatusCode::UNAUTHORIZED
    );

    let (s, one) = call(&app, "GET", "/api/swarm/nodes/n-b", Some("alice")).await;
    assert_eq!((s, &one["node"]["id"]), (StatusCode::OK, &json!("n-b")));
    assert_eq!(
        call(&app, "GET", "/api/swarm/nodes/nope", Some("alice")).await,
        (StatusCode::OK, json!({ "error": "Swarm node not found" }))
    );
    assert_eq!(
        call(&app, "GET", "/api/swarm/nodes/n-b", Some("bob"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&app, "POST", "/api/swarm/nodes/n-a/cancel", Some("bob"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    let (s, out) = call(
        &app,
        "POST",
        "/api/swarm/nodes/n-root/cancel",
        Some("alice"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{out}");
    assert_eq!(
        out,
        json!({ "cancelled": true, "nodeId": "n-root", "descendantIds": ["n-a", "n-b"], "stoppedLive": 3 })
    );
    let statuses: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT id, status::text, error FROM swarm_nodes WHERE root_session_id = $1::uuid ORDER BY id")
            .bind(CHAT)
            .fetch_all(&pool)
            .await
            .unwrap();
    // Running nodes flip to cancelled; a finished node keeps its status.
    assert_eq!(
        statuses,
        [
            (
                "n-a".into(),
                "cancelled".into(),
                Some("cancelled_by_user".into())
            ),
            ("n-b".into(), "completed".into(), None),
            (
                "n-root".into(),
                "cancelled".into(),
                Some("cancelled_by_user".into())
            ),
        ]
    );
    let agent: (String, Option<String>) =
        sqlx::query_as("SELECT status::text, error FROM agents WHERE id = 'n-a'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        agent,
        (
            "stopped".into(),
            Some("Stopped manually (not in memory)".into())
        )
    );

    // Not dark: the routes stay with Node (nothing listens upstream: 502).
    let off = self::app(&pool, &[]);
    assert_eq!(
        call(&off, "GET", &list, Some("alice")).await.0,
        StatusCode::BAD_GATEWAY
    );
    pool.close().await;
}

#[tokio::test]
async fn dark_gateway_routes_read_the_rust_socket_layer() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["gateway"]);
    for path in [
        "/api/gateway/status",
        "/api/gateway/connections",
        "/api/gateway/events/stats",
        "/api/gateway/adapters",
    ] {
        assert_eq!(
            call(&app, "GET", path, None).await.0,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
        assert_eq!(
            call(&app, "GET", path, Some("alice")).await,
            (
                StatusCode::FORBIDDEN,
                json!({ "error": "Admin access required" })
            ),
            "{path}"
        );
    }
    let (s, status) = call(&app, "GET", "/api/gateway/status", Some("admin")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(status["started"], true);
    assert_eq!(
        status["connections"],
        json!({ "total": 0, "authenticated": 0, "preAuth": 0 })
    );
    assert!(status["events"]["totalPublished"].is_u64(), "{status}");
    assert_eq!(
        call(&app, "GET", "/api/gateway/connections", Some("admin"))
            .await
            .1,
        json!({ "connections": [], "total": 0 })
    );
    assert_eq!(
        call(&app, "GET", "/api/gateway/adapters", Some("admin"))
            .await
            .1,
        json!({ "adapters": [{ "connected": true, "name": "Web Chat", "type": "webchat" }] })
    );
    pool.close().await;
}

#[tokio::test]
async fn dark_swarm_list_caps_at_500_newest_and_keeps_detail() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(
            "DELETE FROM swarm_nodes WHERE root_session_id = '{CHAT}';
         INSERT INTO swarm_nodes (id, root_session_id, user_id, depth, kind, role, topic_path,
             model, status, token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash, created_at)
         SELECT 'boundary-' || n, '{CHAT}', '{ALICE}', 0, 'root', 'general', 'everyday',
             'm', 'running', 100, 1000, 6, 'h',
             '2020-01-01T00:00:00Z'::timestamptz + n * interval '1 second'
         FROM generate_series(0, 500) AS n;"
        ),
    )
    .await;
    let app = app(&pool, &["swarm"]);
    let started = std::time::Instant::now();
    let (status, body) = call(
        &app,
        "GET",
        &format!("/api/swarm/nodes?rootSessionId={CHAT}"),
        Some("alice"),
    )
    .await;
    eprintln!(
        "benchmark: list 501 seeded nodes: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(status, StatusCode::OK, "{body}");
    let nodes = body["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 500);
    for (index, node) in nodes.iter().enumerate() {
        assert_eq!(node["id"], format!("boundary-{}", 500 - index));
    }
    // The limit applies only to the list, never the detail endpoint.
    assert_eq!(
        call(&app, "GET", "/api/swarm/nodes/boundary-0", Some("alice"))
            .await
            .1["node"]["id"],
        "boundary-0"
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn dark_swarm_cancel_cycle_is_bounded_and_repeatable() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        "UPDATE swarm_nodes SET parent_node_id = 'n-b' WHERE id = 'n-root'",
    )
    .await;
    let app = app(&pool, &["swarm"]);
    let started = std::time::Instant::now();
    for _ in 0..2 {
        let (status, body) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            call(
                &app,
                "POST",
                "/api/swarm/nodes/n-root/cancel",
                Some("alice"),
            ),
        )
        .await
        .expect("cyclic graph cancel must terminate");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "cancelled": true, "nodeId": "n-root",
                "descendantIds": ["n-a", "n-b"], "stoppedLive": 3
            })
        );
    }
    eprintln!(
        "benchmark: two cyclic tree cancels: {:?} (observational)",
        started.elapsed()
    );
    let completed: (String, Option<String>) =
        sqlx::query_as("SELECT status::text, error FROM swarm_nodes WHERE id = 'n-b'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(completed, ("completed".into(), None));
    let untouched: String =
        sqlx::query_scalar("SELECT status::text FROM swarm_nodes WHERE id = 'n-space'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(untouched, "running");
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn dark_swarm_refused_and_missing_cancels_leave_rows_unchanged() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let snapshot = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT row_to_json(n)::text FROM swarm_nodes n ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let before = snapshot().await;
    let app = app(&pool, &["swarm"]);
    for (id, token, status, error) in [
        (
            "n-root",
            Some("bob"),
            StatusCode::NOT_FOUND,
            "Not authorized",
        ),
        (
            "n-space",
            Some("admin"),
            StatusCode::NOT_FOUND,
            "Not authorized",
        ),
        (
            "missing",
            Some("alice"),
            StatusCode::OK,
            "Swarm node not found",
        ),
        ("n-root", None, StatusCode::UNAUTHORIZED, "Unauthorized"),
    ] {
        let (actual, body) = call(
            &app,
            "POST",
            &format!("/api/swarm/nodes/{id}/cancel"),
            token,
        )
        .await;
        assert_eq!(actual, status, "{body}");
        // Anonymous errors belong to shared authentication middleware.
        if token.is_some() {
            assert_eq!(body, json!({ "error": error }));
        }
        assert_eq!(snapshot().await, before);
    }
    let agent: String = sqlx::query_scalar("SELECT status::text FROM agents WHERE id = 'n-a'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(agent, "running");
    pool.close().await;
    drop(pg);
}
