//! The dark `swarm`, `gateway` (3j-3b-5), `topics`, `roles` and `tools` (3j-3b-5b), `agents` and `chat` (3j-3b-5d) route groups against a throwaway
//! Postgres migrated with the repository's SQL migrations: access rules,
//! the cancel cascade and the admin gate. Byte parity with Node is the
//! conformance scenario `agents-recording` (docs/handoffs/7da3a509.md).
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

#[path = "agents_dark/sessions.rs"]
mod sessions_qa;

#[path = "agents_dark/chat_qa.rs"]
mod chat_qa;

#[path = "agents_dark/limit_wait.rs"]
mod limit_wait;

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
    let state = AppState::new(None, None)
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

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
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

    // With the test group disabled, the route gets the native miss.
    let off = self::app(&pool, &[]);
    assert_eq!(
        call(&off, "GET", &list, Some("alice")).await.0,
        StatusCode::NOT_FOUND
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

/// The criterion-2 switch (all eight groups plus `gateway` named) mounts only
/// swarm and gateway: the six groups deferred to e10bac8d answer exactly as
/// with no dark group (still Node's), and each switch mounts only its own
/// group's routes.
#[tokio::test]
async fn dark_switch_mounts_only_ported_groups() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let all = app(
        &pool,
        &[
            "chat", "sessions", "agents", "swarm", "gateway", "roles", "tools", "topics",
        ],
    );
    let off = app(&pool, &[]);
    let nodes = format!("/api/swarm/nodes?rootSessionId={CHAT}");
    // 3j-3b-5d: `chat` and `agents` are served dark too.
    for path in [
        "/api/agents",
        "/api/chat/commands",
        "/api/chat/approvals/pending",
    ] {
        assert_eq!(
            call(&all, "GET", path, Some("admin")).await.0,
            StatusCode::OK,
            "{path}"
        );
        assert_eq!(
            call(&off, "GET", path, Some("admin")).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        call(&all, "GET", &nodes, Some("admin")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&all, "GET", "/api/gateway/status", Some("admin"))
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&all, "GET", "/api/topics", Some("admin")).await.0,
        StatusCode::OK
    );
    for path in [
        "/api/sessions",
        "/api/topics",
        "/api/roles",
        "/api/tools",
        "/api/tools/role-map",
    ] {
        assert_eq!(
            call(&all, "GET", path, Some("admin")).await.0,
            StatusCode::OK,
            "{path}"
        );
        assert_eq!(
            call(&off, "GET", path, Some("admin")).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    // Each test group mounts only its own routes.
    let swarm = app(&pool, &["swarm"]);
    let gateway = app(&pool, &["gateway"]);
    assert_eq!(
        call(&swarm, "GET", "/api/gateway/status", Some("admin"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&gateway, "GET", &nodes, Some("admin")).await.0,
        StatusCode::NOT_FOUND
    );
    pool.close().await;
}

/// Agents and chat must stay independently opt-in, including when unrelated
/// or repeated group names appear in the switch.
#[tokio::test]
async fn dark_agents_and_chat_switches_are_independent() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let started = std::time::Instant::now();
    for (groups, agents_on, chat_on) in [
        (vec![], false, false),
        (vec!["unknown"], false, false),
        (vec!["agents"], true, false),
        (vec!["chat"], false, true),
        (vec!["agents", "chat"], true, true),
        (vec!["chat", "unknown", "agents", "chat"], true, true),
    ] {
        let app = app(&pool, &groups);
        for (path, enabled) in [
            ("/api/agents", agents_on),
            ("/api/chat/commands", chat_on),
            ("/api/chat/approvals/pending", chat_on),
        ] {
            let expected = if enabled {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(
                call(&app, "GET", path, Some("admin")).await.0,
                expected,
                "groups={groups:?} path={path}"
            );
            if enabled {
                for token in [None, Some("invalid-session")] {
                    assert_eq!(
                        call(&app, "GET", path, token).await.0,
                        StatusCode::UNAUTHORIZED,
                        "groups={groups:?} path={path} token={token:?}"
                    );
                }
            }
        }
        // Neither switch may silently activate an unrelated dark group.
        assert_eq!(
            call(&app, "GET", "/api/gateway/status", Some("admin"))
                .await
                .0,
            StatusCode::NOT_FOUND,
            "groups={groups:?}"
        );
    }
    eprintln!(
        "benchmark: six agents/chat switch combinations: {:?} (observational)",
        started.elapsed()
    );
    pool.close().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: chat, then the agent routes.
async fn dark_chat_and_agents_answer_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["chat", "agents"]);
    // A slash command never reaches a model: Node's `handleCommand` answer,
    // both rows stored.
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "alice",
        json!({"message": "/expert Coder", "sessionId": CHAT}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"response": "Unknown command: `/expert`. Type `/help` to see available commands.",
               "sessionId": CHAT, "classification": {"type": "casual", "confidence": 1}})
    );
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT role::text, content FROM messages WHERE session_id = $1::uuid ORDER BY created_at, role DESC",
    )
    .bind(CHAT)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    // Another user's session, an empty message.
    let (status, body) = send(
        &app,
        "POST",
        "/api/chat",
        "bob",
        json!({"message": "hi", "sessionId": CHAT}),
    )
    .await;
    assert_eq!(
        (status, body),
        (StatusCode::NOT_FOUND, json!({"error": "Session not found"}))
    );
    assert_eq!(
        send(&app, "POST", "/api/chat", "bob", json!({"message": ""}))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (_, cmds) = call(&app, "GET", "/api/chat/commands", Some("alice")).await;
    assert_eq!(cmds["commands"].as_array().map(Vec::len), Some(15));
    let (_, approve) = send(
        &app,
        "POST",
        "/api/chat/approve",
        "alice",
        json!({"requestId": "x", "approved": true}),
    )
    .await;
    assert_eq!(
        approve,
        json!({"error": "Approval request not found or already resolved"})
    );
    // No model configured: the router says so, a spawn refuses.
    let (_, routed) = send(
        &app,
        "POST",
        "/api/agents/route",
        "alice",
        json!({"message": "Search for weather in Berlin"}),
    )
    .await;
    assert_eq!(
        routed,
        json!({"model": null, "topic": "general", "confidence": 0.3,
               "reason": "No model configured. Please add one in the Models page."})
    );
    let (_, spawned) = send(
        &app,
        "POST",
        "/api/agents",
        "alice",
        json!({"sessionId": CHAT}),
    )
    .await;
    assert_eq!(
        spawned,
        json!({"error": "No model configured. Please add one in the Models page."})
    );
    // History: alice sees her row, bob none; an unknown id is not found.
    let (_, list) = call(&app, "GET", "/api/agents", Some("alice")).await;
    assert_eq!(
        (list["total"].clone(), list["agents"][0]["id"].clone()),
        (json!(1), json!("n-a"))
    );
    let (_, list) = call(&app, "GET", "/api/agents", Some("bob")).await;
    assert_eq!(list["total"], json!(0));
    for (method, path) in [
        ("GET", "/api/agents/nope"),
        ("GET", "/api/agents/nope/events"),
        ("POST", "/api/agents/nope/stop"),
        ("DELETE", "/api/agents/nope"),
    ] {
        assert_eq!(
            call(&app, method, path, Some("alice")).await.1,
            json!({"error": "Agent not found"}),
            "{path}"
        );
    }
    let (_, events) = call(&app, "GET", "/api/agents/n-a/events", Some("alice")).await;
    assert_eq!(
        events,
        json!({"source": "persisted", "nextCursor": 0, "hasMore": false, "events": []})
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

/// The swarm parity script: every read and cancel answer, refusals included,
/// with the tree as `seed` leaves it. Cancels run last-but-reads so the
/// cascade, a repeated cancel and the admin bypass are all answered.
fn swarm_ops() -> Vec<(&'static str, String, &'static str)> {
    let list = |s: &str| format!("/swarm/nodes?rootSessionId={s}");
    let node = |id: &str| format!("/swarm/nodes/{id}");
    let cancel = |id: &str| format!("/swarm/nodes/{id}/cancel");
    vec![
        ("GET", list(CHAT), "alice"),
        ("GET", list(CHAT), "admin"),
        ("GET", list(CHAT), "bob"),
        ("GET", list(SPACE_CHAT), "admin"),
        ("GET", list("nope"), "alice"),
        ("GET", list(""), "alice"),
        ("GET", node("n-b"), "alice"),
        ("GET", node("n-root"), "admin"),
        ("GET", node("n-b"), "bob"),
        ("GET", node("n-space"), "admin"),
        ("GET", node("nope"), "alice"),
        ("POST", cancel("n-a"), "bob"),
        ("POST", cancel("n-space"), "admin"),
        ("POST", cancel("nope"), "alice"),
        ("POST", cancel("n-root"), "alice"),
        ("POST", cancel("n-root"), "alice"),
        ("POST", cancel("n-b"), "admin"),
        ("GET", node("n-root"), "alice"),
        ("GET", list(CHAT), "alice"),
    ]
}

/// The swarm and agent rows a cancel touches; write stamps reduced to set/unset.
async fn swarm_rows(pool: &PgPool) -> Value {
    let text: String = sqlx::query_scalar(
        "SELECT jsonb_build_object(
           'swarm', (SELECT jsonb_agg(jsonb_build_object('id', id, 'status', status, 'error', error,
              'completedAt', completed_at IS NOT NULL) ORDER BY id) FROM swarm_nodes),
           'agents', (SELECT jsonb_agg(jsonb_build_object('id', id, 'status', status, 'error', error) ORDER BY id) FROM agents))::text",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&text).unwrap()
}

fn swarm_peer(url: &str, ops: &[(&str, String, &str)]) -> Vec<Value> {
    let users = |u: &str| match u {
        "alice" => json!({ "id": ALICE, "username": "alice", "isAdmin": false }),
        "bob" => json!({ "id": BOB, "username": "bob", "isAdmin": false }),
        _ => json!({ "id": ADMIN, "username": "root", "isAdmin": true }),
    };
    let ops: Vec<Value> = ops
        .iter()
        .map(|(m, p, u)| json!({ "method": m, "path": p, "user": users(u) }))
        .collect();
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-api/tests/swarm-peer.ts"))
        .arg(Value::Array(ops).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "swarm peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// A fresh `completedAt` (the cancel's write stamp) becomes `<stamp>` when it
/// has Node's `toISOString` shape; any other shape stays and differs.
fn mask_stamps(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                let iso = x.as_str().is_some_and(|s| {
                    chrono::DateTime::parse_from_rfc3339(s).is_ok()
                        && s.len() == 24
                        && s.ends_with('Z')
                });
                if k == "completedAt" && iso {
                    *x = json!("<stamp>");
                } else {
                    mask_stamps(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(mask_stamps),
        _ => {}
    }
}

fn swarm_fixture() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/swarm.json")
}

#[test]
fn swarm_stamp_mask_preserves_invalid_shapes_and_non_stamp_values() {
    for stamp in [
        json!(null),
        json!(42),
        json!(true),
        json!(""),
        json!("<stamp>"),
        json!("2026-01-02T03:04:05Z"),
        json!("2026-01-02T03:04:05.678901Z"),
        json!("2026-01-02T03:04:05.678+00:00"),
        json!("2026-99-02T03:04:05.678Z"),
        json!("2026-01-02T03:04:99.678Z"),
    ] {
        let mut answer = json!({"node": {"completedAt": stamp}});
        let before = answer.clone();
        mask_stamps(&mut answer);
        assert_eq!(answer, before, "invalid stamp must remain observable");
    }
}

#[test]
fn swarm_stamp_mask_changes_only_exact_completed_at_keys_recursively() {
    let stamp = "2026-01-02T03:04:05.678Z";
    let mut answer = json!({
        "status": 200,
        "answers": [{"node": {
            "id": "n-root", "status": "cancelled", "error": "cancelled_by_user",
            "completedAt": stamp, "createdAt": stamp, "completed_at": stamp
        }}],
        "rows": {"completedAt": true},
        "unrelated": [stamp]
    });
    let mut expected = answer.clone();
    expected["answers"][0]["node"]["completedAt"] = json!("<stamp>");
    mask_stamps(&mut answer);
    assert_eq!(answer, expected);
    // Applying normalization twice must not hide another difference.
    mask_stamps(&mut answer);
    assert_eq!(answer, expected);
}

/// The Rust answers and resulting rows for `swarm_ops` on a fresh seed.
async fn rust_swarm_run(pool: &PgPool) -> Value {
    let app = app(pool, &["swarm"]);
    let mut answers = vec![];
    for (m, p, u) in swarm_ops() {
        let (s, body) = call(&app, m, &format!("/api{p}"), Some(u)).await;
        answers.push(json!({ "status": s.as_u16(), "body": body }));
    }
    let mut run = json!({ "answers": answers, "rows": swarm_rows(pool).await });
    mask_stamps(&mut run);
    run
}

/// Successful detail and cancel, refusals and the rows a cancel leaves, equal
/// to Node's `swarmRoutes` on the same seeded database (restored in between).
/// `fixtures/swarm.json` is Node's result (`RECORD_SWARM_FIXTURE=1`).
#[tokio::test]
async fn dark_swarm_answers_equal_node() {
    let (pg, url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        // Fixed stamps so the recorded fixture does not move with the clock.
        "UPDATE swarm_nodes SET created_at = '2026-01-02T03:04:05.678Z';
         CREATE TABLE snap_swarm AS SELECT * FROM swarm_nodes; CREATE TABLE snap_agents AS SELECT * FROM agents;",
    )
    .await;
    let from_rust = rust_swarm_run(&pool).await;
    exec(
        &pool,
        "DELETE FROM swarm_nodes; INSERT INTO swarm_nodes SELECT * FROM snap_swarm;
         DELETE FROM agents; INSERT INTO agents SELECT * FROM snap_agents;",
    )
    .await;
    let answers = swarm_peer(&url, &swarm_ops());
    let mut from_node = json!({ "answers": answers, "rows": swarm_rows(&pool).await });
    mask_stamps(&mut from_node);
    pool.close().await;
    drop(pg);
    if std::env::var_os("RECORD_SWARM_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(swarm_fixture(), text).unwrap();
    }
    let ops = swarm_ops();
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            from_rust["answers"][i], from_node["answers"][i],
            "op {i} differs from Node: {op:?}"
        );
    }
    assert_eq!(from_rust["rows"], from_node["rows"]);
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(swarm_fixture())
            .expect("fixtures/swarm.json (record with RECORD_SWARM_FIXTURE=1)"),
    )
    .unwrap();
    assert_eq!(
        from_node, recorded,
        "Node moved away from the recorded fixture"
    );
}

// ── topics (3j-3b-5b) ───────────────────────────────────────────────────

async fn call_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn roles_of(pool: &PgPool, name: &str) -> Value {
    let text: String =
        sqlx::query_scalar("SELECT topic_roles::text FROM model_config WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await
            .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: reads, refusals, then the writes.
async fn dark_topics_read_and_write_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    exec(
        &pool,
        &format!(
            "DELETE FROM model_config;
             INSERT INTO model_config (name, provider, model_id, topic_roles, is_enabled, is_default, supports_vision) VALUES
               ('chatty', 'openai', 'gpt-x', '{{\"everyday\": \"primary\"}}', true, true, true),
               ('cheap', 'anthropic', 'claude-x', '{{\"everyday\": \"backup\", \"build\": \"primary\"}}', true, false, false),
               ('off', 'openai', 'gpt-off', '{{}}', false, false, false),
               ('ears', 'local-audio', 'whisper.cpp:base', '{{}}', true, false, false);
             INSERT INTO model_config (name, provider, model_id, owner_user_id) VALUES ('mine', 'openai', 'gpt-mine', '{ALICE}');
             INSERT INTO topics_config (topic, temperature, max_tokens) VALUES ('coding', 0.2, 10), ('verify', 0.7, NULL);"
        ),
    )
    .await;
    let app = app(&pool, &["topics"]);

    let (s, body) = call(&app, "GET", "/api/topics", None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "{body}");
    let (s, body) = call(&app, "GET", "/api/topics", Some("alice")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["topics"].as_array().unwrap().len(), 12);
    assert_eq!(
        body["topics"][0]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["value", "label", "description", "kind"]
    );

    let (s, body) = call(&app, "GET", "/api/topics", Some("admin")).await;
    assert_eq!(s, StatusCode::OK);
    let topic = |v: &str| {
        body["topics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["value"] == v)
            .unwrap()
            .clone()
    };
    let everyday = topic("everyday");
    assert_eq!(
        (
            everyday["primaryModel"].clone(),
            everyday["backupModel"].clone()
        ),
        (json!("chatty"), json!("cheap"))
    );
    // A legacy row folds into its lane; `real` reads as node-postgres parses it.
    assert_eq!(
        (
            topic("build")["temperature"].clone(),
            topic("build")["maxTokens"].clone()
        ),
        (json!(0.2), json!(10))
    );
    assert_eq!(topic("verify")["temperature"], json!(0.7));
    // Vision unbound: the default model reads images; OCR goes the same way.
    assert_eq!(
        topic("vision")["effectiveModel"],
        "chatty (default model reads images)"
    );
    assert_eq!(
        topic("ocr")["effectiveModel"],
        "chatty (default model reads images)"
    );
    let speech = topic("speech");
    assert_eq!(speech["effectiveModel"], Value::Null);
    assert_eq!(speech["offReason"], "No model is bound to the Speech lane.");
    assert_eq!(
        speech.as_object().unwrap().keys().next().unwrap(),
        "effectiveModel"
    );
    assert!(topic("build").get("effectiveModel").is_none());

    // PATCH config.
    let (s, _) = call_json(
        &app,
        "PATCH",
        "/api/topics/everyday/config",
        "alice",
        &json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, body) = call_json(
        &app,
        "PATCH",
        "/api/topics/nope/config",
        "admin",
        &json!({}),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Unknown topic: nope" })
        )
    );
    let (s, _) = call_json(
        &app,
        "PATCH",
        "/api/topics/everyday/config",
        "admin",
        &json!({ "temperature": "hot" }),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, body) = call_json(
        &app,
        "PATCH",
        "/api/topics/everyday/config",
        "admin",
        &json!({ "executorModel": "mine" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    let (s, body) = call_json(
        &app,
        "PATCH",
        "/api/topics/coding/config",
        "admin",
        &json!({ "maxTokens": 99 }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "topic": "build", "executorModel": null, "temperature": 0.2, "maxTokens": 99 })
    );
    let (s, _) = call_json(
        &app,
        "PATCH",
        "/api/topics/build/config",
        "admin",
        &json!({ "maxTokens": 1.5 }),
    )
    .await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);

    // PUT binding refusals.
    let put = |t: &str| format!("/api/topics/{t}/binding");
    let (s, body) = call_json(
        &app,
        "PUT",
        &put("everyday"),
        "admin",
        &json!({ "primaryModel": "ghost" }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown model: ghost" })
        )
    );
    let (s, _) = call_json(
        &app,
        "PUT",
        &put("everyday"),
        "admin",
        &json!({ "primaryModel": "mine" }),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, body) = call_json(
        &app,
        "PUT",
        &put("everyday"),
        "admin",
        &json!({ "primaryModel": "cheap", "backupModel": "cheap" }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "primaryModel and backupModel must differ" })
        )
    );
    let (s, body) = call_json(
        &app,
        "PUT",
        &put("embedding"),
        "admin",
        &json!({ "primaryModel": "cheap" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("its provider ('anthropic') does not implement embeddings. Use a model from a provider that does: ollama, openai, gemini, mistral, zai, voyage, local-engine."), "{body}");
    let (s, body) = call_json(
        &app,
        "PUT",
        &put("speech"),
        "admin",
        &json!({ "primaryModel": "ears" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("Model \"ears\" is not a text-to-speech engine"),
        "{body}"
    );
    let (s, _) = call_json(
        &app,
        "PUT",
        &put("transcription"),
        "admin",
        &json!({ "primaryModel": "ears" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        roles_of(&pool, "ears").await,
        json!({ "transcription": "primary" })
    );

    // Binding: primary moves, the omitted backup stays.
    let (s, body) = call_json(
        &app,
        "PUT",
        &put("chat"),
        "admin",
        &json!({ "primaryModel": "cheap" }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::OK,
            json!({ "topic": "everyday", "primaryModel": "cheap", "backupModel": null })
        )
    );
    assert_eq!(roles_of(&pool, "chatty").await, json!({}));
    assert_eq!(
        roles_of(&pool, "cheap").await,
        json!({ "everyday": "primary", "build": "primary" })
    );

    // assign-all.
    let (s, body) = call_json(
        &app,
        "POST",
        "/api/topics/assign-all",
        "admin",
        &json!({ "model": "off" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    let (s, _) = call_json(&app, "POST", "/api/topics/assign-all", "admin", &json!({})).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, body) = call_json(
        &app,
        "POST",
        "/api/topics/assign-all",
        "admin",
        &json!({ "model": "chatty" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        body["topics"],
        json!(["build", "everyday", "verify", "research", "background"])
    );
    assert_eq!(
        roles_of(&pool, "chatty").await,
        json!({ "build": "primary", "everyday": "primary", "verify": "primary", "research": "primary", "background": "primary" })
    );
    assert_eq!(roles_of(&pool, "cheap").await, json!({}));
    let default: String = sqlx::query_scalar("SELECT name FROM model_config WHERE is_default")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(default, "chatty");
    pool.close().await;
}

// ── roles and tools (3j-3b-5b) ──────────────────────────────────────────

/// The built-in rows `seedRoles` writes, for the roles the tests read.
async fn seed_roles(pool: &PgPool) {
    exec(
        pool,
        "INSERT INTO roles (role, tool_ids, core_tool_ids, critical_rules, description, default_topic,
             system_prompt_template, is_system) VALUES
           ('general', '[\"filesystem\", \"shell\", \"gitlab\", \"mail\", \"mcp\"]', '[\"filesystem\"]', '[\"r1\"]',
            'everything', 'general', 'G', true),
           ('research', '[\"websearch\", \"filesystem\"]', '[]', '[]', 'research', 'research', 'R', true),
           ('orchestrator', '[\"filesystem\"]', '[]', '[]', NULL, 'general', 'O', true),
           ('broken', '[\"filesystem\"]', '[]', '[]', NULL, 'image_generation', 'B', false);",
    )
    .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: reads, refusals, then the writes.
async fn dark_roles_read_and_write_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    seed_roles(&pool).await;
    let app = app(&pool, &["roles"]);

    // Listed: the built-ins with a row, and the operator row that does not
    // load (with why); never the retired system row.
    let (s, body) = call(&app, "GET", "/api/roles", Some("alice")).await;
    assert_eq!(s, StatusCode::OK);
    let roles = body["roles"].as_array().unwrap();
    let ids: Vec<&str> = roles.iter().map(|r| r["role"].as_str().unwrap()).collect();
    assert_eq!(ids, ["broken", "general", "research"]);
    assert!(roles[1].get("systemPromptTemplate").is_none());
    assert_eq!(
        roles[1]["toolIds"],
        json!(["filesystem", "shell", "mail", "mcp"])
    );
    assert_eq!(roles[1]["lane"], "everyday");
    assert_eq!(roles[1]["source"], "builtin");
    assert_eq!(roles[0]["loaded"], false);
    assert_eq!(
        roles[0]["problems"],
        json!(["lane must resolve to a text lane (got 'image_generation')"])
    );
    let (_, body) = call(&app, "GET", "/api/roles", Some("admin")).await;
    assert_eq!(body["roles"][1]["systemPromptTemplate"], "G");
    assert_eq!(body["roles"][1]["criticalRules"], json!(["r1"]));

    // Refusals, in Node's order.
    let post = |b: Value| {
        let app = app.clone();
        async move { call_json(&app, "POST", "/api/roles", "admin", &b).await }
    };
    let (s, body) = call_json(
        &app,
        "POST",
        "/api/roles",
        "alice",
        &json!({ "role": "x1", "toolIds": ["filesystem"], "systemPromptTemplate": "x" }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "Admin access required" })
        )
    );
    let (s, body) = post(json!({ "role": "conf-role" })).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "Invalid request data" })
        )
    );
    let (s, body) =
        post(json!({ "role": "Research", "toolIds": ["filesystem"], "systemPromptTemplate": "x" }))
            .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(
        body["error"],
        "Role already exists: research (registered by Octipus (a built-in role))"
    );
    let (s, body) = post(
        json!({ "role": "orchestrator", "toolIds": ["filesystem"], "systemPromptTemplate": "x" }),
    )
    .await;
    assert_eq!(
        (s, body["error"].clone()),
        (
            StatusCode::CONFLICT,
            json!("A stored role already has the id orchestrator; edit or delete it")
        )
    );
    let (s, body) =
        post(json!({ "role": "agent", "toolIds": ["filesystem"], "systemPromptTemplate": "x" }))
            .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "role id 'agent' is reserved", "problems": ["role id 'agent' is reserved"] })
        )
    );
    let (s, body) =
        post(json!({ "role": "conf-role", "toolIds": [" "], "systemPromptTemplate": "x" })).await;
    assert_eq!(
        (s, body["error"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!("systemPromptTemplate and at least one toolId are required")
        )
    );
    let (s, body) =
        post(json!({ "role": "conf-role", "toolIds": ["nope"], "systemPromptTemplate": "x" }))
            .await;
    assert_eq!(
        (s, body["error"].clone()),
        (StatusCode::BAD_REQUEST, json!("unknown toolIds: nope"))
    );
    let (s, body) = post(
        json!({ "role": "companion", "toolIds": ["filesystem"], "systemPromptTemplate": "x" }),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(
        body["problems"],
        json!(["role id 'companion' is a built-in role and cannot be redefined"])
    );
    let (s, body) = post(json!({ "role": "conf-role", "toolIds": ["filesystem"], "systemPromptTemplate": "x", "displayName": "d".repeat(61) })).await;
    assert_eq!(
        (s, body["problems"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!(["displayName: Too big: expected string to have <=60 characters"])
        )
    );

    // Create, edit, list, delete.
    let (s, body) = post(json!({
        "role": " Conf-Role ", "toolIds": ["filesystem", "shell", "filesystem"], "coreToolIds": ["shell", "git"],
        "criticalRules": ["Be brief", ""], "description": " D ", "displayName": " Conf ", "defaultTopic": "coding",
        "systemPromptTemplate": " p ", "spawns": [], "limits": { "maxTokens": 5000 }
    })).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::OK,
            json!({ "role": "conf-role", "lane": "build" })
        )
    );
    let stored: (String, String, String, Option<String>) = sqlx::query_as(
        "SELECT tool_ids::text, core_tool_ids::text, system_prompt_template, spawns::text FROM roles WHERE role = 'conf-role'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            r#"["filesystem", "shell"]"#.into(),
            r#"["shell"]"#.into(),
            "p".into(),
            Some("[]".into())
        )
    );
    let (s, body) = post(
        json!({ "role": "conf-role", "toolIds": ["filesystem"], "systemPromptTemplate": "x" }),
    )
    .await;
    assert_eq!(
        (s, body["error"].clone()),
        (
            StatusCode::CONFLICT,
            json!("Role already exists: conf-role (registered by an operator (Topics page))")
        )
    );

    let patch = |role: &'static str, b: Value| {
        let app = app.clone();
        async move { call_json(&app, "PATCH", &format!("/api/roles/{role}"), "admin", &b).await }
    };
    let (s, body) = patch(
        "conf-role",
        json!({ "toolIds": ["filesystem"], "readOnly": true, "limits": null }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::OK,
            json!({ "role": "conf-role", "toolIds": ["filesystem"], "lane": "build", "customized": true })
        )
    );
    let core: String =
        sqlx::query_scalar("SELECT core_tool_ids::text FROM roles WHERE role = 'conf-role'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(core, "[]", "the core set follows the tools in force");
    for (b, want) in [
        (
            json!({ "defaultTopic": "image_generation" }),
            "defaultTopic must resolve to a text lane (got 'image_generation')",
        ),
        (
            json!({ "toolIds": [] }),
            "toolIds must not be empty — a role with no tools cannot run",
        ),
        (
            json!({ "systemPromptTemplate": " " }),
            "systemPromptTemplate must not be empty",
        ),
    ] {
        let (s, body) = patch("conf-role", b).await;
        assert_eq!(
            (s, body["error"].clone()),
            (StatusCode::BAD_REQUEST, json!(want))
        );
    }
    let (s, body) = patch("conf-role", json!({ "limits": { "maxTokens": 1 } })).await;
    assert_eq!(
        (s, body["problems"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!(["limits.maxTokens: Too small: expected number to be >=1000"])
        )
    );
    let (s, body) = patch("general", json!({ "spawns": [] })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"],
        "'general' is a built-in role: spawns, spawnedBy, limits and displayName apply to runtime roles only"
    );
    let (s, body) = patch("general", json!({ "toolIds": ["shell", "gitlab"] })).await;
    assert_eq!(
        (s, body["toolIds"].clone()),
        (StatusCode::OK, json!(["shell"]))
    );
    let (s, body) = patch("coding", json!({})).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Role row not found: coding" })
        )
    );
    let (s, body) = patch("orchestrator", json!({})).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Unknown role: orchestrator" })
        )
    );
    // The unloaded row is repaired by an edit.
    let (s, _) = patch("broken", json!({ "defaultTopic": "everyday" })).await;
    assert_eq!(s, StatusCode::OK);
    let (_, body) = call(&app, "GET", "/api/roles", Some("admin")).await;
    let conf = body["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "conf-role")
        .unwrap()
        .clone();
    assert_eq!(conf["displayName"], "Conf");
    assert_eq!(conf["spawns"], json!([]));
    assert_eq!(conf["limits"], Value::Null);
    assert_eq!(conf["readOnly"], true);
    assert_eq!(body["roles"][0]["loaded"], true);

    let delete = |role: &'static str| {
        let app = app.clone();
        async move { call(&app, "DELETE", &format!("/api/roles/{role}"), Some("admin")).await }
    };
    assert_eq!(
        delete("general").await,
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "'general' ships with Octipus and cannot be deleted — edit it instead" })
        )
    );
    assert_eq!(
        delete("conf-role").await,
        (StatusCode::OK, json!({ "deleted": "conf-role" }))
    );
    assert_eq!(
        delete("conf-role").await,
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Unknown role: conf-role" })
        )
    );
    pool.close().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: the inventory, then the permission writes.
