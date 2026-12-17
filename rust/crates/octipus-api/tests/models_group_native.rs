//! N1 chunk (b): the native `modules`, `onboarding`, `capabilities`,
//! `local-engine`, part of `models`, and `/api/health/{detailed,models}`
//! with the Node reference unreachable (`127.0.0.1:1`): every answer is
//! Rust's (67921d0e, D14).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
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

const ADMIN: &str = "55555555-5555-4555-8555-555555555551";
const MEMBER: &str = "55555555-5555-4555-8555-555555555552";
const A: Option<&str> = Some("chunkb-admin");
const M: Option<&str> = Some("chunkb-member");

async fn seed(pool: &PgPool, id: &str, token: &str, admin: bool) {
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

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let mut req = req.body(body).unwrap();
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
async fn chunk_b_groups_answer_without_node() {
    // DELETE /api/local-engine removes files under OCTIPUS_MODELS_DIR: only
    // with a throwaway directory named by the runner.
    let models_dir = std::env::var_os("OCTIPUS_MODELS_DIR").map(std::path::PathBuf::from);
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, ADMIN, "chunkb-admin", true).await;
    seed(&pool, MEMBER, "chunkb-member", false).await;
    let app = router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    ));
    let g = |p: &'static str, t| {
        let app = app.clone();
        async move { call(&app, Method::GET, p, t, None).await }
    };

    // ── modules ──
    let (s, b) = g("/api/modules", M).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["modules"].as_array().unwrap().len(), 10);
    assert_eq!(b["enabled"], json!([]));
    let caps = b["capabilities"].as_array().unwrap();
    assert_eq!(caps.len(), 6);
    assert_eq!(
        caps[0],
        json!({"id":"embedding","title":"Search & memory","on":false,"reason":"needs an embedding model","setupHref":"/topics"})
    );
    let (s, _) = call(
        &app,
        Method::PUT,
        "/api/modules/mail",
        M,
        Some(json!({"on": true})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, b) = call(
        &app,
        Method::PUT,
        "/api/modules/mail",
        A,
        Some(json!({"on": true})),
    )
    .await;
    assert_eq!(
        (s, &b["enabled"]),
        (StatusCode::OK, &json!(["mail"])),
        "{b}"
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/modules/enable",
        A,
        Some(json!({"ids": ["business", "nope"]})),
    )
    .await;
    assert_eq!(
        (s, b),
        (
            StatusCode::NOT_FOUND,
            json!({"error": "Unknown module: nope"})
        )
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/modules/enable",
        A,
        Some(json!({"ids": ["business"]})),
    )
    .await;
    assert_eq!(
        (s, &b["enabled"]),
        (StatusCode::OK, &json!(["business", "mail"])),
        "{b}"
    );
    let (s, _) = call(
        &app,
        Method::PUT,
        "/api/modules/mail",
        A,
        Some(json!({"on": "yes"})),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE resource_id = 'modules.enabled'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audits, 2);

    // ── onboarding ──
    assert_eq!(
        g("/api/onboarding/progress", M).await,
        (StatusCode::OK, json!({}))
    );
    let (s, b) = call(&app, Method::PUT, "/api/onboarding/progress", M,
        Some(json!({"dismissed": true, "useCases": ["company", "x"], "answers": {"models.key": "secret", "a": 1}}))).await;
    assert_eq!(
        (s, &b),
        (
            StatusCode::OK,
            &json!({"answers": {"a": 1}, "useCases": ["company"], "dismissed": true})
        ),
        "{b}"
    );
    assert_eq!(g("/api/onboarding/progress", M).await.1, b);
    let put = |body: &'static str| {
        let app = app.clone();
        async move {
            call(
                &app,
                Method::PUT,
                "/api/onboarding/standing-instructions",
                M,
                Some(json!({"body": body})),
            )
            .await
        }
    };
    let (s, first) = put("# HEARTBEAT\nCheck the mail").await;
    assert_eq!(
        (s, &first["appended"]),
        (StatusCode::OK, &json!(false)),
        "{first}"
    );
    assert_eq!(put("Check the mail").await.1, first);
    let (_, third) = put("Water the plants").await;
    assert_eq!(
        (&third["noteId"], &third["appended"]),
        (&first["noteId"], &json!(true))
    );
    let (body, pinned): (String, bool) =
        sqlx::query_as("SELECT body, pinned FROM notes WHERE slug = 'heartbeat'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        pinned && body.contains("## Added by the setup guide") && body.contains("Water the plants"),
        "{body}"
    );

    // ── capabilities ──
    assert_eq!(g("/api/capabilities", M).await.0, StatusCode::FORBIDDEN);
    assert_eq!(g("/api/capabilities", A).await, (StatusCode::OK, json!([])));
    let (s, b) = call(&app, Method::POST, "/api/capabilities/probe", A, None).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["count"].as_u64().unwrap() > 2, "{b}");
    let rows = g("/api/capabilities", A).await.1;
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["toolId"] == "ollama" && r["installerKind"] == "node-exec"),
        "{rows}"
    );
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/capabilities/docker/install",
        A,
        None,
    )
    .await;
    assert_eq!((s, &b["ok"]), (StatusCode::CONFLICT, &json!(false)), "{b}");

    // ── local engine ──
    let (s, b) = g("/api/local-engine", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(
        (&b["job"], &b["embeddingBound"], &b["engine"]["installed"]),
        (&Value::Null, &Value::Null, &json!(false))
    );
    assert!(
        b["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["default"] == json!(true))
    );
    if models_dir.is_some() {
        sqlx::query("INSERT INTO model_config (name, provider, model_id) VALUES ('local x', 'local-engine', 'x')")
            .execute(&pool).await.unwrap();
        let (s, b) = call(&app, Method::DELETE, "/api/local-engine", A, None).await;
        assert_eq!(
            (s, b),
            (
                StatusCode::OK,
                json!({"ok": true, "removedRows": ["local x"]})
            )
        );
    } else {
        eprintln!("OCTIPUS_MODELS_DIR unset: DELETE /api/local-engine not exercised");
    }
    let (s, b) = call(
        &app,
        Method::POST,
        "/api/local-engine/install",
        A,
        Some(json!({"model": "nope"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(g("/api/local-engine", M).await.0, StatusCode::FORBIDDEN);

    // ── models (this module's part) ──
    assert!(
        g("/api/models/presets", M).await.1["presets"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    let (s, b) = g("/api/models/usage", M).await;
    assert_eq!(
        (s, &b["stats"]["requestCount"]),
        (StatusCode::OK, &json!(0)),
        "{b}"
    );
    assert_eq!(
        g("/api/models/usage/daily?days=7", M).await.1,
        json!({"daily": []})
    );
    assert_eq!(
        g("/api/models/usage/global", M).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        g("/api/models/usage/global?since=2026-01-01", A).await.0,
        StatusCode::OK
    );
    assert_eq!(
        g("/api/models/usage/global?since=garbage", A).await.0,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        g("/api/models/usage/session/not-a-uuid", M).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        g(
            "/api/models/usage/session/00000000-0000-4000-8000-000000000000",
            M
        )
        .await,
        (StatusCode::NOT_FOUND, json!({"error": "Session not found"}))
    );
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id) VALUES ('m1', 'openai', 'gpt-x')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO model_config (name, provider, model_id, owner_user_id) VALUES ($1, 'openai', 'gpt-y', $2::uuid)")
        .bind(format!("u/{MEMBER}/mine")).bind(MEMBER).execute(&pool).await.unwrap();
    let (s, b) = call(&app, Method::POST, "/api/models/m1/default", A, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"success": true})));
    let (s, b) = call(&app, Method::POST, "/api/models/ghost/default", A, None).await;
    assert_eq!((s, b), (StatusCode::OK, json!({"success": false})));
    let personal = format!("/api/models/u%2F{MEMBER}%2Fmine");
    let (s, b) = call(&app, Method::DELETE, &personal, A, None).await;
    assert_eq!(
        (s, &b["deleted"]),
        (StatusCode::FORBIDDEN, &json!(false)),
        "{b}"
    );
    assert_eq!(
        call(&app, Method::DELETE, "/api/models/m1", A, None).await,
        (StatusCode::OK, json!({"deleted": true}))
    );
    let (s, b) = g("/api/models/health", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(
        b["overall"].is_string() && b["services"].as_array().unwrap().len() == 2,
        "{b}"
    );

    // ── health (HealthChecker) ──
    let (s, b) = g("/api/health/detailed", M).await;
    assert_eq!((s, &b["status"]), (StatusCode::OK, &json!("ok")), "{b}");
    assert!(b.get("health").is_none());
    let (s, b) = g("/api/health/detailed", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["health"]["openai"]["status"], "not_configured", "{b}");
    assert_eq!(
        b["health"]["custom"]["message"],
        "No custom endpoints registered"
    );
    assert_eq!(b["health"]["scheduler"]["status"], "not_configured");
    assert_eq!(b["cliExecutables"].as_array().unwrap().len(), 5);
    assert_eq!(g("/api/health/models", M).await.0, StatusCode::FORBIDDEN);
    let (s, b) = g("/api/health/models", A).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(b["providers"].is_array());

    drop(pg);
    if let Some(d) = models_dir {
        let _ = std::fs::remove_dir_all(d);
    }
}
