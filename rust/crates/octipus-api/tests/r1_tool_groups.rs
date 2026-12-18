//! R1 (D14): the tool groups K4 left without a Rust registry entry, served
//! by `POST /api/tools/{id}/tools/{name}/execute` through the same
//! `turn_tools::build_groups` a turn uses. The Node upstream is
//! `127.0.0.1:1`, so a hand-over would come back proxied. Answers follow
//! conformance/baseline/26-mcp-tools.json where it records the call.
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
const CASE: &str = "cccccccc-0000-4000-8000-00000000000c";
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

const MASTER: (&str, &str) = (
    "MASTER_KEY",
    "test-only-master-key-0123456789abcdef0123456789abcdef",
);

/// One call: native, and the status and body Node answers.
async fn expect(front: &Router, tool: &str, args: Value, status: StatusCode) -> Value {
    let (got, body, kind) = exec(front, tool, args).await;
    assert_ne!(kind, Some(RouteKind::Proxied), "{tool}");
    assert_eq!(got, status, "{tool}: {body}");
    assert_ne!(
        body,
        json!({ "error": format!("Tool '{tool}' not found") }),
        "{tool}"
    );
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remaining_node_groups_execute_natively() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let root = tempfile::tempdir().unwrap();
    setting(
        &pool,
        "workspace.rootPath",
        &json!(root.path().to_str().unwrap()),
    )
    .await;
    // Conformance's install: these modules on.
    setting(
        &pool,
        "modules.enabled",
        &json!(["inbox", "artifacts", "people", "channels", "protection"]),
    )
    .await;
    let front = app(&pool, &[MASTER]);

    // email-processor: conformance's two calls (26-mcp-tools).
    let body = expect(
        &front,
        "email-processor__process_emails",
        json!({ "batch_size": 1, "provider": "gmail" }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        json!({ "code": "tool_execution_failed", "error": "Tool execution failed: Google Workspace not connected. Connect your Google account in Settings > Integrations." })
    );
    let body = expect(
        &front,
        "email-processor__get_email_summary",
        json!({ "id": "conformance-none", "provider": "gmail" }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["code"], "tool_execution_failed", "{body}");
    // An uncertain call stops the next one in the same (empty) session,
    // as Node's recovery journal does; start each check clean.
    sql(&pool, "DELETE FROM tool_actions").await;
    // The validation refusals and the handled record.
    let body = expect(
        &front,
        "email-processor__save_reply_draft",
        json!({ "provider": "yahoo", "id": "m1", "body": "hi" }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        body,
        json!({ "result": { "error": "provider must be gmail or outlook" } })
    );
    let body = expect(
        &front,
        "email-processor__mark_email_handled",
        json!({ "provider": "gmail", "id": "m1", "outcome": "nope" }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        body,
        json!({ "result": { "error": "outcome must be one of: no_action, task, notified, drafted, replied, archived, other" } })
    );
    let body = expect(
        &front,
        "email-processor__mark_email_handled",
        json!({ "provider": "gmail", "id": "m1", "outcome": "no_action", "note": "  a\n b  " }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        body,
        json!({ "result": { "recorded": true, "id": "m1", "outcome": "no_action" } })
    );
    let row: (String, String, Option<String>) =
        sqlx::query_as("SELECT provider, outcome, note FROM email_handled WHERE message_id = 'm1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        row,
        ("google".into(), "no_action".into(), Some("a b".into()))
    );

    // protection: an agent raises, never lowers.
    sql(
        &pool,
        &format!("INSERT INTO cases (id, user_id, workspace_id, title, protection_level) VALUES ('{CASE}', '{ADMIN}', '{WS}', 'c', 2)"),
    )
    .await;
    let body = expect(
        &front,
        "protection__raise_protection_level",
        json!({ "kind": "case", "id": CASE, "level": 3, "reason": "salary" }),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        body,
        json!({ "result": { "entity": "case", "id": CASE, "from": 2, "level": 3, "effective": 3, "label": "Confidential" } })
    );
    sql(&pool, "DELETE FROM tool_actions").await;
    let body = expect(
        &front,
        "protection__raise_protection_level",
        json!({ "kind": "case", "id": CASE, "level": 1 }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        json!({ "code": "tool_execution_failed", "error": "Tool execution failed: Only a person can lower a protection level (it is 3)" })
    );
    sql(&pool, "DELETE FROM tool_actions").await;

    // inline-ui: a direct call is no root turn that offered interactive answers.
    let body = expect(
        &front,
        "inline-ui__source",
        json!({ "id": "00000000-0000-4000-8000-000000000000" }),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        body,
        json!({ "code": "tool_execution_failed", "error": "Tool execution failed: Interactive answers are not available in this conversation." })
    );
}
