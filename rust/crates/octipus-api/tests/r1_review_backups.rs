//! R1 review B1 and M1 (backup half). Node's `dumpDatabase` dumps the
//! database the app runs on (`storageMode()` + `getConfig().database.url`,
//! src/core/backup/service.ts:142), and the cron tick starts the daily backup
//! once per slot (`maybeRunScheduledBackup`, src/core/cron-runner.ts:689).
//! Two databases with distinct rows: `DATABASE_URL` names the wrong one, the
//! application DSN boot resolved names the right one.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header};
use chrono::Timelike;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::{Env, Secret};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "5d1f0e1a-3c43-4f7e-9d1b-1c4f6b2a9e01";
const TOKEN: &str = "r1-backup-admin";

async fn seed_admin(pool: &PgPool) {
    sqlx::query("INSERT INTO users (id, username, is_admin) VALUES ($1::uuid, $2, true)")
        .bind(ADMIN)
        .bind(TOKEN)
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let session = json!({
        "userId": ADMIN, "username": TOKEN, "isAdmin": true,
        "createdAt": now.to_rfc3339(), "lastActivityAt": now.to_rfc3339(),
        "expiresAt": (now + chrono::Duration::hours(1)).to_rfc3339()
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key(TOKEN))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn setting(pool: &PgPool, key: &str, value: &str, kind: &str) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, 'backup')",
    )
    .bind(key)
    .bind(value)
    .bind(kind)
    .execute(pool)
    .await
    .unwrap();
}

async fn call(app: &Router, method: Method, path: &str) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))));
    let reply = app.clone().oneshot(request).await.unwrap();
    let status = reply.status();
    let bytes = to_bytes(reply.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `last-run.json` once its `reason` is `reason`.
async fn last_run(root: &Path, reason: &str) -> Value {
    let deadline = Instant::now() + Duration::from_mins(3);
    loop {
        if let Some(v) = std::fs::read_to_string(root.join("last-run.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| v["reason"] == reason)
        {
            return v;
        }
        assert!(Instant::now() < deadline, "no {reason} backup finished");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The rows of a custom-format dump, as SQL text.
fn dumped(root: &Path, id: &str) -> String {
    let out = std::process::Command::new("pg_restore")
        .args(["--data-only", "-f", "-"])
        .arg(root.join(id).join("database.dump"))
        .output()
        .expect("pg_restore runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
async fn embedded_backup_dumps_the_resolved_database_and_runs_once_per_slot() {
    let (_pg, url, pool) = common::start_pg().await;
    sqlx::query("CREATE DATABASE other")
        .execute(&pool)
        .await
        .unwrap();
    let other_url = url.replace("/octipus", "/other");
    let other = PgPool::connect(&other_url).await.unwrap();
    sqlx::raw_sql(
        "CREATE TABLE r1_marker (v text); INSERT INTO r1_marker VALUES ('OTHER-DATABASE-ROW')",
    )
    .execute(&other)
    .await
    .unwrap();
    other.close().await;
    sqlx::raw_sql("CREATE TABLE r1_marker (v text); INSERT INTO r1_marker VALUES ('APPLICATION-DATABASE-ROW')")
        .execute(&pool)
        .await
        .unwrap();
    seed_admin(&pool).await;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("backups");
    setting(&pool, "backup.path", root.to_str().unwrap(), "string").await;
    setting(&pool, "backup.includeFiles", "false", "boolean").await;
    setting(&pool, "backup.enabled", "true", "boolean").await;
    // This hour's slot has begun, so the first tick owes a backup.
    let hour = chrono::Local::now().hour().to_string();
    setting(&pool, "backup.hour", &hour, "number").await;

    let env: Env = [
        ("STORAGE_MODE", "embedded"),
        ("DATABASE_URL", other_url.as_str()),
        ("MASTER_KEY", "test-only-master-key-0123456789abcdef"),
        ("HOME", home.path().to_str().unwrap()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    // What `octipus serve` hands over after it resolved the database.
    octipus_api::cron::set_application_dsn(Secret::new(url.clone()));
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    );
    let app = router(Arc::clone(&state));

    // B1: the manual backup dumps the application database.
    let (status, body) = call(&app, Method::POST, "/api/backups/run").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let manual = last_run(&root, "manual").await;
    assert_eq!(manual["ok"], true, "{manual}");
    let sql = dumped(&root, manual["id"].as_str().unwrap());
    assert!(sql.contains("APPLICATION-DATABASE-ROW"), "{sql}");
    assert!(!sql.contains("OTHER-DATABASE-ROW"));

    // M1: the tick starts the scheduled backup once for this slot.
    tokio::time::sleep(Duration::from_millis(1100)).await; // a new backup id
    octipus_api::cron::state_tick(&state).await;
    let scheduled = last_run(&root, "scheduled").await;
    assert_eq!(scheduled["ok"], true, "{scheduled}");
    let id = scheduled["id"].as_str().unwrap();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join(id).join("manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["reason"], "scheduled");
    assert!(dumped(&root, id).contains("APPLICATION-DATABASE-ROW"));
    let marker = std::fs::read_to_string(root.join("last-scheduled.json")).unwrap();
    assert!(serde_json::from_str::<Value>(&marker).unwrap()["at"].is_string());

    tokio::time::sleep(Duration::from_millis(1100)).await;
    octipus_api::cron::state_tick(&state).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (_, overview) = call(&app, Method::GET, "/api/backups").await;
    assert_eq!(
        overview["backups"].as_array().unwrap().len(),
        2,
        "{overview}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("last-scheduled.json")).unwrap(),
        marker
    );
    pool.close().await;
}