async fn dark_tools_read_and_write_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    seed_roles(&pool).await;
    let app = app(&pool, &["tools"]);

    // A non-admin sees what `general` may run, names and schemas only.
    let (s, body) = call(&app, "GET", "/api/tools", Some("alice")).await;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["filesystem", "shell"], "mail's module is off");
    assert!(body["tools"][0].get("status").is_none());
    let (s, body) = call(&app, "GET", "/api/tools/all", Some("alice")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["toolId"] == "filesystem" || t["toolId"] == "shell")
    );

    // The admin inventory: every tool whose module is on, with its status.
    let (_, body) = call(&app, "GET", "/api/tools", Some("admin")).await;
    let tools = body["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .all(|t| t["id"] != "mail" && t["id"] != "cases")
    );
    let fs = tools.iter().find(|t| t["id"] == "filesystem").unwrap();
    assert_eq!(fs["status"], "active");
    assert!(fs.get("statusReason").is_none());
    let google = tools
        .iter()
        .find(|t| t["id"] == "google-workspace")
        .unwrap();
    assert_eq!(
        (google["status"].clone(), google["statusReason"].clone()),
        (
            json!("inactive"),
            json!("Google OAuth credentials not configured")
        )
    );
    let (_, body) = call(&app, "GET", "/api/tools/filesystem", Some("admin")).await;
    assert_eq!(body["id"], "filesystem");
    assert!(body["tools"][0].get("name").is_some());
    let (s, body) = call(&app, "GET", "/api/tools/mail", Some("admin")).await;
    assert_eq!(
        (s, body),
        (StatusCode::OK, json!({ "error": "Tool not found" }))
    );
    let (s, body) = call(&app, "GET", "/api/tools/filesystem", Some("alice")).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "Admin access required" })
        )
    );

    // The role map: the registered roles, off tools dropped.
    let (s, body) = call(&app, "GET", "/api/tools/role-map", Some("admin")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        body["byTool"]["filesystem"],
        json!(
            [
                "ai",
                "architecture",
                "automation",
                "coding",
                "communication",
                "data",
                "design",
                "devops",
                "finance",
                "general",
                "pm",
                "qa",
                "research",
                "review",
                "security",
                "writing"
            ]
            .iter()
            .filter(|r| body["roles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|x| x["role"] == **r
                    && x["toolIds"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("filesystem"))))
            .collect::<Vec<_>>()
        )
    );
    let general = body["roles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "general")
        .unwrap();
    assert_eq!(general["toolIds"], json!(["filesystem", "shell", "mcp"]));
    assert_eq!(general["defaultTopic"], "general");

    // Permissions: scope rules, upsert, delete.
    let put = |b: Value| {
        let app = app.clone();
        async move { call_json(&app, "PUT", "/api/tools/permissions", "alice", &b).await }
    };
    let (s, _) = put(json!({ "toolId": "filesystem", "action": "read", "level": "allow" })).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let (s, body) = put(json!({ "toolId": "filesystem", "action": "read", "level": "DENY" })).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::OK,
            json!({ "permission": { "toolId": "filesystem", "action": "read", "level": "DENY" } })
        )
    );
    let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let (s, body) = put(json!({ "toolId": "filesystem", "action": "read", "level": "ALLOW", "scope": { "expiresAt": later } })).await;
    assert_eq!(
        (s, body["error"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!(
                "A scoped permission needs a future expiry and a session, workspace, path, or command scope."
            )
        )
    );
    let (s, body) = put(json!({ "toolId": "filesystem", "action": "read", "level": "ALLOW", "scope": { "expiresAt": later, "pathPattern": "/x/*" } })).await;
    assert_eq!(
        (s, body["error"].clone()),
        (
            StatusCode::CONFLICT,
            json!(
                "This action is denied. Review and change the denial before granting unattended access."
            )
        )
    );
    let (s, _) = put(json!({ "toolId": "filesystem", "action": "read", "level": "ASK", "reason": "r", "scope": { "expiresAt": later, "pathPattern": "/x/*" } })).await;
    assert_eq!(s, StatusCode::OK);
    let (_, body) = call(&app, "GET", "/api/tools/permissions", Some("alice")).await;
    let p = &body["permissions"][0];
    assert_eq!(
        (
            p["level"].clone(),
            p["reason"].clone(),
            p["conditions"].clone()
        ),
        (
            json!("ASK"),
            json!("r"),
            json!([{ "type": "path_pattern", "value": "/x/*" }])
        )
    );
    assert!(p["expiresAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(body["permissions"].as_array().unwrap().len(), 1);
    // An update without a reason keeps the stored one, as drizzle skips `undefined`.
    let (s, _) = put(json!({ "toolId": "filesystem", "action": "read", "level": "ALLOW" })).await;
    assert_eq!(s, StatusCode::OK);
    let (_, body) = call(&app, "GET", "/api/tools/permissions", Some("alice")).await;
    assert_eq!(
        (
            body["permissions"][0]["level"].clone(),
            body["permissions"][0]["reason"].clone()
        ),
        (json!("ALLOW"), json!("r"))
    );
    let (s, body) = call(
        &app,
        "DELETE",
        "/api/tools/permissions/filesystem/read",
        Some("alice"),
    )
    .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "deleted": true })));
    let (_, body) = call(
        &app,
        "DELETE",
        "/api/tools/permissions/filesystem/read",
        Some("alice"),
    )
    .await;
    assert_eq!(body, json!({ "deleted": false }));

    // Reload: admins only; the test HOME holds no extensions.
    let (s, _) = call(&app, "POST", "/api/tools/reload", Some("alice")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    pool.close().await;
}

