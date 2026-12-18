//! The dark `/gateway` listener takes its frame limit from the saved
//! `gateway.maxFrameBytes` row, as Node's listener does at start
//! (src/api/gateway-ws.ts): `auth_ok` tells it, a frame at the limit passes,
//! one byte over closes the socket with 1009 and an empty reason (Node `ws`
//! `maxPayload`). The limit is fixed at start (`resolve_gateway_limits`), so
//! a space note read over HTTP before any socket builds the live document
//! hub with it too, and an invalid limit refuses the start as Node's boot
//! checks do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, resolve_gateway_limits, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const USER: &str = "55555555-5555-4555-8555-555555555555";
const TOKEN: &str = "frame-limit-user";
/// Below the 262 144 default, so the default cannot pass the test.
const SAVED_LIMIT: usize = 245_760;
const ENV_LIMIT: usize = 253_952;
const BENCHMARK_ROUNDS: usize = 8;

async fn seed(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, true)")
        .bind(USER)
        .bind(TOKEN)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES ($1::uuid, 'default', 'Default', 'default', true, 'personal')")
        .bind(USER).execute(pool).await.unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": USER, "username": TOKEN, "isAdmin": true,
        "createdAt": iso(now), "lastActivityAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1))
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(TOKEN))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category)
         VALUES ('gateway.maxFrameBytes', $1, 'number', 'gateway')",
    )
    .bind(SAVED_LIMIT.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn next_text(ws: &mut Ws) -> Option<Value> {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("frame within 10 s")
        {
            Some(Ok(Message::Text(t))) => return Some(serde_json::from_str(&t).unwrap()),
            Some(Ok(Message::Close(f))) => {
                // Node's `ws` closes an oversized frame with 1009 and no reason.
                let f = f.expect("close frame");
                assert_eq!((u16::from(f.code), f.reason.as_str()), (1009, ""));
                return None;
            }
            Some(Ok(_)) => {}
            other => panic!("socket ended: {other:?}"),
        }
    }
}

async fn until(ws: &mut Ws, ty: &str) -> Value {
    loop {
        let frame = next_text(ws).await.expect("socket closed early");
        if frame["type"] == ty {
            return frame;
        }
    }
}

/// A ping frame of exactly `len` bytes, with fewer characters than bytes.
fn ping(len: usize) -> Message {
    let base = json!({"type": "ping", "pad": ""}).to_string();
    let padding = len - base.len();
    let mut pad = "é".repeat(padding / "é".len());
    if !padding.is_multiple_of("é".len()) {
        pad.push('x');
    }
    let frame = json!({"type": "ping", "pad": pad}).to_string();
    assert_eq!(frame.len(), len);
    Message::Text(frame.into())
}

async fn start_gateway(state: Arc<AppState>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let app = router(Arc::clone(&state));
    resolve_gateway_limits(&state).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (addr, server)
}

async fn authenticate(addr: SocketAddr) -> (Ws, Value) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    let auth = json!({"type": "auth", "method": "session_token",
        "credentials": {"token": TOKEN}, "clientType": "webchat"});
    ws.send(Message::Text(auth.to_string().into()))
        .await
        .unwrap();
    let ok = until(&mut ws, "auth_ok").await;
    (ws, ok)
}

#[tokio::test]
async fn gateway_enforces_the_saved_max_frame_bytes() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let env = Env::from([("GATEWAY_MAX_FRAME_BYTES".into(), ENV_LIMIT.to_string())]);
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), env))
        .with_dark_groups(vec!["gateway".to_owned()]);
    let (addr, server) = start_gateway(Arc::new(state)).await;
    let (mut ws, ok) = authenticate(addr).await;
    assert_eq!(ok["maxFrameBytes"], json!(SAVED_LIMIT), "{ok}");

    ws.send(ping(SAVED_LIMIT - 1)).await.unwrap();
    until(&mut ws, "pong").await;

    // Measure round trips at the limit. Wall-clock time is diagnostic.
    let at_limit = ping(SAVED_LIMIT);
    let started = Instant::now();
    for _ in 0..BENCHMARK_ROUNDS {
        ws.send(at_limit.clone()).await.unwrap();
        until(&mut ws, "pong").await;
    }
    eprintln!(
        "{BENCHMARK_ROUNDS} gateway ping/pong round trips at {SAVED_LIMIT} bytes in {:?}",
        started.elapsed()
    );

    // One byte over: closed with 1009, no pong.
    ws.send(ping(SAVED_LIMIT + 1)).await.unwrap();
    while let Some(frame) = next_text(&mut ws).await {
        assert_ne!(frame["type"], "pong", "oversized frame answered: {frame}");
    }

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    pool.close().await;
    drop(pg);
}

const SPACE: &str = "5bace000-0000-4000-8000-000000000001";
/// Valid with the saved 1 MiB limit, over half of the 262 144 fallback.
const BIG_LIMIT: usize = 1_048_576;
const NOTE_MAX: usize = 300_000;

