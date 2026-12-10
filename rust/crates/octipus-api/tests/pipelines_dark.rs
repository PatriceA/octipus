//! The dark `pipelines` route group (3j-3b-6b) against a throwaway Postgres
//! migrated with the repository's SQL migrations: plan edits mirrored into
//! the session's work plan, lane overrides in the run log, a stop's
//! interruption record, and the requests that stay with Node's walker. Byte
//! parity with Node is the conformance scenario `artifacts-recording`
//! (docs/handoffs/21e44c50.md). Needs Docker; the container carries
//! `octipus-rust-test=1` and is removed on drop.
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

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS_A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const WS_B: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SESSION: &str = "bbbbbbbb-0000-4000-8000-00000000000a";
const PAUSED: &str = "cccccccc-0000-4000-8000-000000000001";
const RUNNING: &str = "cccccccc-0000-4000-8000-000000000002";

fn app(pool: &PgPool) -> Router {
    // The upstream is closed: a request handed to Node answers 502.
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(vec!["pipelines".into()])
        .with_native(Native::new(pool.clone(), Env::default()));
    router(Arc::new(state))
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = match body {
        Some(b) => {
            let text = b.to_string();
            req = req
                .header("content-type", "application/json")
                .header("content-length", text.len());
            Body::from(text)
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

async fn session(pool: &PgPool, token: &str, user: &str) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(token))
    .bind(value.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
           VALUES ('{SESSION}', '{ALICE}', '{WS_A}', 'api', 'api');
         INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, description, status, current_node_key)
           VALUES ('{PAUSED}', 'root', '{SESSION}', '{ALICE}', '{WS_A}', 'Paused run', 'general', 'Seeded', 'paused', 'n2'),
                  ('{RUNNING}', 'root', '{SESSION}', '{ALICE}', '{WS_A}', 'Live run', 'general', NULL, 'running', NULL);
         INSERT INTO pipeline_checkpoints (pipeline_id, node_key, state)
           VALUES ('{PAUSED}', 'n1', '{{\"previousOutput\":\"first\",\"visits\":{{\"n1\":1}}}}');"
    )))
    .execute(pool)
    .await
    .unwrap();
    session(pool, "alice", ALICE).await;
    session(pool, "bob", BOB).await;
}

async fn work_plan_revision(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE((metadata->'workPlan'->>'revision')::bigint, 0) FROM sessions WHERE id = $1::uuid",
    )
    .bind(SESSION)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: plan edits, lanes, checkpoints, stop, hand-over.