/// A role PATCH that waits on another writer's row lock merges onto the
/// committed row instead of writing back the fields it read before.
#[tokio::test]
async fn dark_role_patch_keeps_a_concurrent_write() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    seed_roles(&pool).await;
    let app = app(&pool, &["roles"]);

    let mut other = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM roles WHERE role = 'general' FOR UPDATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let patch = tokio::spawn({
        let app = app.clone();
        async move {
            call_json(
                &app,
                "PATCH",
                "/api/roles/general",
                "admin",
                &json!({ "description": "patched" }),
            )
            .await
        }
    });
    // Wait until the PATCH blocks on the lock, then commit the other write.
    let mut waited = 0;
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE wait_event_type = 'Lock' AND datname = current_database()",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if blocked > 0 {
            break;
        }
        waited += 1;
        assert!(waited < 500, "the PATCH never waited on the row lock");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    sqlx::query("UPDATE roles SET read_only = true WHERE role = 'general'")
        .execute(&mut *other)
        .await
        .unwrap();
    other.commit().await.unwrap();

    let (s, _) = patch.await.unwrap();
    assert_eq!(s, StatusCode::OK);
    let (description, read_only): (Option<String>, bool) =
        sqlx::query_as("SELECT description, read_only FROM roles WHERE role = 'general'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((description.as_deref(), read_only), (Some("patched"), true));
    pool.close().await;
}

