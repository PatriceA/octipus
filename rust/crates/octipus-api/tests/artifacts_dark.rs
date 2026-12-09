//! The dark `artifacts` route group (3j-3b-6) against a throwaway Postgres
//! migrated with the repository's SQL migrations: the store's visibility
//! (`private` for the creator, a space viewer reads but cannot write), the
//! version chain and Node's refresh errors. Byte parity with Node is the
//! conformance scenario `artifacts-recording` (docs/handoffs/e261bee9.md).
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! on drop.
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
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";

fn app(pool: &PgPool, groups: &[&str]) -> Router {
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_dark_groups(groups.iter().map(|g| (*g).to_owned()).collect())
        .with_native(Native::new(pool.clone(), Env::default()));
    router(Arc::new(state))
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    space: bool,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    if space {
        req = req.header("x-octipus-workspace", SPACE);
    }
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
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

#[tokio::test]
#[allow(clippy::too_many_lines)] // One database: create, read, write refusals, versions, refresh.
async fn dark_artifacts_follow_node_store_rules() {
    let (_pg, _url, pool) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS_A}', '{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS_B}', '{BOB}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{ALICE}', 'owner'), ('{SPACE}', '{BOB}', 'viewer');
         INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '[\"artifacts\"]', 'json', 'modules');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "alice", ALICE).await;
    session(&pool, "bob", BOB).await;
    let app = app(&pool, &["artifacts"]);
    let a = "/api/artifacts";

    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "Bad Slug", "title": "x", "type": "html" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, _) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "x", "title": "x", "type": "chart" })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (st, body) = call(&app, "POST", a, "alice", false, Some(json!({
        "slug": "board", "title": "Board", "type": "dashboard", "htmlTemplate": "<h1>{{title}}</h1>",
    }))).await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let board = body["artifact"]["id"].as_str().unwrap().to_owned();
    assert!(body["artifact"]["currentVersionId"].is_string());
    // Node's quirk, kept for parity: a slug clash is a 500 `create failed`.
    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "board", "title": "x", "type": "html" })),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "create failed" })
        )
    );
    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        false,
        Some(json!({ "slug": "mine", "title": "Mine", "type": "html", "visibility": "private" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let mine = body["artifact"]["id"].as_str().unwrap().to_owned();

    let (st, body) = call(&app, "GET", a, "alice", false, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(
        body["artifacts"][0]["appUrl"],
        json!(format!("/artifacts/view?id={mine}"))
    );
    assert_eq!(
        body["artifacts"][1]["embedUrl"],
        json!("/__artifacts__/a/board/embed")
    );
    // Another workspace sees nothing; an unknown or malformed id is a 404.
    let (_, body) = call(&app, "GET", a, "bob", false, None).await;
    assert_eq!(body["artifacts"], json!([]));
    for id in [board.as_str(), "not-a-uuid"] {
        let (st, body) = call(&app, "GET", &format!("{a}/{id}"), "bob", false, None).await;
        assert_eq!(
            (st, body),
            (StatusCode::NOT_FOUND, json!({ "error": "not found" }))
        );
    }

    // Versions: an edit adds one, a restore another.
    let (st, body) = call(
        &app,
        "PUT",
        &format!("{a}/{board}"),
        "alice",
        false,
        Some(json!({ "allowedEmbedOrigins": ["ftp://x"] })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, _) = call(
        &app,
        "PUT",
        &format!("{a}/{board}"),
        "alice",
        false,
        Some(json!({ "css": "h1{}" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (_, body) = call(
        &app,
        "GET",
        &format!("{a}/{board}/versions"),
        "alice",
        false,
        None,
    )
    .await;
    let versions = body["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0]["htmlTemplate"], versions[1]["htmlTemplate"]);
    let first = versions[1]["id"].as_str().unwrap();
    let (st, body) = call(
        &app,
        "POST",
        &format!("{a}/{board}/versions/{first}/restore"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["artifact"]["currentVersionId"], body["versionId"]);

    // Refresh: a source without a URL fails inside the request, as in Node.
    let (st, _) = call(
        &app,
        "POST",
        &format!("{a}/{board}/data-sources"),
        "alice",
        false,
        Some(json!({ "name": "feed", "kind": "rss" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let (_, body) = call(
        &app,
        "POST",
        &format!("{a}/{board}/refresh"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(
        body,
        json!({ "refreshed": 1, "results": [{ "ok": false, "error": "rss source: missing config.url" }] })
    );
    let (_, body) = call(
        &app,
        "GET",
        &format!("{a}/{board}/data/feed"),
        "alice",
        false,
        None,
    )
    .await;
    assert_eq!(body, json!({ "payload": null, "capturedAt": null }));

    // A space: the owner writes, a viewer reads and is refused writes;
    // personal-agent sources and agent refresh are refused in a space.
    let (st, body) = call(
        &app,
        "POST",
        a,
        "alice",
        true,
        Some(json!({ "slug": "team-board", "title": "Team", "type": "html" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let team = body["artifact"]["id"].as_str().unwrap().to_owned();
    let (st, _) = call(&app, "GET", &format!("{a}/{team}"), "bob", true, None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, body) = call(&app, "DELETE", &format!("{a}/{team}"), "bob", true, None).await;
    assert_eq!(
        (st, body),
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "Your role (viewer) cannot write in this space", "code": "forbidden_role" })
        )
    );
    let (st, body) = call(
        &app,
        "POST",
        &format!("{a}/{team}/data-sources"),
        "alice",
        true,
        Some(json!({ "name": "t", "kind": "tool" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, body) = call(
        &app,
        "PUT",
        &format!("{a}/{team}/agent-refresh"),
        "alice",
        true,
        Some(json!({ "instruction": "x" })),
    )
    .await;
    assert_eq!(
        (st, body["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("refresh_unavailable"))
    );

    // Agent refresh: the instruction first, then the interval queues a run.
    let ar = format!("{a}/{board}/agent-refresh");
    let (st, body) = call(
        &app,
        "PUT",
        &ar,
        "alice",
        false,
        Some(json!({ "intervalMinutes": 60 })),
    )
    .await;
    assert_eq!(
        (st, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "error": "set a refresh instruction first" })
        )
    );
    let (st, body) = call(
        &app,
        "PUT",
        &ar,
        "alice",
        false,
        Some(json!({ "instruction": "  Refresh  ", "intervalMinutes": 120 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body["refresh"]["instruction"].clone(),
            body["refresh"]["intervalMinutes"].clone()
        ),
        (json!("Refresh"), json!(120))
    );
    let queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM kv_queue WHERE payload LIKE '%artifact:agent-refresh%'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(queued, 1);
    let (st, body) = call(&app, "GET", &ar, "bob", false, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");

    // Not dark: the group stays with Node (the unreachable upstream).
    let node = app_not_dark(&pool);
    let (st, _) = call(&node, "GET", a, "alice", false, None).await;
    assert_ne!(st, StatusCode::OK);
}

fn app_not_dark(pool: &PgPool) -> Router {
    app(pool, &[])
}
