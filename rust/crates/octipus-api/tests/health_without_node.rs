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
use axum::http::{StatusCode, header};
use axum::response::Response;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "44444444-4444-4444-8444-444444444444";
const MEMBER: &str = "44444444-4444-4444-8444-444444444445";
const ADMIN_TOKEN: &str = "health-qa-admin";
const MEMBER_TOKEN: &str = "health-qa-member";

async fn seed_session(pool: &PgPool, id: &str, token: &str, admin: bool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, $3)")
        .bind(id)
        .bind(token)
        .bind(admin)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES ($1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(id).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": id, "username": token, "isAdmin": admin,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn request(app: &Router, path: &str, token: Option<&str>) -> Response {
    let mut req = Request::builder().uri(path);
    if let Some(token) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    app.clone().oneshot(req).await.unwrap()
}

async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let res = request(app, path, token).await;
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn health_app(pool: PgPool) -> Router {
    router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool, Env::default())),
    ))
}

#[tokio::test]
async fn health_answers_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed_session(&pool, ADMIN, ADMIN_TOKEN, true).await;
    seed_session(&pool, MEMBER, MEMBER_TOKEN, false).await;
    let app = health_app(pool.clone());

    for path in [
        "/api/health",
        "/api/health/",
        "/api/health/live",
        "/api/health/ready",
        "/api/health/database",
        "/api/health/storage",
    ] {
        let (status, body) = get(&app, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    assert_eq!(
        get(&app, "/api/health/ready", None).await.1,
        json!({"ready": true})
    );
    assert_eq!(
        get(&app, "/api/health/live", None).await.1,
        json!({"live": true})
    );
    let db = get(&app, "/api/health/database", None).await.1;
    assert_eq!(
        (db["service"].as_str(), db["status"].as_str()),
        (Some("database"), Some("healthy"))
    );

    for path in [
        "/api/health/time",
        "/api/health/browser-bridge",
        "/api/health/features",
    ] {
        for token in [None, Some("unknown-health-session")] {
            let (status, body) = get(&app, path, token).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
            assert_eq!(body, json!({"error": "Authentication required"}));
        }
    }

    let member = Some(MEMBER_TOKEN);
    let (status, body) = get(&app, "/api/health/browser-bridge", member).await;
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({"connected": false}))
    );
    let (status, body) = get(&app, "/api/health/time", member).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["timezone"].is_string() && body["utcOffset"].is_i64(),
        "{body}"
    );
    assert_eq!(
        get(&app, "/api/health/features", member).await,
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Admin access required"})
        )
    );

    // No model rows: every feature is off, each with its hint.
    let admin = Some(ADMIN_TOKEN);
    let (status, body) = get(&app, "/api/health/features", admin).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["features"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[0]["topic"], "general");
    assert!(rows[0]["required"].as_bool().unwrap());
    assert!(
        rows.iter()
            .all(|r| r["configured"] == false && r["model"].is_null() && r["hint"].is_string())
    );

    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, is_default, supports_vision, topics)
         VALUES ('Default vision', 'openai', 'test-default', true, true, ARRAY['build'])",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_feature_models(
        &app,
        &[
            ("chat", "Default vision"),
            ("build", "Default vision"),
            ("vision", "Default vision (default model)"),
            ("ocr", "Default vision (default model)"),
        ],
    )
    .await;

    sqlx::query(
        r#"INSERT INTO model_config (name, provider, model_id, is_enabled, topic_roles)
         VALUES
            ('Vision lane', 'openai', 'test-vision', true, '{"vision":"primary"}'),
            ('Disabled OCR', 'openai', 'test-ocr', false, '{"ocr":"primary"}')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_feature_models(&app, &[("vision", "Vision lane"), ("ocr", "Vision lane")]).await;
    drop(pg);
}

#[tokio::test]
#[ignore = "readiness latency benchmark; run explicitly"]
async fn readiness_benchmark() {
    const SAMPLES: usize = 100;
    let (pg, _, pool) = common::start_pg().await;
    let app = health_app(pool);
    assert_eq!(
        get(&app, "/api/health/ready", None).await,
        (StatusCode::OK, json!({"ready": true}))
    );

    let mut samples = [std::time::Duration::ZERO; SAMPLES];
    for sample in &mut samples {
        let start = std::time::Instant::now();
        let (status, body) = get(&app, "/api/health/ready", None).await;
        *sample = start.elapsed();
        assert_eq!((status, body), (StatusCode::OK, json!({"ready": true})));
    }
    samples.sort_unstable();
    println!(
        "{SAMPLES} in-process readiness requests: median {:?}, p95 {:?}",
        samples[49], samples[94]
    );
    drop(pg);
}

async fn assert_feature_models(app: &Router, expected: &[(&str, &str)]) {
    let (status, body) = get(app, "/api/health/features", Some(ADMIN_TOKEN)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["features"].as_array().unwrap();
    for (key, model) in expected {
        let row = rows.iter().find(|row| row["key"] == *key).unwrap();
        assert_eq!(row["configured"], true, "{row}");
        assert_eq!(row["model"], *model, "{row}");
        assert!(row.get("hint").is_none(), "{row}");
    }
}

#[tokio::test]
async fn lost_database_fails_readiness_but_keeps_liveness() {
    let (pg, _, pool) = common::start_pg().await;
    let warm_app = health_app(pool.clone());
    assert_eq!(
        get(&warm_app, "/api/health/ready", None).await,
        (StatusCode::OK, json!({"ready": true}))
    );
    pool.close().await;
    for app in [warm_app, health_app(pool)] {
        assert_unhealthy_probes(&app).await;
    }
    drop(pg);
}

async fn assert_unhealthy_probes(app: &Router) {
    let ready = request(app, "/api/health/ready", None).await;
    assert_eq!(ready.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        ready.headers()[header::CONTENT_TYPE],
        "text/plain;charset=UTF-8"
    );
    let body = to_bytes(ready.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"ready": false, "database": false, "storage": false})
    );
    assert_eq!(
        get(app, "/api/health/live", None).await,
        (StatusCode::OK, json!({"live": true}))
    );
    for service in ["database", "storage"] {
        assert_eq!(
            get(app, &format!("/api/health/{service}"), None).await,
            (
                StatusCode::OK,
                json!({"service": service, "status": "unhealthy"})
            )
        );
    }
}