/// The dark `sessions` group (3j-3b-5c): the scoped repository's reach, the
/// CRUD round trip and the refusals Node gives.
#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: reads, refusals, then the round trip.
async fn dark_sessions_scope_and_crud_like_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["sessions"]);
    let one = format!("/api/sessions/{CHAT}");

    let (s, body) = call(&app, "GET", "/api/sessions", None).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" })
        )
    );
    // A space's chat is never in a personal list.
    let (s, body) = call(&app, "GET", "/api/sessions", Some("alice")).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["sessions"][0]["id"], CHAT);
    assert_eq!(body["sessions"][0]["completedAt"], Value::Null);
    let (s, body) = call(&app, "GET", &one, Some("bob")).await;
    assert_eq!(
        (s, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Session not found" })
        )
    );
    // An admin's by-id read skips the owner, not the workspace (`personalScope`).
    assert_eq!(
        call(&app, "GET", &one, Some("admin")).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, body) = call(&app, "GET", "/api/sessions/stats/active", Some("alice")).await;
    assert_eq!(body, json!({ "error": "Admin access required" }));

    let (s, body) = send(
        &app,
        "PATCH",
        &one,
        "alice",
        json!({ "title": "Renamed", "pinned": true }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        (body["title"].clone(), body["pinned"].clone()),
        (json!("Renamed"), json!(true))
    );
    assert_eq!(
        send(&app, "PATCH", &one, "alice", json!({ "pinned": "yes" }))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let (s, body) = send(
        &app,
        "POST",
        "/api/sessions",
        "alice",
        json!({ "channelType": "room" }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Rooms are created in a space, not as a chat" })
        )
    );
    let (s, created) = send(
        &app,
        "POST",
        "/api/sessions",
        "alice",
        json!({ "title": "New", "channel": "x" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{created}");
    assert_eq!(
        (
            created["channelType"].clone(),
            created["workspaceId"].clone()
        ),
        (json!("api"), json!(WS_A))
    );
    let id = created["id"].as_str().unwrap().to_owned();
    let (s, body) = call(&app, "GET", "/api/sessions/desk", Some("alice")).await;
    assert_eq!(
        (s, body["total"].clone()),
        (StatusCode::OK, json!(2)),
        "{body}"
    );
    // The seeded agent has no workspace, the chat has one: not its run (`ownRuns`).
    let chat = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == CHAT)
        .unwrap();
    assert_eq!(chat["state"], "idle", "{chat}");
    let (s, body) = call(
        &app,
        "GET",
        &format!("/api/sessions/{CHAT}/model-controls"),
        Some("alice"),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(
        (body["revision"].clone(), body["runs"][0]["id"].clone()),
        (json!(0), json!("n-a"))
    );

    let (_, body) = call(
        &app,
        "GET",
        &format!("/api/sessions/{id}/messages"),
        Some("alice"),
    )
    .await;
    assert_eq!(
        body,
        json!({ "messages": [], "total": 0, "aggregated": false })
    );
    let (_, body) = call(
        &app,
        "GET",
        &format!("/api/sessions/{id}/plan"),
        Some("alice"),
    )
    .await;
    assert_eq!(
        (body["revision"].clone(), body["planMode"].clone()),
        (json!(0), json!(false))
    );
    let (s, body) = send(
        &app,
        "PUT",
        &format!("/api/sessions/{id}/model-controls"),
        "alice",
        json!({ "revision": 99, "overrides": [] }),
    )
    .await;
    assert_eq!(
        (s, body),
        (
            StatusCode::CONFLICT,
            json!({ "error": "Session model settings changed; refresh before saving" })
        )
    );
    let (s, body) = send(
        &app,
        "POST",
        &format!("/api/sessions/{id}/complete"),
        "alice",
        json!({}),
    )
    .await;
    assert_eq!(
        (s, body["status"].clone()),
        (StatusCode::OK, json!("completed"))
    );

    let (s, body) = call(
        &app,
        "DELETE",
        &format!("/api/sessions/{id}"),
        Some("alice"),
    )
    .await;
    assert_eq!((s, body), (StatusCode::OK, json!({ "deleted": true })));
    assert_eq!(
        call(&app, "GET", &format!("/api/sessions/{id}"), Some("alice"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn live_desk_shows_only_scoped_work_and_distinguishes_pause_requests() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool, &["sessions"]);
    exec(
        &pool,
        &format!(
            "INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status, metadata)
             VALUES ('81000000-0000-4000-8000-000000000001', 'personal-root', '{CHAT}', '{ALICE}', '{WS_A}',
                     'Personal pipeline', 'general', 'running', '{{\"pauseRequested\":true}}'),
                    ('81000000-0000-4000-8000-000000000002', 'shared-root', '{SPACE_CHAT}', '{ALICE}', '{SPACE}',
                     'Team pipeline', 'general', 'paused', '{{}}'),
                    ('81000000-0000-4000-8000-000000000004', 'old-root', '{CHAT}', '{ALICE}', '{WS_A}',
                     'Finished pipeline', 'general', 'completed', '{{}}');
             UPDATE pipelines SET updated_at = now() + interval '1 minute'
               WHERE id = '81000000-0000-4000-8000-000000000004';
             INSERT INTO agent_approvals (id, user_id, session_id, agent_id, boot_id, summary, question)
             VALUES ('81000000-0000-4000-8000-000000000003', '{ALICE}', '{CHAT}', 'personal-root', 'fixture',
                     'Fixture', 'Approve?');",
        ),
    )
    .await;

    let path = "/api/sessions/desk?view=live";
    let (status, body) = call(&app, "GET", path, Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], CHAT);
    assert_eq!(rows[0]["queued"], 0);
    assert_eq!(rows[0]["needsInput"], true);
    assert_eq!(rows[0]["pipeline"]["status"], "running");
    assert_eq!(rows[0]["pipeline"]["pausing"], true);

    for token in ["bob", "admin"] {
        let (status, body) = call(&app, "GET", path, Some(token)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessions"], json!([]));
    }
}
