//! R1 Part A, K3 (D14): the Companion requests that used to go to Node
//! (`companion::to_node`) are answered by Rust. The Node upstream is
//! `127.0.0.1:1`, so a hand-over would come back as a proxied 502. Answers
//! follow src/core/companion/service.ts (`saveSettings`), the repository's
//! supervisor session, and src/api/http/app.ts (`parseBody`, the
//! non-canonical path refusal, `VALIDATION` → 422).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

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
const CONFLICT: &str = "Choose an API or local text model with tools, or a CLI that runs with Octipus tools only (Antigravity, Copilot, Muse Code or Grok Build), for the supervisor. Project sessions use your topic routing.";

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
           VALUES ('{WS}', '{ALICE}', 'default', 'Default', 'a', true, 'personal');
         INSERT INTO model_config (name, provider, model_id, is_enabled, supports_tools) VALUES
           ('Ctrl', 'openai', 'gpt-ctrl', true, true),
           ('Thinker', 'openai', 'deepseek-reasoner', true, true),
           ('NoTools', 'openai', 'gpt-plain', true, false),
           ('Embedder', 'ollama', 'nomic-embed-text', true, true),
           ('ClaudeCli', 'cli', 'cli/claude', true, false);"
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn companion_settings_bodies_and_paths_stay_native() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    let app = router(Arc::new(state));
    let put = |settings: Value, rev: i64| {
        let body = json!({ "expectedRevision": rev, "settings": settings }).to_string();
        let app = app.clone();
        async move { call(&app, "PUT", "/api/companion/settings", Some((JSON, &body))).await }
    };

    let (status, body, kind) = call(
        &app,
        "PUT",
        "/api/companion/goals/11111111-1111-4111-8111-111111111112/authorization",
        Some((
            JSON,
            r#"{"expectedRevision":0,"profile":{"surprise":true}}"#,
        )),
    )
    .await;
    assert_eq!(
        (status, kind),
        (StatusCode::BAD_REQUEST, Some(RouteKind::Native))
    );
    assert_eq!(
        body,
        json!({
            "error": "Invalid Companion request",
            "details": [
                {"path": "repoPath", "message": "Invalid input: expected string, received undefined"},
                {"path": "", "message": "Unrecognized key: \"surprise\""}
            ]
        })
    );

    // `saveSettings`: enabling or naming a model needs a controller model.
    for settings in [
        json!({ "enabled": true }),
        json!({ "modelName": "missing" }),
        json!({ "enabled": true, "modelName": "Thinker" }),
        json!({ "modelName": "NoTools" }),
        json!({ "modelName": "Embedder" }),
        // A CLI with its own shell and file tools cannot be the supervisor.
        json!({ "modelName": "ClaudeCli" }),
    ] {
        let (status, body, kind) = put(settings.clone(), 0).await;
        assert_eq!(
            (status, kind),
            (StatusCode::CONFLICT, Some(RouteKind::Native)),
            "{settings}: {body}"
        );
        assert_eq!(
            body,
            json!({ "error": CONFLICT, "code": "conflict" }),
            "{settings}"
        );
    }
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0, "refused saves create nothing");

    // A provider model id resolves to its row name; the supervisor session
    // is created once, bound to the settings row.
    let (status, body, kind) = put(json!({ "enabled": true, "modelName": "gpt-ctrl" }), 0).await;
    assert_eq!(
        (status, kind),
        (StatusCode::OK, Some(RouteKind::Native)),
        "{body}"
    );
    assert_eq!(body["modelName"], "Ctrl");
    assert_eq!(body["enabled"], true);
    assert_eq!(body["revision"], 1);
    let sid = body["supervisorSessionId"].as_str().unwrap().to_owned();
    let settings_id = body["settingsId"].as_str().unwrap().to_owned();
    let (title, channel_type, channel_id, pinned, context): (String, String, String, bool, String) = sqlx::query_as(
        "SELECT title, channel_type::text, channel_id, pinned, context::text FROM sessions WHERE id = $1::uuid AND user_id = $2::uuid AND workspace_id = $3::uuid",
    )
    .bind(&sid)
    .bind(ALICE)
    .bind(WS)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (title.as_str(), channel_type.as_str(), channel_id, pinned),
        (
            "Companion project coordination",
            "webchat",
            format!("companion-controller:{settings_id}"),
            true
        )
    );
    assert_eq!(
        serde_json::from_str::<Value>(&context).unwrap(),
        json!({ "companionSupervisor": { "modelName": "Ctrl" } })
    );
    let (model, approved): (String, bool) = sqlx::query_as(
        "SELECT model_name, approved_at IS NOT NULL FROM companion_settings WHERE id = $1::uuid",
    )
    .bind(&settings_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((model.as_str(), approved), ("Ctrl", true));

    // A provider can disappear before the user turns off supervision.
    sqlx::query("DELETE FROM model_config WHERE name = 'Ctrl'")
        .execute(&pool)
        .await
        .unwrap();
    let (status, body, _) = put(json!({ "enabled": false, "modelName": "Ctrl" }), 0).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "Companion settings changed; refresh before saving"
    );
    let (status, body, _) = put(json!({ "enabled": false, "modelName": "Ctrl" }), 1).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["supervisorSessionId"], sid);
    assert_eq!(body["modelName"], "Ctrl");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["revision"], 2);
    for settings in [
        json!({ "enabled": true, "modelName": "Ctrl" }),
        json!({ "enabled": false, "modelName": "missing" }),
    ] {
        let (status, body, _) = put(settings, 2).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], CONFLICT);
    }
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sessions, 1);

    // Bodies as `parseBody` reads them: a `t.Object` body that is not an
    // object is the route schema's 422 …
    for (ty, raw) in [
        (JSON, "{"),
        ("text/plain", " {}"),
        (JSON, "[]"),
        ("application/x-www-form-urlencoded", "expectedRevision=2"),
    ] {
        let (status, body, kind) =
            call(&app, "PUT", "/api/companion/settings", Some((ty, raw))).await;
        assert_eq!(
            (status, kind),
            (StatusCode::UNPROCESSABLE_ENTITY, Some(RouteKind::Native)),
            "{ty} {raw}"
        );
        assert_eq!(body, json!({ "error": "Invalid request data" }));
    }
    // … while a `t.Unknown` body reaches the zod schema as text or
    // `undefined` (400 `Invalid Companion request`).
    for (ty, raw) in [
        (JSON, "{"),
        (JSON, ""),
        ("text/plain", "goal"),
        ("application/x-www-form-urlencoded", "title=x"),
    ] {
        let (status, body, kind) =
            call(&app, "POST", "/api/companion/goals", Some((ty, raw))).await;
        assert_eq!(
            (status, kind),
            (StatusCode::BAD_REQUEST, Some(RouteKind::Native)),
            "{ty} {raw}: {body}"
        );
        assert_eq!(body["error"], "Invalid Companion request", "{ty} {raw}");
        assert!(
            body["details"].is_array()
                || body["details"].is_object()
                || body["details"].is_string(),
            "{body}"
        );
    }
    let goals: i64 = sqlx::query_scalar("SELECT count(*) FROM companion_goals")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(goals, 0);

    // A percent-escaped unreserved character is refused before routing; a
    // reserved escape decodes into the id, which fails its pattern (422).
    let (status, body, _) = call(&app, "GET", "/api/companion/goals/%61", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        json!({ "error": "Bad request path", "code": "non_canonical_path" })
    );
    let (status, body, kind) = call(&app, "GET", "/api/companion/goals/a%2Fb", None).await;
    assert_eq!(
        (status, kind),
        (StatusCode::UNPROCESSABLE_ENTITY, Some(RouteKind::Native)),
        "{body}"
    );
}
