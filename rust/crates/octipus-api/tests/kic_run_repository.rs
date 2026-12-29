//! Known issue #32 against a throwaway Postgres (Docker, label
//! `octipus-rust-test=1`): the run's repository over
//! `PATCH /api/pipelines/{id}/settings`. Harness from `pipelines_dark.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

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
use std::path::Path;
use std::process::Command;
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
    let state = AppState::new(None, None)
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

/// `workspace.additionalPaths`.
async fn allow(pool: &PgPool, paths: &[&Path]) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.additionalPaths', $1, 'json', 'workspace')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(json!(paths).to_string())
    .execute(pool)
    .await
    .unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

async fn max_parallel(pool: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT max_parallel_items FROM pipelines WHERE id = $1::uuid")
        .bind(PAUSED)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// #32: raising the lane count needs the run's repository; a bad one is
/// refused with the reason and the run stays serial; a running run's
/// repository cannot change.
#[tokio::test]
async fn run_repository_is_set_validated_and_required_for_lanes_issue32() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    allow(&pool, &[dir.path()]).await;
    let app = app(&pool);
    let uri = format!("/api/pipelines/{PAUSED}/settings");
    let before = max_parallel(&pool).await;

    // No repository: the raise is refused, the count unchanged.
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(json!({"maxParallelItems": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("none is set"),
        "{body}"
    );
    assert_eq!(max_parallel(&pool).await, before);

    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let plain = dir.path().join("plain");
    std::fs::create_dir(&plain).unwrap();
    for (bad, why) in [
        (plain.clone(), "is not a git repository"),
        (repo.join("sub"), "use its root"),
        (dir.path().join("missing"), "does not exist"),
    ] {
        let (st, body) = call(&app, "PATCH", &uri, "alice", Some(json!({"repoPath": bad}))).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["error"].as_str().unwrap().contains(why), "{body}");
    }
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(json!({"repoPath": "rel/path"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

    // A repository root: stored canonically, then the raise is accepted.
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(json!({"repoPath": repo})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let canonical = std::fs::canonicalize(&repo).unwrap();
    assert_eq!(body["repoPath"], json!(canonical));
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(json!({"maxParallelItems": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(max_parallel(&pool).await, 2);
    assert_eq!(
        octipus_agent::pipeline_lanes::run_repository(&pool, PAUSED)
            .await
            .unwrap()
            .as_deref(),
        canonical.to_str()
    );

    // Not while a stage is running; never another user's run.
    let live = format!("/api/pipelines/{RUNNING}/settings");
    let (st, _) = call(
        &app,
        "PATCH",
        &live,
        "alice",
        Some(json!({"repoPath": repo})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    let (_, body) = call(&app, "PATCH", &uri, "bob", Some(json!({"repoPath": repo}))).await;
    assert_eq!(body["error"], "Pipeline not found", "{body}");
}

/// A run's repository lies in its owner's folders, when it is set and when
/// lanes would use one that is stored.
#[tokio::test]
async fn a_run_repository_outside_the_owners_folders_is_refused() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let (inside, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = app(&pool);
    let uri = format!("/api/pipelines/{PAUSED}/settings");
    git(outside.path(), &["init", "-q", "-b", "main"]);
    // Inside by its path, elsewhere by a link or by its git directory.
    std::os::unix::fs::symlink(outside.path(), inside.path().join("link")).unwrap();
    let pointer = inside.path().join("pointer");
    std::fs::create_dir(&pointer).unwrap();
    let there = format!("gitdir: {}\n", outside.path().join(".git").display());
    std::fs::write(pointer.join(".git"), there).unwrap();
    let dangling = inside.path().join("dangling");
    std::fs::create_dir(&dangling).unwrap();
    let nowhere = format!("gitdir: {}\n", outside.path().join("missing").display());
    std::fs::write(dangling.join(".git"), nowhere).unwrap();
    // Allowed itself, in a repository that starts above it.
    let below = outside.path().join("below");
    std::fs::create_dir(&below).unwrap();
    allow(&pool, &[inside.path(), &below]).await;
    for (bad, why) in [
        (outside.path().to_path_buf(), "outside the folders"),
        (outside.path().join("missing"), "outside the folders"),
        (inside.path().join("link"), "outside the folders"),
        // As for a folder without a repository.
        (pointer, "is not a git repository that lies in the folders"),
        (dangling, "is not a git repository that lies in the folders"),
        (below, "is not a git repository that lies in the folders"),
    ] {
        let body = json!({"repoPath": bad});
        let (st, body) = call(&app, "PATCH", &uri, "alice", Some(body)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
        assert!(body["error"].as_str().unwrap().contains(why), "{body}");
    }

    sqlx::query("UPDATE pipelines SET metadata = jsonb_build_object('repoPath', $2::text) WHERE id = $1::uuid")
        .bind(PAUSED)
        .bind(outside.path().to_str())
        .execute(&pool)
        .await
        .unwrap();
    let body = json!({"maxParallelItems": 2});
    let (st, body) = call(&app, "PATCH", &uri, "alice", Some(body)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("outside the folders"),
        "{body}"
    );
    assert_eq!(max_parallel(&pool).await, 1);
}

/// #39: the owner's partial close over the settings route rewrites the
/// item's acceptance, moves the deferred criterion and refuses a criterion
/// the item does not hold.
#[tokio::test]
async fn scope_decision_moves_deferred_criteria_issue39() {
    let (_pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let app = app(&pool);
    let ids: Vec<String> = sqlx::query_scalar(
        "INSERT INTO plan_items (pipeline_id, ordinal, title, acceptance) VALUES
           ($1::uuid, 0, 'A', '[\"works\",\"broken\"]'::jsonb), ($1::uuid, 1, 'B', '[]'::jsonb)
         RETURNING id::text",
    )
    .bind(PAUSED)
    .fetch_all(&pool)
    .await
    .unwrap();
    let uri = format!("/api/pipelines/{PAUSED}/settings");
    let decision = |keep: Value| {
        json!({"scopeDecision": {"itemId": ids[0], "deferTo": ids[1], "keep": keep,
            "decision": "Close A partially"}})
    };
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(decision(json!(["nope"]))),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    let (st, body) = call(
        &app,
        "PATCH",
        &uri,
        "alice",
        Some(decision(json!(["works"]))),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["scopeDecision"]["deferred"], json!(["broken"]));
    let acceptance: Vec<String> = sqlx::query_scalar(
        "SELECT acceptance::text FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(PAUSED)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(acceptance, ["[\"works\"]", "[\"broken\"]"]);
}
