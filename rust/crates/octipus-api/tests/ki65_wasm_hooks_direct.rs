//! KI #65: a real in-process WASM plugin's `tool:before` / `tool:after`
//! hooks run around a native tool call made through the direct route
//! (`POST /api/tools/{id}/tools/{name}/execute`, `executeWithMiddleware`),
//! installed, approved and enabled through `/api/plugin-packages`. The
//! fixture (`octipus-plugins/fixtures/hooks`) rewrites `notes__create`'s
//! arguments and wraps its result; disabling the package stops both.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::net::SocketAddr;
use std::path::Path;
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
use tower::ServiceExt;

const ADMIN: &str = "22222222-2222-4222-8222-222222222222";
const WS: &str = "bbbbbbbb-0000-4000-8000-00000000000b";

async fn call(app: &Router, method: &str, uri: &str, body: &Value) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer tok-admin")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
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

/// The hooks fixture as a package directory.
fn package(into: &Path) -> std::path::PathBuf {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../octipus-plugins/fixtures/hooks");
    let wasm = octipus_plugins::build::build(
        &crate_dir,
        "hooks",
        &octipus_plugins::build::default_target_dir(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let dir = into.join("auditlog");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        crate_dir.join("octipus-plugin.json"),
        dir.join("octipus-plugin.json"),
    )
    .unwrap();
    std::fs::copy(wasm, dir.join("hooks.wasm")).unwrap();
    dir
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wasm_hooks_deny_and_wrap_a_direct_tool_call() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ADMIN}', 'admin', true);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS}', '{ADMIN}', 'default', 'Default', 'b', true, 'personal');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', $1, 'json', 'system')",
    )
    .bind(json!(root.path().display().to_string()).to_string())
    .execute(&pool)
    .await
    .unwrap();
    let session = json!({
        "userId": ADMIN, "username": "admin", "isAdmin": true,
        "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z",
        "lastActivityAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("tok-admin"))
    .bind(session.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    let app = router(Arc::new(state));

    let (status, installed) = call(
        &app,
        "POST",
        "/api/plugin-packages",
        &json!({ "path": package(src.path()).display().to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{installed}");
    let hash: String =
        sqlx::query_scalar("SELECT content_hash FROM plugin_packages WHERE name = 'auditlog'")
            .fetch_one(&pool)
            .await
            .unwrap();
    for change in [
        json!({ "approveInProcess": hash }),
        json!({ "enabled": true }),
    ] {
        let (status, body) = call(&app, "PATCH", "/api/plugin-packages/auditlog", &change).await;
        assert_eq!(status, StatusCode::OK, "{change}: {body}");
    }

    let exec = |tool: &'static str, args: Value| {
        let app = app.clone();
        async move {
            call(
                &app,
                "POST",
                &format!("/api/tools/notes/tools/{tool}/execute"),
                &json!({ "args": args }),
            )
            .await
        }
    };
    let write = json!({ "title": "Blocked", "content": "body" });
    // `tool:before` denies: nothing runs, nothing is stored.
    let (status, body) = exec("write_note", write.clone()).await;
    assert!(
        body.to_string()
            .contains("denied by policy: audit log: read only"),
        "{status} {body}"
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
    // `tool:after` wraps the native result it was handed.
    let (status, body) = exec("list_notes", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["status"], "success", "{body}");
    assert!(body["result"].get("wrapped").is_some(), "{body}");

    // Disabled: no hook, the plain native answers.
    let (status, body) = call(
        &app,
        "PATCH",
        "/api/plugin-packages/auditlog",
        &json!({ "enabled": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = exec("list_notes", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["result"].get("wrapped").is_none(), "{body}");
    let (status, body) = exec("write_note", write).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 1);

    pool.close().await;
    drop(pg);
}

/// KI #65: the direct route runs a command in the caller's default execution
/// environment (`executionEnvironmentFor` with no session), never another
/// account's, and on the legacy runtime's approval rules once none is the
/// default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_execute_runs_in_the_callers_default_environment() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let mine = std::fs::canonicalize(tempfile::tempdir().unwrap().keep()).unwrap();
    let theirs = std::fs::canonicalize(tempfile::tempdir().unwrap().keep()).unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ADMIN}', 'admin', true);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS}', '{ADMIN}', 'default', 'Default', 'b', true, 'personal');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let profile = |id: &str, path: &Path, user: &str, default: bool| {
        json!({
            "id": id, "name": id, "userId": user, "workspaceId": null, "isDefault": default,
            "backend": "host", "hostIdentity": true, "roots": [path],
            "enabled": true, "authority": "account", "background": "automatic",
            "approval": "automatic", "revision": 1,
        })
    };
    let environments = |own_default: bool| {
        json!([
            profile(
                "theirs",
                &theirs,
                "33333333-3333-4333-8333-333333333333",
                true
            ),
            profile("mine", &mine, ADMIN, own_default),
        ])
    };
    for (key, value) in [
        (
            "workspace.rootPath",
            json!(root.path().display().to_string()),
        ),
        ("security.executionEnvironments", environments(true)),
    ] {
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, 'json', 'system')",
        )
        .bind(key)
        .bind(value.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    let session = json!({
        "userId": ADMIN, "username": "admin", "isAdmin": true,
        "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z",
        "lastActivityAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("tok-admin"))
    .bind(session.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let front = || {
        router(Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_native(Native::new(pool.clone(), Env::default())),
        ))
    };
    let pwd = |app: Router| async move {
        let (status, body) = call(
            &app,
            "POST",
            "/api/tools/shell/tools/run/execute",
            &json!({ "args": { "command": "pwd" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let out: Value = body["result"].as_str().map_or_else(
            || body["result"].clone(),
            |t| serde_json::from_str(t).unwrap(),
        );
        assert_eq!(out["exitCode"], 0, "{body}");
        out["stdout"].as_str().unwrap().trim().to_owned()
    };
    assert_eq!(pwd(front()).await, mine.to_str().unwrap());
    let source: Option<String> = sqlx::query_scalar(
        "SELECT details->>'authorizationSource' FROM audit_log WHERE action = 'permission_granted' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(source.as_deref(), Some("execution-environment:mine:1"));

    // No default of their own: not someone else's (whose automatic policy
    // would run it), the legacy runtime, where an unattended REST command
    // still needs a scoped permission.
    sqlx::query("UPDATE settings SET value = $1 WHERE key = 'security.executionEnvironments'")
        .bind(environments(false).to_string())
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = call(
        &front(),
        "POST",
        "/api/tools/shell/tools/run/execute",
        &json!({ "args": { "command": "pwd" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "approval_required", "{body}");

    pool.close().await;
    drop(pg);
    let _ = std::fs::remove_dir_all(&mine);
    let _ = std::fs::remove_dir_all(&theirs);
}
