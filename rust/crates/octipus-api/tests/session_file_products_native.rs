//! The inspector reads durable file evidence within the caller's session and
//! filesystem scope, including sessions started on a messaging channel.
#![allow(clippy::unwrap_used)]

use crate::common;

use std::net::SocketAddr;
use std::process::Command;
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

const USER: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const SESSION: &str = "11111111-1111-4111-8111-111111111112";
const OTHER: &str = "11111111-1111-4111-8111-111111111113";

async fn get(app: &Router, path: &str, query: &[(&str, &str)]) -> (StatusCode, Value) {
    let url =
        url::Url::parse_with_params(&format!("http://local/api/sessions/{path}"), query).unwrap();
    let mut request = Request::builder()
        .uri(&url[url::Position::BeforePath..])
        .header("authorization", "Bearer product-test-token")
        .header("x-octipus-workspace", WS)
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn event(pool: &PgPool, session: &str, path: &str, action: &str) {
    sqlx::query("INSERT INTO agent_events (agent_id, session_id, user_id, type, data) VALUES ('file-worker', $1, $2, 'action', $3::jsonb)")
        .bind(session)
        .bind(USER)
        .bind(json!({"type": "file_change", "path": path, "action": action}).to_string())
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // Seed the auth, channel session, evidence and two Git fixtures.
async fn retained_file_products_respect_session_scope_and_skip_unrecorded_changes() {
    let (_pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let workspace = root
        .path()
        .join(format!("users/{USER}/workspaces/products/files"));
    for repo in ["one", "two"] {
        let folder = workspace.join(repo);
        std::fs::create_dir_all(&folder).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&folder)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(folder.join("shared.txt"), format!("File from {repo}")).unwrap();
        std::fs::write(folder.join("unrelated.txt"), "Unrelated").unwrap();
    }
    let outside = root.path().join("hidden.txt");
    std::fs::write(&outside, "Outside permitted workspace").unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{USER}', 'product-user');
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS}', '{USER}', 'default', 'Default', 'products', true, 'personal');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
           VALUES ('{SESSION}', '{USER}', '{WS}', 'telegram', 'one'), ('{OTHER}', '{USER}', '{WS}', 'webchat', 'two');"
    ))).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', $1, 'json', 'system')")
        .bind(json!(root.path()).to_string()).execute(&pool).await.unwrap();
    let auth = json!({
        "userId": USER, "username": "product-user", "isAdmin": false,
        "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z",
        "lastActivityAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("product-test-token"))
    .bind(auth.to_string())
    .execute(&pool)
    .await
    .unwrap();

    event(&pool, SESSION, "one/shared.txt", "write").await;
    event(&pool, SESSION, "one/shared.txt", "edit").await;
    event(&pool, SESSION, "two/shared.txt", "write").await;
    event(&pool, SESSION, outside.to_str().unwrap(), "write").await;
    event(&pool, SESSION, "two/missing.txt", "write").await;
    event(&pool, OTHER, "two/unrelated.txt", "write").await;
    sqlx::query("DELETE FROM agent_events WHERE session_id IN ($1, $2)")
        .bind(SESSION)
        .bind(OTHER)
        .execute(&pool)
        .await
        .unwrap();

    let app = router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    ));
    let (status, files) = get(&app, &format!("{SESSION}/files"), &[("view", "touched")]).await;
    assert_eq!(status, StatusCode::OK, "{files}");
    let found = files["items"].as_array().unwrap();
    assert_eq!(found.len(), 2, "{files}");
    assert_eq!(found[0]["displayPath"], "one/shared.txt");
    assert_eq!(found[0]["status"], "edit");
    let (_, hidden) = get(
        &app,
        &format!("{SESSION}/files"),
        &[("view", "touched"), ("q", "hidden")],
    )
    .await;
    assert_eq!(hidden["items"], json!([]));

    let (status, changes) = get(&app, &format!("{SESSION}/changes"), &[("view", "session")]).await;
    assert_eq!(status, StatusCode::OK, "{changes}");
    let changes = changes["items"].as_array().unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0]["group"], "one");
    assert_eq!(changes[1]["group"], "two");
    let proof = changes[1]["evidenceId"].as_str().unwrap();
    let path = changes[1]["path"].as_str().unwrap();
    let query = [("view", "session"), ("path", path), ("evidence", proof)];
    let (status, diff) = get(&app, &format!("{SESSION}/changes/diff"), &query).await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert_eq!(diff["modified"], "File from two");
    let (status, _) = get(&app, &format!("{OTHER}/changes/diff"), &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let query = [
        ("view", "session"),
        ("path", outside.to_str().unwrap()),
        ("evidence", proof),
    ];
    let (status, _) = get(&app, &format!("{SESSION}/changes/diff"), &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