async fn save(pool: &PgPool, key: &str, category: &str, value: usize) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, 'number', $3)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .bind(value.to_string())
    .bind(category)
    .execute(pool)
    .await
    .unwrap();
}

fn native_state(pool: &PgPool) -> Arc<AppState> {
    Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default()))
            .with_dark_groups(vec!["gateway".to_owned(), "notes".to_owned()]),
    )
}

#[tokio::test]
async fn saved_frame_limit_change_takes_effect_after_restart() {
    const UPDATED_LIMIT: usize = 229_376;
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let (addr, server) = start_gateway(native_state(&pool)).await;

    // Change the row before the first upgrade on this listener.
    save(&pool, "gateway.maxFrameBytes", "gateway", UPDATED_LIMIT).await;
    let (mut ws, ok) = authenticate(addr).await;
    assert_eq!(ok["maxFrameBytes"], json!(SAVED_LIMIT), "{ok}");
    ws.send(ping(SAVED_LIMIT)).await.unwrap();
    until(&mut ws, "pong").await;
    drop(ws);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let (addr, server) = start_gateway(native_state(&pool)).await;
    let (mut ws, ok) = authenticate(addr).await;
    assert_eq!(ok["maxFrameBytes"], json!(UPDATED_LIMIT), "{ok}");
    ws.send(ping(UPDATED_LIMIT)).await.unwrap();
    until(&mut ws, "pong").await;
    ws.send(ping(UPDATED_LIMIT + 1)).await.unwrap();
    while let Some(frame) = next_text(&mut ws).await {
        assert_ne!(frame["type"], "pong", "oversized frame answered: {frame}");
    }

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn space_note_read_before_any_socket_uses_the_saved_limit() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    save(&pool, "gateway.maxFrameBytes", "gateway", BIG_LIMIT).await;
    save(&pool, "spaces.noteMaxBytes", "spaces", NOTE_MAX).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{USER}', 'editor');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let (addr, server) = start_gateway(native_state(&pool)).await;

    // First request of the process: a space note route, which builds the
    // live document hub. With the fallback limit the hub refuses the note
    // size and the route fails with 500; with the saved one it answers.
    let missing = "0badc0de-0000-4000-8000-000000000001";
    let res = reqwest::Client::new()
        .get(format!("http://{addr}/api/notes/{missing}/revisions"))
        .bearer_auth(TOKEN)
        .header("x-octipus-workspace", SPACE)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 404, "{:?}", res.text().await);

    let (_ws, ok) = authenticate(addr).await;
    assert_eq!(ok["maxFrameBytes"], json!(BIG_LIMIT), "{ok}");

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn invalid_saved_limits_refuse_the_start() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    for (key, category, value, message) in [
        (
            "gateway.maxFrameBytes",
            "gateway",
            16_383,
            "gateway.maxFrameBytes (16383) must be an integer from 16384 to 67108864",
        ),
        (
            "gateway.maxFrameBytes",
            "gateway",
            67_108_865,
            "gateway.maxFrameBytes (67108865) must be an integer from 16384 to 67108864",
        ),
        (
            "spaces.noteMaxBytes",
            "spaces",
            122_881,
            "spaces.noteMaxBytes (122881) must be at most half of gateway.maxFrameBytes (245760)",
        ),
        // The note schema (1 KiB..=32 MiB) is checked before the half rule,
        // as zod parses the config before `assertDocLimits` runs.
        (
            "spaces.noteMaxBytes",
            "spaces",
            1_023,
            "spaces.noteMaxBytes (1023) must be an integer from 1024 to 33554432",
        ),
        (
            "spaces.noteMaxBytes",
            "spaces",
            33_554_433,
            "spaces.noteMaxBytes (33554433) must be an integer from 1024 to 33554432",
        ),
    ] {
        // Each start reads its own snapshot; the last row resets the cap.
        save(&pool, "gateway.maxFrameBytes", "gateway", SAVED_LIMIT).await;
        save(&pool, key, category, value).await;
        let state = native_state(&pool);
        let _app = router(Arc::clone(&state));
        let err = resolve_gateway_limits(&state).await.unwrap_err();
        assert!(err.starts_with(message), "{err}");
    }
    pool.close().await;
    drop(pg);
}

/// Node loads its config before the listener starts: with the database
/// configured but no settings snapshot, the native gateway does not start on
/// the environment's limit.
#[tokio::test]
async fn unavailable_settings_refuse_the_start() {
    let db = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(300))
        .connect_lazy("postgres://x@127.0.0.1:1/x")
        .unwrap();
    let state = native_state(&db);
    let _app = router(Arc::clone(&state));
    let err = resolve_gateway_limits(&state).await.unwrap_err();
    assert!(err.starts_with("Settings unavailable at start"), "{err}");
}
