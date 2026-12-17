//! The native `/api/health*` routes with the Node reference unreachable
//! (`127.0.0.1:1`): every request is answered here, none is a 502 from the
//! proxy (67921d0e, D14).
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

const ADMIN: &str = "44444444-4444-4444-8444-444444444444";
const TOKEN: &str = "health-qa";

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, 'health-qa', true)")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000004', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(ADMIN).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ADMIN, "username": "health-qa", "isAdmin": true,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(TOKEN))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn get(app: &Router, path: &str, signed_in: bool) -> (StatusCode, Value) {
    let mut req = Request::builder().uri(path);
    if signed_in {
        req = req.header("authorization", format!("Bearer {TOKEN}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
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

#[tokio::test]
async fn health_answers_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    ));

    for path in [
        "/api/health",
        "/api/health/",
        "/api/health/live",
        "/api/health/ready",
        "/api/health/database",
        "/api/health/storage",
    ] {
        let (status, body) = get(&app, path, false).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    assert_eq!(
        get(&app, "/api/health/ready", false).await.1,
        json!({"ready": true})
    );
    assert_eq!(
        get(&app, "/api/health/live", false).await.1,
        json!({"live": true})
    );
    let db = get(&app, "/api/health/database", false).await.1;
    assert_eq!(
        (db["service"].as_str(), db["status"].as_str()),
        (Some("database"), Some("healthy"))
    );

    for path in [
        "/api/health/time",
        "/api/health/browser-bridge",
        "/api/health/features",
    ] {
        let (status, body) = get(&app, path, false).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_eq!(body, json!({"error": "Authentication required"}));
    }

    let (status, body) = get(&app, "/api/health/browser-bridge", true).await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({"connected": false}))
    );
    let (status, body) = get(&app, "/api/health/time", true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["timezone"].is_string() && body["utcOffset"].is_i64(),
        "{body}"
    );

    // No model rows: every feature is off, each with its hint.
    let (status, body) = get(&app, "/api/health/features", true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["features"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[0]["topic"], "general");
    assert!(rows[0]["required"].as_bool().unwrap());
    assert!(
        rows.iter()
            .all(|r| r["configured"] == false && r["model"].is_null() && r["hint"].is_string())
    );
    drop(pg);
}
