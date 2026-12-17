//! 677673fe deviation, pinned: `DELETE /api/auth/channel-bindings/{type}/{id}`
//! decodes `externalId` once, in the router. Node's handler runs
//! `decodeURIComponent` on Elysia's already decoded value, so an id that
//! itself contains a `%` escape unbinds a different chat (or fails with a
//! `URIError` for a bare `%`). Rust unbinds exactly the id the client sent.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const USER: &str = "5d0c1b7a-2f3e-4a6b-9c8d-7e6f5a4b3c21";
const TOKEN: &str = "r1-unbind-user";

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, $2)")
        .bind(USER)
        .bind(TOKEN)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let session = json!({
        "userId": USER, "username": TOKEN, "isAdmin": false,
        "createdAt": now.to_rfc3339(), "lastActivityAt": now.to_rfc3339(),
        "expiresAt": (now + chrono::Duration::hours(1)).to_rfc3339()
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(TOKEN))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
    for external in ["a%41b", "aAb", "50%"] {
        sqlx::query(
            "INSERT INTO channel_identities (user_id, channel_type, external_id) VALUES ($1::uuid, 'telegram', $2)",
        )
        .bind(USER)
        .bind(external)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn unbind(app: &axum::Router, encoded: &str) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/api/auth/channel-bindings/telegram/{encoded}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    let reply = app.clone().oneshot(request).await.unwrap();
    let status = reply.status();
    let body = serde_json::from_slice(&to_bytes(reply.into_body(), usize::MAX).await.unwrap())
        .unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn unbind_decodes_the_external_id_once() {
    let (_pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let env: Env = [("MODULES_ENABLED".to_owned(), "channels".to_owned())].into();
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    ));

    // `a%41b` sent as `a%2541b`: Node would decode it to `aAb`.
    let (status, body) = unbind(&app, "a%2541b").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "unbound": true }));
    // A bare `%` (`50%25`): Node's second decode throws.
    let (status, body) = unbind(&app, "50%25").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let left: Vec<String> = sqlx::query_scalar(
        "SELECT external_id FROM channel_identities WHERE user_id = $1::uuid ORDER BY external_id",
    )
    .bind(USER)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(left, ["aAb"], "only the ids the client sent are unbound");
    pool.close().await;
}
