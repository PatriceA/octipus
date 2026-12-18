//! R1 Part A, K4 (D14): `POST /api/tools/{id}/tools/{name}/execute` serves
//! every group a native turn builds, gated by module like Node's
//! `registry.findTool` (src/api/routes/tools.ts), with no 503 refusal. The
//! Node upstream is `127.0.0.1:1`, so a hand-over would come back proxied.
//! Answers are the ones recorded in conformance/baseline/26-mcp-tools.json.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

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

const ADMIN: &str = "22222222-2222-4222-8222-222222222222";
const WS: &str = "bbbbbbbb-0000-4000-8000-00000000000b";

async fn exec(app: &Router, tool: &str, args: Value) -> (StatusCode, Value, Option<RouteKind>) {
    let (group, name) = tool.split_once("__").unwrap();
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/api/tools/{group}/tools/{name}/execute"))
        .header("authorization", "Bearer tok-admin")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "args": args }).to_string()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, kind) = (res.status(), res.extensions().get::<RouteKind>().copied());
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        kind,
    )
}

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn seed(pool: &PgPool) {
    sql(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ADMIN}', 'admin', true);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
               VALUES ('{WS}', '{ADMIN}', 'default', 'Default', 'b', true, 'personal');"
        ),
    )
    .await;
    let value = json!({
        "userId": ADMIN, "username": "admin", "isAdmin": true,
        "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z",
        "lastActivityAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("tok-admin"))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn setting(pool: &PgPool, key: &str, value: &Value) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, 'json', 'system')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

/// A fresh front, so the settings snapshot is read again.
fn app(pool: &PgPool, env: &[(&str, &str)]) -> Router {
    let env: Env = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), env));
    router(Arc::new(state))
}

fn not_found(tool: &str) -> Value {
    json!({ "error": format!("Tool '{tool}' not found") })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_execute_serves_node_groups_natively() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().to_str().unwrap();
    setting(&pool, "workspace.rootPath", &json!(ws)).await;

    // Modules off: their groups are not found, core groups run.
    let front = app(&pool, &[]);
    for (tool, args, answer) in [
        (
            "notes__list_notes",
            json!({}),
            json!({ "result": { "notes": [] } }),
        ),
        (
            "tasks__list_tasks",
            json!({}),
            json!({ "result": { "tasks": [] } }),
        ),
        (
            "profiles__list_profiles",
            json!({}),
            not_found("profiles__list_profiles"),
        ),
        (
            "messaging__list_channels",
            json!({}),
            not_found("messaging__list_channels"),
        ),
        (
            "nonexistent__something",
            json!({}),
            not_found("nonexistent__something"),
        ),
        (
            "filesystem__nonexistent_tool",
            json!({}),
            not_found("filesystem__nonexistent_tool"),
        ),
    ] {
        let (status, body, kind) = exec(&front, tool, args).await;
        assert_eq!(status, StatusCode::OK, "{tool}: {body}");
        assert_ne!(kind, Some(RouteKind::Proxied), "{tool}");
        assert_eq!(body, answer, "{tool}");
    }

    // The `people` and `channels` modules on (conformance's install).
    setting(&pool, "modules.enabled", &json!(["people", "channels"])).await;
    let front = app(&pool, &[]);
    let (status, body, _) = exec(&front, "profiles__list_profiles", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({ "result": { "message": "No profiles found. Use create_profile to add people you know.", "profiles": [] } })
    );
    let (status, body, _) = exec(
        &front,
        "profiles__create_profile",
        json!({ "category": "person", "name": "Ada Conformance", "relationship": "colleague" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["created"], true);
    assert_eq!(body["result"]["profile"]["name"], "Ada Conformance");
    let (status, body, kind) = exec(&front, "messaging__list_channels", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(kind, Some(RouteKind::Proxied));
    assert_eq!(
        body,
        json!({ "result": { "channels": [{ "type": "webchat", "name": "Web Chat", "connected": true }] } })
    );
    let (status, body, _) = exec(
        &front,
        "messaging__send_message",
        json!({ "channel": "webchat", "message": "hello", "target": "conformance-nobody" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        json!({ "code": "approval_required", "error": "Tool execution failed: messaging.send_message: Approval required, but this run has no approval channel. Configure a scoped permission before restarting the action." })
    );
    let (status, body, _) = exec(
        &front,
        "notes__write_note",
        json!({ "body": "Links to [[Home]] and #conformance", "title": "Conformance MCP note" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["slug"], "conformance-mcp-note");

    // No 503 any more: a malformed active egress policy and a malformed
    // execution environment list are answered like Node (a tool error or
    // the result), never 'Direct tool policy unavailable'.
    setting(
        &pool,
        "security.egressPolicy",
        &json!({ "rules": "not-a-list" }),
    )
    .await;
    setting(&pool, "security.executionEnvironments", &json!([{}])).await;
    let front = app(&pool, &[]);
    let (status, body, kind) = exec(&front, "notes__list_notes", json!({})).await;
    assert_ne!(kind, Some(RouteKind::Proxied), "{body}");
    assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_ne!(body["error"], "Direct tool policy unavailable");
    sql(&pool, "DELETE FROM settings WHERE key IN ('security.egressPolicy', 'security.executionEnvironments')").await;

    // A trusted JavaScript extension: unknown tools answer first, a known
    // one fails closed (this server never runs JavaScript hooks).
    let front = app(&pool, &[("OCTIPUS_TRUSTED_EXTENSIONS", "/ext/a")]);
    let (status, body, _) = exec(&front, "nonexistent__something", json!({})).await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, not_found("nonexistent__something"))
    );
    let (status, body, _) = exec(&front, "notes__list_notes", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "tool_execution_failed");
    assert!(
        body["error"].as_str().unwrap().contains("extension hooks"),
        "{body}"
    );

    // An enabled in-process package without a wasm entry runs no hook here
    // (it stays refused by the plugin runtime); the call runs.
    sql(&pool, "INSERT INTO plugin_packages (name, version, manifest, enabled) VALUES ('hook', '1', '{\"runtime\": \"in-process\", \"entry\": \"index.js\"}', true)").await;
    let front = app(&pool, &[]);
    let (status, body, _) = exec(&front, "notes__list_notes", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["result"]["notes"].is_array(), "{body}");
}
