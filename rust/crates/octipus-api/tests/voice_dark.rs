//! Dark voice HTTP boundaries on an isolated, migrated `PostgreSQL` database.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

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

const USER: &str = "11111111-1111-4111-8111-111111111111";

fn app(pool: &PgPool, dark: bool) -> Router {
    let groups = if dark {
        vec!["voice".to_owned()]
    } else {
        vec![]
    };
    router(Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_dark_groups(groups)
            .with_native(Native::new(pool.clone(), Env::default())),
    ))
}

async fn seed(pool: &PgPool, admin: bool) {
    sqlx::query(r#"INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', '["voice"]', 'json', 'modules')"#)
        .execute(pool).await.unwrap();
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, 'voice-qa', $2)")
        .bind(USER)
        .bind(admin)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES ('aaaaaaaa-0000-4000-8000-000000000001', $1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(USER).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": USER, "username": "voice-qa", "isAdmin": admin,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("voice-qa"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: bool,
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if token {
        req = req.header("authorization", "Bearer voice-qa");
    }
    let mut req = req.body(Body::from(body.to_string())).unwrap();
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
async fn voice_is_dark_by_default_and_authenticated_when_enabled() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, true).await;
    let off = app(&pool, false);
    assert_eq!(
        call(&off, "GET", "/api/voice/calls", true, json!(null))
            .await
            .0,
        StatusCode::BAD_GATEWAY
    );
    let on = app(&pool, true);
    assert_eq!(
        call(&on, "GET", "/api/voice/calls", false, json!(null))
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let started = Instant::now();
    for _ in 0..20 {
        let (status, body) = call(&on, "GET", "/api/voice/calls", true, json!(null)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"calls": []}));
    }
    eprintln!(
        "benchmark: 20 authenticated voice call-list requests: {:?} (observational)",
        started.elapsed()
    );
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn voice_schema_boundaries_precede_admin_denial_and_do_not_write_models() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, false).await;
    let app = app(&pool, true);
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM model_config")
        .fetch_one(&pool)
        .await
        .unwrap();
    let valid =
        json!({"direction": "tts", "endpoint": "http://127.0.0.1:9", "modelId": "test-engine"});
    for speech in [
        json!({}),
        json!({"sampleRate": 8000, "realtime": {"protocol": "off", "sampleRate": 48000}}),
        json!({"sampleRate": 96000, "voice": "😀".repeat(100)}),
        json!({"voices": vec!["v"; 500], "formats": ["mp3", "wav", "opus", "ogg", "pcm", "flac"]}),
        json!({"voice": null, "realtime": null, "speed": null}),
    ] {
        let mut body = valid.clone();
        body["speech"] = speech;
        let (status, answer) = call(&app, "POST", "/api/voice/engines/server", true, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    }
    for speech in [
        json!(null),
        json!([]),
        json!({"sampleRate": 7999}),
        json!({"sampleRate": 96001}),
        json!({"sampleRate": "8000"}),
        json!({"voice": "😀".repeat(101)}),
        json!({"voices": vec!["v"; 501]}),
        json!({"voices": [42]}),
        json!({"formats": ["aac"]}),
        json!({"formats": vec!["wav"; 7]}),
        json!({"realtime": {}}),
        json!({"realtime": {"protocol": "off", "sampleRate": 48001}}),
        json!({"realtime": {"protocol": "off", "url": null}}),
        json!({"computeType": "a".repeat(41)}),
        json!({"cloning": 1}),
    ] {
        let mut body = valid.clone();
        body["speech"] = speech;
        let (status, answer) = call(&app, "POST", "/api/voice/engines/server", true, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
    }
    for body in [
        json!({}),
        json!([]),
        json!({"engine": "unknown"}),
        json!({"engine": "whisper", "makePrimary": "true"}),
    ] {
        assert_eq!(
            call(&app, "POST", "/api/voice/engines/install", true, body)
                .await
                .0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/voice/engines/install",
            true,
            json!({"engine": "whisper"})
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM model_config")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, after);
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn voice_bodies_above_axum_default_reach_the_handler() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, false).await;
    let app = app(&pool, true);
    // 3 MiB of base64 audio: axum's 2 MiB default answered 413, Bun takes up to 128 MiB.
    let audio = "A".repeat(3 * 1024 * 1024);
    for (method, path, body) in [
        (
            "POST",
            "/api/voice/transcribe",
            json!({"audio": audio, "format": "wav", "model": "admin-only-engine"}),
        ),
        (
            "PUT",
            "/api/voice/profiles/Big",
            json!({"clip": {"data": audio, "mimeType": "audio/wav"}}),
        ),
    ] {
        let (status, answer) = call(&app, method, path, true, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {answer}");
        assert!(answer["error"].is_string(), "{path}: {answer}");
    }
    pool.close().await;
    drop(pg);
}

/// No Content-Length: exercise the streamed-body limit, including its inclusive edge.
#[tokio::test]
async fn voice_streamed_bodies_enforce_the_exact_node_limit() {
    const LIMIT: usize = 128 * 1024 * 1024;
    const CHUNK: &[u8] = &[b'!'; 64 * 1024];
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, true).await;
    let app = app(&pool, true);
    for (method, path, at_limit, over_limit) in [
        (
            "POST",
            "/api/voice/transcribe",
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "PUT",
            "/api/voice/profiles/Big",
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "POST",
            "/api/voice/webhook/disabled",
            StatusCode::OK,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "POST",
            "/api/voice/webhook/disabled/status",
            StatusCode::OK,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        for (extra, expected) in [(0, at_limit), (1, over_limit)] {
            let chunks = (0..LIMIT / CHUNK.len())
                .map(|_| Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK)))
                .chain((0..extra).map(|_| Ok(axum::body::Bytes::from_static(b"!"))));
            let mut req = Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .header("authorization", "Bearer voice-qa")
                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
            let res = app.clone().oneshot(req).await.unwrap();
            // JSON extractors and the webhook's raw reader both accept the
            // inclusive edge, then reject one extra byte through their own errors.
            assert_eq!(res.status(), expected, "{path}, extra bytes: {extra}");
        }
    }
    pool.close().await;
    drop(pg);
}