async fn dark_pipelines_mirror_effects_and_leave_walks_to_node() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let p = format!("/api/pipelines/{PAUSED}");

    // Plan items: added with trimmed acceptance, mirrored into the work plan.
    let (st, body) = call(
        &app,
        "POST",
        &format!("{p}/plan"),
        "alice",
        Some(json!({ "items": [{ "title": "One", "acceptance": ["  ok  ", ""] }, { "title": "Two" }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let added = body["added"].as_array().unwrap();
    assert_eq!(added[0]["acceptance"], json!(["ok"]));
    assert_eq!(added[1]["ordinal"], json!(1));
    let (one, two) = (
        added[0]["id"].as_str().unwrap().to_owned(),
        added[1]["id"].as_str().unwrap().to_owned(),
    );
    assert_eq!(work_plan_revision(&pool).await, 1);

    // Bob does not see Alice's run.
    let (st, body) = call(&app, "GET", &p, "bob", None).await;
    assert_eq!(
        (st, body),
        (StatusCode::OK, json!({ "error": "Pipeline not found" }))
    );

    // Lane override: normalized touches, recorded in the run log.
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{p}/plan/{two}"),
        "alice",
        Some(json!({ "touches": ["src/a/**", " src/a/** "], "dependsOn": [one], "parallel": "serial" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["item"]["touches"], json!(["src/a/**"]));
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{p}/plan/{one}"),
        "alice",
        Some(json!({ "dependsOn": [two] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .starts_with("dependsOn cycle:"),
        "{body}"
    );
    let lane: Value = sqlx::query_scalar::<_, String>(
        "SELECT payload::text FROM run_events WHERE subject = 'plan_item' AND run_id = $1::uuid",
    )
    .bind(SESSION)
    .fetch_one(&pool)
    .await
    .map(|t| serde_json::from_str(&t).unwrap())
    .unwrap();
    assert_eq!(lane["decision"], "user_override");
    assert_eq!(lane["parallel"], "serial");
    // Every successful plan write revises the mirrored plan, as in Node.
    assert_eq!(work_plan_revision(&pool).await, 2);

    // A running pipeline's state is not editable; a paused one's is.
    let (st, _) = call(
        &app,
        "PATCH",
        &format!("/api/pipelines/{RUNNING}/checkpoints/1"),
        "alice",
        Some(json!({ "previousOutput": "x" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (_, cps) = call(&app, "GET", &format!("{p}/checkpoints"), "alice", None).await;
    let seq = cps["checkpoints"][0]["seq"].as_i64().unwrap();
    let (st, body) = call(
        &app,
        "PATCH",
        &format!("{p}/checkpoints/{seq}"),
        "alice",
        Some(json!({ "previousOutput": "edited" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["checkpoint"]["state"],
        json!({ "previousOutput": "edited", "visits": { "n1": 1 } })
    );

    // Pause of a paused run is a no-op; stop records the interruption and
    // revises the work plan (the run's status is part of the projection).
    let (_, body) = call(&app, "POST", &format!("{p}/pause"), "alice", None).await;
    assert_eq!(body["pausing"], json!(false));
    let (st, body) = call(&app, "POST", &format!("{p}/stop"), "alice", None).await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "stopped": true })));
    let (_, body) = call(&app, "GET", &p, "alice", None).await;
    let pipeline = &body["pipeline"];
    assert_eq!(pipeline["status"], "stopped");
    assert_eq!(
        pipeline["metadata"]["interruption"]["event"],
        "http_pipeline_stop"
    );
    assert_eq!(
        pipeline["metadata"]["interruption"]["checkpoint"]["nodeKey"],
        "n2"
    );
    assert_eq!(body["budget"]["pool"], json!(10_000_000));
    assert_eq!(work_plan_revision(&pool).await, 3);

    // Walks stay Node's: a live run's stop and a resume that would start are
    // handed to the (closed) upstream.
    let (st, _) = call(
        &app,
        "POST",
        &format!("/api/pipelines/{RUNNING}/stop"),
        "alice",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    let (st, _) = call(
        &app,
        "POST",
        &format!("{p}/resume"),
        "alice",
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    // Refusals before that point are answered here.
    let (st, body) = call(
        &app,
        "POST",
        &format!("{p}/resume"),
        "alice",
        Some(json!({ "fromSeq": 999_999 })),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "Checkpoint not found" })
        )
    );
    let (st, body) = call(
        &app,
        "POST",
        "/api/pipelines",
        "alice",
        Some(json!({ "templateName": "none", "description": "x" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "Unknown pipeline template \"none\"");

    // A recipe update without a description keeps the stored one (Drizzle skips undefined).
    let (st, t) = call(
        &app,
        "POST",
        "/api/pipelines/templates",
        "alice",
        Some(json!({ "name": "R", "description": "kept", "steps": [{ "name": "S", "topic": "general" }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{t}");
    let (st, body) = call(
        &app,
        "PUT",
        &format!(
            "/api/pipelines/templates/{}",
            t["id"].as_str().unwrap_or_default()
        ),
        "alice",
        Some(json!({ "name": "R2", "steps": [{ "name": "S2", "topic": "research" }] })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["name"], &body["description"]),
        (&json!("R2"), &json!("kept"))
    );
}
