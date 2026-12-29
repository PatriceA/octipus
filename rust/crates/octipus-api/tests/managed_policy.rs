//! The managed policy file in a running server: a locked setting holds its
//! value against every way of changing it, the browser tools are gone and no
//! guest link works.
//! One test: a policy holds for the whole process. Needs Docker.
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
use octipus_api::{AppState, policy, router};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// Alice is an administrator.
async fn app(pool: &PgPool) -> Router {
    sql(
        pool,
        &format!("INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', true);"),
    )
    .await;
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ALICE, "username": "alice", "isAdmin": true, "createdAt": iso(now),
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
async fn a_locked_setting_holds_and_the_browser_is_gone() {
    let (pg, _url, pool) = common::start_pg().await;
    let found = policy::parse(
        "[settings]\n\"plugins.requireSignature\" = true\n[disable]\nbrowser = true\nchannels = true\nguest_links = true\n",
    )
    .unwrap();
    // A value from before the policy, which the start replaces.
    sql(
        &pool,
        "INSERT INTO settings (key, value, value_type, category)
           VALUES ('plugins.requireSignature', 'false', 'boolean', 'plugins')",
    )
    .await;
    policy::install(found);
    policy::apply(&pool, policy::current()).await.unwrap();
    let app = app(&pool).await;
    let key = "plugins.requireSignature";
    let locked = |answer: &Value| answer.to_string().contains("locked by the policy file");
    let stored = async || -> String {
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'plugins.requireSignature'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(stored().await, "true");

    let ways = [
        (
            "PUT",
            format!("/api/settings/{key}"),
            json!({"value": false}),
        ),
        (
            "PUT",
            "/api/settings/batch".to_owned(),
            json!({"settings": {key: false}}),
        ),
        ("POST", format!("/api/settings/{key}/reset"), Value::Null),
    ];
    for (method, path, body) in ways {
        let (status, answer) = request(&app, method, &path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        assert!(locked(&answer), "{path}: {answer}");
        assert_eq!(stored().await, "true", "{path}");
    }
    // An unlocked setting changes as before.
    let (_, answer) = request(
        &app,
        "PUT",
        "/api/settings/plugins.sandbox",
        json!({"value": "required"}),
    )
    .await;
    assert!(!locked(&answer), "{answer}");

    let (status, tools) = request(&app, "GET", "/api/tools", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{tools}");
    let text = tools.to_string();
    assert!(text.contains("\"filesystem\""), "{text}");
    assert!(
        !text.contains("\"browser\"") && !text.contains("\"browser-ext\""),
        "{text}"
    );
    // A guest link from before the policy shows nothing, and none is made.
    let token = "t".repeat(43);
    let chat = "cccccccc-0000-4000-8000-000000000001";
    sql(
        &pool,
        &format!(
            "INSERT INTO sessions (id, user_id, channel_type, channel_id, kind)
               VALUES ('{chat}', '{ALICE}', 'webchat', 'c1', 'chat');
             INSERT INTO session_guest_links (session_id, user_id, token_hash, expires_at)
               VALUES ('{chat}', '{ALICE}', '{}', now() + interval '1 hour');",
            octipus_security::crypto::sha256_hex(token.as_bytes())
        ),
    )
    .await;
    let mut req = Request::builder()
        .uri("/api/guest/session")
        .header("x-octipus-guest", &token)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let links = format!("/api/sessions/{chat}/guest-links");
    let (status, answer) = request(&app, "POST", &links, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert!(answer.to_string().contains("policy file"), "{answer}");
    drop(pg);
}
