//! `/gateway` sign-in for a user without a default workspace creates it, as
//! Node's `resolveConnectionWorkspace` → `ensureDefaultWorkspace` does
//! (src/api/gateway-ws.ts, src/security/orgs.ts): slug `default`, name
//! `Default`, personal, files under `default` when no other workspace of the
//! user claims it, else under its id. Concurrent sign-ins create one row.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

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

const FRESH: &str = "66666666-6666-4666-8666-666666666666";
const CLAIMED: &str = "77777777-7777-4777-8777-777777777777";
const LEGACY: &str = "88888888-8888-4888-8888-888888888888";
const MOVED: &str = "99999999-9999-4999-8999-999999999999";
const THIEF: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const SIGN_INS: usize = 8;

async fn seed_user(pool: &PgPool, id: &str, token: &str) {
    sqlx::query("INSERT INTO users (id, username) VALUES ($1::uuid, $2)")
        .bind(id)
        .bind(token)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": id, "username": token, "isAdmin": false,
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

/// The first frame answering the auth: `auth_ok` or `auth_error`.
async fn sign_in(addr: SocketAddr, token: &str) -> Value {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/gateway"))
        .await
        .unwrap();
    let auth = json!({"type": "auth", "method": "session_token",
        "credentials": {"token": token}, "clientType": "webchat"});
    ws.send(Message::Text(auth.to_string().into()))
        .await
        .unwrap();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("frame within 10 s");
        if let Some(Ok(Message::Text(t))) = msg {
            let frame: Value = serde_json::from_str(&t).unwrap();
            if frame["type"] == "auth_ok" || frame["type"] == "auth_error" {
                return frame;
            }
        } else {
            panic!("socket ended before auth answer: {msg:?}");
        }
    }
}

type Row = (String, String, String, bool, String);

async fn workspaces(pool: &PgPool, user: &str) -> Vec<Row> {
    sqlx::query_as(
        "SELECT id::text, slug, name, is_default, files_dir FROM workspaces
         WHERE user_id = $1::uuid AND kind = 'personal' ORDER BY created_at",
    )
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn gateway_sign_in_creates_the_missing_default_workspace() {
    let (pg, _, pool) = common::start_pg().await;
    seed_user(&pool, FRESH, "no-default-user").await;
    seed_user(&pool, CLAIMED, "claimed-dir-user").await;
    seed_user(&pool, LEGACY, "legacy-default-user").await;
    let legacy_id: String = sqlx::query_scalar(
        "INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
         VALUES ($1::uuid, 'default', 'Legacy', 'legacy-files', false, 'personal')
         RETURNING id::text",
    )
    .bind(LEGACY)
    .fetch_one(&pool)
    .await
    .unwrap();
    // Another workspace already holds the `default` files dir: the new
    // default keeps its files under its id.
    sqlx::query(
        "INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
         VALUES ($1::uuid, 'work', 'Work', 'default', false, 'personal')",
    )
    .bind(CLAIMED)
    .execute(&pool)
    .await
    .unwrap();

    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default()))
            .with_dark_groups(vec!["gateway".to_owned()]),
    );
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

    let rejected = sign_in(addr, "missing-session").await;
    assert_eq!(rejected["type"], "auth_error", "{rejected}");
    assert!(workspaces(&pool, FRESH).await.is_empty());

    // Concurrent first sign-ins all succeed and leave one default.
    let started = Instant::now();
    let answers =
        futures_util::future::join_all((0..SIGN_INS).map(|_| sign_in(addr, "no-default-user")))
            .await;
    eprintln!(
        "{SIGN_INS} concurrent first sign-ins took {:?}",
        started.elapsed()
    );
    for a in &answers {
        assert_eq!(a["type"], "auth_ok", "{a}");
        assert_eq!(a["userId"], FRESH, "{a}");
    }
    let rows = workspaces(&pool, FRESH).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (_, slug, name, is_default, files_dir) = &rows[0];
    assert_eq!(
        (
            slug.as_str(),
            name.as_str(),
            *is_default,
            files_dir.as_str()
        ),
        ("default", "Default", true, "default")
    );
    // A later sign-in reuses it.
    assert_eq!(sign_in(addr, "no-default-user").await["type"], "auth_ok");
    assert_eq!(workspaces(&pool, FRESH).await, rows);

    assert_eq!(sign_in(addr, "claimed-dir-user").await["type"], "auth_ok");
    let rows = workspaces(&pool, CLAIMED).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    let (id, slug, name, is_default, files_dir) = &rows[1];
    assert_eq!(
        (
            slug.as_str(),
            name.as_str(),
            *is_default,
            files_dir.as_str()
        ),
        ("default", "Default", true, id.as_str())
    );

    let promoted = sign_in(addr, "legacy-default-user").await;
    assert_eq!(promoted["type"], "auth_ok", "{promoted}");
    assert_eq!(
        workspaces(&pool, LEGACY).await,
        vec![(
            legacy_id,
            "default".to_owned(),
            "Legacy".to_owned(),
            true,
            "legacy-files".to_owned(),
        )]
    );

    ownership_change_during_promotion(&pool, addr).await;

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    pool.close().await;
    drop(pg);
}

/// The user's `default`-slug workspace changes owner while sign-in is about
/// to promote it: the promotion must not take the other user's row, and the
/// sign-in creates a fresh default instead. The test holds the re-owning
/// update open until sign-in's promotion waits on its row lock.
async fn ownership_change_during_promotion(pool: &PgPool, addr: SocketAddr) {
    seed_user(pool, MOVED, "moved-default-user").await;
    seed_user(pool, THIEF, "thief-user").await;
    let moved_id: String = sqlx::query_scalar(
        "INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind)
         VALUES ($1::uuid, 'default', 'Moved', 'moved-files', false, 'personal')
         RETURNING id::text",
    )
    .bind(MOVED)
    .fetch_one(pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("UPDATE workspaces SET user_id = $1::uuid WHERE id = $2::uuid")
        .bind(THIEF)
        .bind(&moved_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let signing_in = tokio::spawn(sign_in(addr, "moved-default-user"));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND query LIKE 'UPDATE workspaces SET is_default%'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "promotion never waited on the row lock"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tx.commit().await.unwrap();

    let answer = signing_in.await.unwrap();
    assert_eq!(answer["type"], "auth_ok", "{answer}");
    assert_eq!(answer["userId"], MOVED, "{answer}");
    assert_eq!(
        workspaces(pool, THIEF).await,
        vec![(
            moved_id,
            "default".to_owned(),
            "Moved".to_owned(),
            false,
            "moved-files".to_owned(),
        )]
    );
    let rows = workspaces(pool, MOVED).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let (_, slug, name, is_default, files_dir) = &rows[0];
    assert_eq!(
        (
            slug.as_str(),
            name.as_str(),
            *is_default,
            files_dir.as_str()
        ),
        ("default", "Default", true, "default")
    );
}
