//! A schedule switched back on over HTTP waits for its next time: the run it
//! missed while off does not fire at once. Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn app(pool: &PgPool) -> Router {
    sql(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');"
        ),
    )
    .await;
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
    router(Arc::new(AppState::new(None, None).unwrap().with_native(
        Native::new(
            pool.clone(),
            HashMap::from([(
                "MASTER_KEY".to_owned(),
                "test-only-master-key-0123456789abcdef".to_owned(),
            )]),
        ),
    )))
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schedule_switched_back_on_waits_for_its_next_time() {
    let (pg, _url, pool) = common::start_pg().await;
    let app = app(&pool).await;
    let ways = [
        ("POST", "/api/hooks/{id}/toggle", json!({"enabled": true})),
        ("PATCH", "/api/hooks/{id}", json!({"isEnabled": true})),
        (
            "PATCH",
            "/api/recurring-tasks/{id}",
            json!({"isEnabled": true}),
        ),
    ];
    for (method, path, body) in ways {
        let id: String = sqlx::query_scalar(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
             VALUES ($1::uuid, $2, 'schedule', '{\"cronExpression\": \"0 9 * * 1\"}', 'spawn_agent',
                     '{\"agentPrompt\": \"x\"}', false, now() - interval '1 day')
             RETURNING id::text",
        )
        .bind(ALICE)
        .bind(format!("{method} {path}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        let (status, answer) = request(&app, method, &path.replace("{id}", &id), body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        let (enabled, waits): (bool, bool) =
            sqlx::query_as("SELECT is_enabled, next_run_at > now() FROM hooks WHERE id = $1::uuid")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(enabled && waits, "{method} {path}: {enabled} {waits}");
    }
    drop(pg);
}
