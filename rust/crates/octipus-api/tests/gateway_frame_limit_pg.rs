//! The dark `/gateway` listener takes its frame limit from the saved
//! `gateway.maxFrameBytes` row, as Node's listener does at start
//! (src/api/gateway-ws.ts): `auth_ok` tells it, a frame at the limit passes,
//! one byte over closes the socket with 1009 (Bun's `maxPayload`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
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
                assert_eq!(f.map(|f| u16::from(f.code)), Some(1009));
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

#[tokio::test]
async fn gateway_enforces_the_saved_max_frame_bytes() {
    let (pg, _, pool) = common::start_pg().await;
    seed(&pool).await;
    let env = Env::from([("GATEWAY_MAX_FRAME_BYTES".into(), ENV_LIMIT.to_string())]);
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), env))
        .with_dark_groups(vec!["gateway".to_owned()]);
    let app = router(Arc::new(state));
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

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    let auth = json!({"type": "auth", "method": "session_token",
        "credentials": {"token": TOKEN}, "clientType": "webchat"});
    ws.send(Message::Text(auth.to_string().into()))
        .await
        .unwrap();
    let ok = until(&mut ws, "auth_ok").await;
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
