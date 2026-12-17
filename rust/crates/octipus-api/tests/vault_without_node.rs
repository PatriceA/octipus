//! `/api/vault*` and odd request bodies with the Node reference unreachable
//! (`127.0.0.1:1`): every request is answered natively, none is a 502 from
//! the proxy (67921d0e, D14).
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

const USER: &str = "22222222-2222-4222-8222-222222222222";
const MISSING: &str = "33333333-3333-4333-8333-333333333333";

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, 'vault-qa', false)")
        .bind(USER)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000002', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(USER).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": USER, "username": "vault-qa", "isAdmin": false,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("vault-qa"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    kind: &str,
    body: Body,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer vault-qa")
        .header("content-type", kind)
        .body(body)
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

#[tokio::test]
async fn vault_answers_without_node() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    ));
    let json_kind = "application/json";
    let cases: Vec<(&str, String, &str, Body)> = vec![
        ("GET", "/api/vault".into(), json_kind, Body::empty()),
        (
            "GET",
            "/api/vault?workspaceId=aaaaaaaa-0000-4000-8000-00000000000%32".into(),
            json_kind,
            Body::empty(),
        ),
        (
            "POST",
            "/api/vault".into(),
            json_kind,
            Body::from(r#"{"name":"a\u0000b","value":"x"}"#),
        ),
        (
            "POST",
            "/api/vault".into(),
            "application/x-www-form-urlencoded",
            Body::from("name=FORM_KEY&value=v"),
        ),
        (
            "POST",
            "/api/vault".into(),
            "text/plain",
            Body::from("not json"),
        ),
        (
            "PUT",
            "/api/vault/not-a-uuid/login".into(),
            json_kind,
            Body::from("{}"),
        ),
        (
            "PUT",
            format!("/api/vault/{MISSING}/login"),
            json_kind,
            Body::from(
                r#"{"name":"L","username":"u","password":"p","domain":"https://example.com"}"#,
            ),
        ),
        (
            "PUT",
            format!("/api/vault/{MISSING}/api-connection"),
            json_kind,
            Body::from("null"),
        ),
        (
            "POST",
            format!("/api/vault/{MISSING}/api-certificate"),
            json_kind,
            Body::from("{}"),
        ),
        (
            "POST",
            format!("/api/vault/{MISSING}/rotate"),
            json_kind,
            Body::from(r#"{"value":"n"}"#),
        ),
        (
            "DELETE",
            format!("/api/vault/{MISSING}"),
            json_kind,
            Body::empty(),
        ),
    ];
    for (method, path, kind, body) in cases {
        let (status, body) = call(&app, method, &path, kind, body).await;
        assert_ne!(
            status,
            StatusCode::BAD_GATEWAY,
            "{method} {path} reached Node: {body}"
        );
        // A 503 is native too: without a vault key Node also answers "Could not save Login settings".
        eprintln!("{method} {path}: {status} {body}");
    }
    pool.close().await;
    drop(pg);
}
