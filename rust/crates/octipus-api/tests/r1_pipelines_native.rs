//! R1 Part A, K3 (D14): the pipelines requests that used to go to Node
//! (`pipelines::to_node`) are answered by Rust. The Node upstream is
//! `127.0.0.1:1`, so a hand-over would come back as a proxied 502. Bodies
//! follow src/api/http/app.ts (`parseBody`, `VALIDATION` → 422) and the
//! route schemas of src/api/routes/pipelines.ts.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, RouteKind, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const SESSION: &str = "bbbbbbbb-0000-4000-8000-00000000000a";
const PAUSED: &str = "cccccccc-0000-4000-8000-000000000001";
const RUNNING: &str = "cccccccc-0000-4000-8000-000000000002";

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<(&str, &str)>,
) -> (StatusCode, Value, Option<RouteKind>) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer tok-alice");
    if let Some((ty, _)) = body {
        req = req.header("content-type", ty);
    }
    let mut req = req
        .body(Body::from(
            body.map(|(_, b)| b.to_owned()).unwrap_or_default(),
        ))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    // Handler replies carry no kind; only a proxied one is marked.
    let (status, kind) = (
        res.status(),
        res.extensions()
            .get::<RouteKind>()
            .copied()
            .or(Some(RouteKind::Native)),
    );
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        kind,
    )
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
           VALUES ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
           VALUES ('{SESSION}', '{ALICE}', '{WS}', 'api', 'api');
         INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, description, status, current_node_key)
           VALUES ('{PAUSED}', 'root', '{SESSION}', '{ALICE}', '{WS}', 'Paused run', 'general', 'Seeded', 'paused', 'n2'),
                  ('{RUNNING}', 'root', '{SESSION}', '{ALICE}', '{WS}', 'Live run', 'general', NULL, 'running', NULL);
         INSERT INTO pipeline_checkpoints (pipeline_id, node_key, state)
           VALUES ('{PAUSED}', 'n1', '{{\"previousOutput\":\"first\",\"visits\":{{\"n1\":1}}}}');"
    )))
    .execute(pool)
    .await
    .unwrap();
    let value = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false,
        "createdAt": "2026-01-01T00:00:00.000Z", "expiresAt": "2099-01-01T00:00:00.000Z",
        "lastActivityAt": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("tok-alice"))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pipelines_stop_bodies_and_paths_stay_native() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    let app = router(Arc::new(state));

    // A live run is stopped here: no walker runs in this process.
    let (status, body, kind) = call(
        &app,
        "POST",
        &format!("/api/pipelines/{RUNNING}/stop"),
        None,
    )
    .await;
    assert_eq!(
        (status, kind),
        (StatusCode::OK, Some(RouteKind::Native)),
        "{body}"
    );
    assert_eq!(body, json!({ "stopped": true }));
    let st: String = sqlx::query_scalar("SELECT status::text FROM pipelines WHERE id = $1::uuid")
        .bind(RUNNING)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(st, "stopped");

    // A form-encoded body is an object of strings: it passes `t.Object`
    // where every field is a string, and reaches the template lookup.
    let (status, body, kind) = call(
        &app,
        "POST",
        "/api/pipelines",
        Some((FORM, "templateName=none&description=x")),
    )
    .await;
    assert_eq!(
        (status, kind),
        (StatusCode::BAD_REQUEST, Some(RouteKind::Native)),
        "{body}"
    );
    assert_eq!(body["error"], "Unknown pipeline template \"none\"");
    // Text that is not JSON by type or first character stays text (422);
    // JSON by its first character is JSON whatever the type.
    for (ty, raw) in [
        (
            "text/plain",
            " {\"templateName\":\"none\",\"description\":\"x\"}",
        ),
        (JSON, "{"),
        (JSON, ""),
    ] {
        let (status, body, kind) = call(&app, "POST", "/api/pipelines", Some((ty, raw))).await;
        assert_eq!(
            (status, kind),
            (StatusCode::UNPROCESSABLE_ENTITY, Some(RouteKind::Native)),
            "{ty} {raw:?}"
        );
        assert_eq!(body, json!({ "error": "Invalid request data" }));
    }
    let (status, body, _) = call(
        &app,
        "POST",
        "/api/pipelines",
        Some((
            "text/plain",
            "{\"templateName\":\"none\",\"description\":\"x\"}",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // `t.Optional(t.Object)` on resume: text is 422, a form value of the
    // wrong type is 422, the checkpoint refusal is answered here.
    let resume = format!("/api/pipelines/{PAUSED}/resume");
    for (ty, raw) in [("text/plain", "1"), (FORM, "fromSeq=1"), (JSON, "{")] {
        let (status, _, kind) = call(&app, "POST", &resume, Some((ty, raw))).await;
        assert_eq!(
            (status, kind),
            (StatusCode::UNPROCESSABLE_ENTITY, Some(RouteKind::Native)),
            "{ty} {raw}"
        );
    }
    let (status, body, _) = call(&app, "POST", &resume, Some((JSON, "{\"fromSeq\":999999}"))).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Checkpoint not found" })
        )
    );

    // A form-encoded checkpoint edit is a string field Node accepts.
    let seq: i64 = sqlx::query_scalar(
        "SELECT seq::bigint FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid",
    )
    .bind(PAUSED)
    .fetch_one(&pool)
    .await
    .unwrap();
    let (status, body, kind) = call(
        &app,
        "PATCH",
        &format!("/api/pipelines/{PAUSED}/checkpoints/{seq}"),
        Some((FORM, "previousOutput=edited+here")),
    )
    .await;
    assert_eq!(
        (status, kind),
        (StatusCode::OK, Some(RouteKind::Native)),
        "{body}"
    );
    let out: String = sqlx::query_scalar(
        "SELECT state->>'previousOutput' FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid",
    )
    .bind(PAUSED)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(out, "edited here");

    // A percent-escaped unreserved character is refused before routing.
    let (status, body, _) = call(&app, "POST", "/api/pipelines/%61/stop", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({ "error": "Bad request path", "code": "non_canonical_path" })
    );
}
