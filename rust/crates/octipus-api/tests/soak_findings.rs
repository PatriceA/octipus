//! Differences the Phase 6 soak (plan item 2e2e9836, `conformance/soak/soak.py`)
//! found between Node and Rust on a copy of a real database, pinned on an
//! isolated, migrated `PostgreSQL` database.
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

const ADMIN: &str = "22222222-2222-4222-8222-222222222222";

fn app(pool: &PgPool) -> Router {
    let env = Env::from([(
        "MASTER_KEY".to_owned(),
        "soak-findings-master-key-0123456789abcdef".to_owned(),
    )]);
    router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(vec!["voice".to_owned(), "agents".to_owned()])
            .with_native(Native::new(pool.clone(), env)),
    ))
}

async fn seed(pool: &PgPool) {
    sqlx::query(r#"INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '["voice"]', 'json', 'modules')"#)
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, 'soak-admin', true)")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000002', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(ADMIN).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ADMIN, "username": "soak-admin", "isAdmin": true,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("soak-admin"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .uri(path)
        .header("authorization", "Bearer soak-admin")
        .body(Body::empty())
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

/// Soak: the admin's telephony credential no key decrypts (a restored copy,
/// a rotated key). Node catches the admin-vault read
/// (src/voice/telephony/index.ts:38) and reports "not configured"; Rust
/// answered 500.
#[tokio::test]
async fn telephony_health_treats_an_undecryptable_admin_credential_as_missing() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('voice.telephonyProvider', 'twilio', 'string', 'voice')")
        .execute(&pool).await.unwrap();
    for name in ["twilio_account_sid", "twilio_auth_token"] {
        sqlx::query(
            "INSERT INTO vault (user_id, scope, name, credential_type, encrypted_value, encryption_iv, encryption_auth_tag, key_version)
             VALUES ($1, 'user', $2, 'api_key', 'AAAAAAAAAAAAAAAA', 'AAAAAAAAAAAAAAAA', 'AAAAAAAAAAAAAAAAAAAAAA==', 1)",
        )
        .bind(ADMIN)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }
    let (status, body) = get(&app(&pool), "/api/voice/telephony/health").await;
    assert_eq!(
        (status, body),
        (
            StatusCode::OK,
            json!({ "configured": false, "provider": null })
        )
    );
    pool.close().await;
    drop(pg);
}

/// Soak: `GET /api/agents/{id}` from history carried `role`, which Node's
/// history branch (src/api/routes/agents.ts:300) does not return.
#[tokio::test]
async fn agent_by_id_from_history_has_no_role() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    sqlx::query(
        "INSERT INTO agents (id, user_id, session_id, role, status, model) VALUES ('soak-agent', $1, '33333333-3333-4333-8333-333333333333', 'coder', 'completed', 'm')",
    )
    .bind(ADMIN)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = get(&app(&pool), "/api/agents/soak-agent").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "soak-agent", "{body}");
    assert!(body.get("role").is_none(), "{body}");
    pool.close().await;
    drop(pg);
}
