//! The setup code for the first account (ecosystem plan E5): from this
//! machine the first account is created as before; from another one, or
//! through a proxy, it needs the code the server logged at start. Later
//! accounts follow the registration mode alone. Needs Docker; the container
//! is removed on drop.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, first_account, router};
use octipus_core::config::Env;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    from: &str,
    proxied: bool,
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if proxied {
        req = req.header("x-forwarded-for", "203.0.113.9");
    }
    // The address the browser or CLI typed: this machine's own, or the LAN one.
    let on_this_machine = from.starts_with("127.") || from.starts_with("[::1]");
    req = req.header(
        "host",
        if on_this_machine {
            "127.0.0.1:3005"
        } else {
            "192.168.1.5:3005"
        },
    );
    let mut req = req
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn account(name: &str, code: Option<&str>) -> Value {
    let mut body = json!({ "username": name, "email": format!("{name}@example.com"), "password": "Secret123x" });
    if let Some(code) = code {
        body["setupCode"] = code.into();
    }
    body
}

/// A server on a throwaway database with no account yet.
async fn setup() -> (common::Pg, sqlx::PgPool, Router) {
    let (pg, _url, pool) = common::start_pg().await;
    let state = AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        Env::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    ));
    (pg, pool, router(Arc::new(state)))
}

/// `(firstAccount, setupCodeRequired)` as `from` sees them.
async fn registration(app: &Router, from: &str, proxied: bool) -> (Value, Value) {
    let (_, info) = send(
        app,
        "GET",
        "/api/auth/registration",
        from,
        proxied,
        Value::Null,
    )
    .await;
    (
        info["firstAccount"].clone(),
        info["setupCodeRequired"].clone(),
    )
}

/// `POST /api/auth/register` for `name` from `from`.
async fn register(
    app: &Router,
    from: &str,
    proxied: bool,
    name: &str,
    code: Option<&str>,
) -> (StatusCode, Value) {
    send(
        app,
        "POST",
        "/api/auth/register",
        from,
        proxied,
        account(name, code),
    )
    .await
}

const LAN: &str = "192.168.1.20:5000";
const LOCAL: &str = "127.0.0.1:5000";

#[tokio::test]
async fn the_first_account_from_another_machine_needs_the_setup_code() {
    let (_pg, pool, app) = setup().await;
    assert_eq!(
        registration(&app, LAN, false).await,
        (json!(true), json!(true))
    );
    assert_eq!(
        registration(&app, LOCAL, false).await,
        (json!(true), json!(false))
    );
    // A proxy on this machine forwards from loopback: still another machine.
    assert_eq!(
        registration(&app, LOCAL, true).await,
        (json!(true), json!(true))
    );

    for (from, proxied, code) in [
        (LAN, false, None),
        (LAN, false, Some("ABCDE-FGHJK")),
        (LOCAL, true, None),
    ] {
        let (status, body) = register(&app, from, proxied, "mallory", code).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "setup_code_required", "{body}");
    }
    let users: i64 = sqlx::query_scalar("SELECT count(*) FROM users")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(users, 0);

    // The logged code, as typed: lower case and without the dash.
    let typed = first_account::code().to_lowercase().replace('-', "");
    let (status, body) = register(&app, LAN, false, "ada", Some(&typed)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["isAdmin"], true, "{body}");

    // Once an account exists the code means nothing: the mode decides.
    assert_eq!(
        registration(&app, LAN, false).await,
        (json!(false), json!(false))
    );
    let (status, body) = register(&app, "192.168.1.21:5000", false, "bob", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["isAdmin"], false, "{body}");
}

#[tokio::test]
async fn the_first_account_from_this_machine_needs_no_code() {
    let (_pg, _pool, app) = setup().await;
    let (status, body) = register(&app, "[::1]:5000", false, "ada", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["isAdmin"], true, "{body}");
}
