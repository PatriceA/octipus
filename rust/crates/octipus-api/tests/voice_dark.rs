//! Dark voice HTTP boundaries on an isolated, migrated `PostgreSQL` database.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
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

/// Differential: every body size Node's HTTP layer handed to its route in
/// `voice_body_limit_fixture.json` (recorded by `voice_body_limit_record.ts`)
/// reaches the Rust voice handler too. Sizes at or above V8's string ceiling
/// are left to the recording: half a GiB per request is too much for nextest.
#[tokio::test]
async fn voice_bodies_node_accepts_reach_the_handler() {
    let fixture: Value =
        serde_json::from_str(include_str!("voice_body_limit_fixture.json")).unwrap();
    let ceiling = fixture["maxStringLength"].as_u64().unwrap();
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool, false).await;
    let app = app(&pool, true);
    let mut checked = 0;
    for case in fixture["cases"].as_array().unwrap() {
        let bytes = case["bytes"].as_u64().unwrap();
        if bytes >= ceiling {
            continue;
        }
        assert_eq!(case["status"], 200, "Node refused {case}");
        let size = usize::try_from(bytes).unwrap();
        // Each answer comes from the handler, not a size refusal (413):
        // transcribe passes validation and stops at the member's admin denial,
        // the profile clip exceeds Node's own `maxLength: 14_000_000` (422),
        // the raw webhooks answer for the disabled provider.
        let targets: &[(&str, &str, &str, &str, StatusCode)] = if case["route"] == "/json" {
            &[
                (
                    "POST",
                    "/api/voice/transcribe",
                    r#"{"format":"wav","model":"admin-only-engine","audio":""#,
                    r#""}"#,
                    StatusCode::FORBIDDEN,
                ),
                (
                    "PUT",
                    "/api/voice/profiles/Big",
                    r#"{"clip":{"mimeType":"audio/wav","data":""#,
                    r#""}}"#,
                    StatusCode::UNPROCESSABLE_ENTITY,
                ),
            ]
        } else {
            &[
                (
                    "POST",
                    "/api/voice/webhook/disabled",
                    "",
                    "",
                    StatusCode::OK,
                ),
                (
                    "POST",
                    "/api/voice/webhook/disabled/status",
                    "",
                    "",
                    StatusCode::OK,
                ),
            ]
        };
        for &(method, path, head, tail, expected) in targets {
            let mut body = vec![b'A'; size];
            body[..head.len()].copy_from_slice(head.as_bytes());
            body[size - tail.len()..].copy_from_slice(tail.as_bytes());
            let bytes = Bytes::from(body);
            for streamed in [false, true] {
                // Exercise both a known-size body and an unknown-size stream.
                // The latter must enforce limits across chunks, even without
                // Content-Length or an exact body size hint.
                let body = if streamed {
                    Body::from_stream(futures_util::stream::unfold(
                        bytes.clone(),
                        |mut remaining| async move {
                            if remaining.is_empty() {
                                None
                            } else {
                                let len = remaining.len().min(64 * 1024);
                                Some((Ok::<_, std::io::Error>(remaining.split_to(len)), remaining))
                            }
                        },
                    ))
                } else {
                    Body::from(bytes.clone())
                };
                let mut req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer voice-qa")
                    .body(body)
                    .unwrap();
                req.extensions_mut()
                    .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
                let res = app.clone().oneshot(req).await.unwrap();
                assert_eq!(
                    res.status(),
                    expected,
                    "{path}, {size} bytes, streamed={streamed}"
                );
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 8, "fixture lost its below-ceiling cases");
    pool.close().await;
    drop(pg);
}
