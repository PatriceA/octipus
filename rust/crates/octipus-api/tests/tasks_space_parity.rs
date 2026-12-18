//! A note-line to-do's status `PATCH` in a shared space, against the real
//! Node backend (`src/index.ts`) on one Postgres. Two equal to-dos, each made
//! from a line of its own note: one is patched on Node directly (its
//! `syncNoteLines` writes the line), the other through the Rust front with
//! the `tasks` dark switch (the tick is owed, then Node heals it when the
//! front opens the note as the caller). Replies, note bodies, owed ticks and
//! tick revisions must be equal, with the twin ids swapped and times masked.
//!
//! Needs Docker and the repository's `node_modules`; the container carries
//! the label `octipus-rust-test=1` and is removed on drop, Node is killed on
//! drop.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_push_string
)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, RouteKind, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const SPACE: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
/// Node's twin (task, note, slug) and the Rust front's.
const NODE: (&str, &str, &str) = (
    "a0a0a0a0-a0a0-4a0a-8a0a-a0a0a0a0a0a1",
    "c0c0c0c0-c0c0-4c0c-8c0c-c0c0c0c0c0c1",
    "plan-n",
);
const RUST: (&str, &str, &str) = (
    "a0a0a0a0-a0a0-4a0a-8a0a-a0a0a0a0a0a2",
    "c0c0c0c0-c0c0-4c0c-8c0c-c0c0c0c0c0c2",
    "plan-r",
);
const BODY: &str = "# Plan\n- [ ] a line ^todo-abc123\n- [ ] other ^todo-def456";

async fn seed(pool: &PgPool) {
    let mut sql = format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{ALICE}', 'default', 'Default', 'default', true, 'personal'),
           ('{BOB}', 'default', 'Default', 'default', true, 'personal');
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{ALICE}', 'owner'), ('{SPACE}', '{BOB}', 'editor');\n"
    );
    for (task, note, slug) in [NODE, RUST] {
        sql += &format!(
            "INSERT INTO tasks (id, user_id, workspace_id, title) VALUES ('{task}', '{ALICE}', '{SPACE}', 'a line');
             INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256)
               VALUES ('{note}', '{ALICE}', '{SPACE}', '{slug}', 'Plan', '{BODY}', encode(sha256('{BODY}'::bytea), 'hex'));
             INSERT INTO task_note_links (task_id, note_id, anchor, created_by) VALUES ('{task}', '{note}', 'abc123', '{ALICE}');\n"
        );
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": BOB, "username": "bob", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("s-bob"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
}

/// Rust's twin ids become Node's; every `...At` time is masked.
fn mask(v: &Value) -> Value {
    match v {
        Value::Object(m) => m
            .iter()
            .map(|(k, v)| {
                let v = if k.ends_with("At") && v.is_string() {
                    json!("<at>")
                } else {
                    mask(v)
                };
                (k.clone(), v)
            })
            .collect(),
        Value::Array(a) => a.iter().map(mask).collect(),
        Value::String(s) => Value::String(
            s.replace(RUST.0, NODE.0)
                .replace(RUST.1, NODE.1)
                .replace(RUST.2, NODE.2),
        ),
        v => v.clone(),
    }
}

/// The note, its owed tick, the to-do and the note's revisions.
async fn state(pool: &PgPool, (task, note, _): (&str, &str, &str)) -> Value {
    let raw: String = sqlx::query_scalar(
        "SELECT jsonb_build_object(
           'body', n.body, 'validSha', n.body_sha256 = encode(sha256(n.body::bytea), 'hex'),
           'pending', l.pending_checked, 'status', t.status, 'completed', t.completed_at IS NOT NULL,
           'revisions', (SELECT coalesce(jsonb_agg(jsonb_build_object(
               'body', r.body, 'validSha', r.body_sha256 = encode(sha256(r.body::bytea), 'hex'),
               'authors', r.authors, 'onBehalfOf', r.on_behalf_of_user_id, 'origin', r.origin,
               'tick', r.tick, 'ws', r.workspace_id) ORDER BY r.created_at, r.body), '[]')
             FROM note_revisions r WHERE r.note_id = n.id))::text
         FROM notes n JOIN task_note_links l ON l.note_id = n.id JOIN tasks t ON t.id = l.task_id
         WHERE n.id = $1::uuid AND t.id = $2::uuid",
    )
    .bind(note)
    .bind(task)
    .fetch_one(pool)
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn rust_patch(app: &axum::Router, body: &Value) -> (u16, Value, Option<RouteKind>) {
    let text = body.to_string();
    let mut req = Request::builder()
        .method("PATCH")
        .uri(format!("/api/tasks/{}", RUST.0))
        .header("authorization", "Bearer s-bob")
        .header("x-octipus-workspace", SPACE)
        .header("content-type", "application/json")
        .header("content-length", text.len())
        .body(Body::from(text))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, kind) = (
        res.status().as_u16(),
        res.extensions().get::<RouteKind>().copied(),
    );
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap(), kind)
}

async fn node_patch(port: u16, body: &Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .patch(format!("http://127.0.0.1:{port}/api/tasks/{}", NODE.0))
        .bearer_auth("s-bob")
        .header("x-octipus-workspace", SPACE)
        .json(body)
        .send()
        .await
        .unwrap();
    (res.status().as_u16(), res.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_note_line_status_patch_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    seed(&pool).await;
    let node = common::Node::start(&url, Some("off"));
    let state_ = AppState::new(
        None,
        &format!("http://127.0.0.1:{}", node.port).parse().unwrap(),
        None,
    )
    .unwrap()
    .with_native(Native::new(pool.clone(), Env::default()))
    .with_dark_groups(
        ["gateway", "notes", "spaces", "tasks"]
            .map(str::to_owned)
            .to_vec(),
    );
    let app = router(Arc::new(state_));

    // Validation must reject the entire patch before either the task or its
    // linked note changes. Include malformed bodies and enum/type boundaries.
    let before_node = state(&pool, NODE).await;
    let before_rust = state(&pool, RUST).await;
    for (patch, expected) in [
        (Value::Null, 422),
        (json!([]), 422),
        (json!({ "status": null }), 422),
        (json!({ "status": 1 }), 422),
        (json!({ "status": "" }), 400),
        (json!({ "status": "DONE" }), 400),
        (json!({ "status": "done " }), 400),
        (
            json!({ "status": "unknown", "title": "must not be saved" }),
            400,
        ),
    ] {
        let (ns, nb) = node_patch(node.port, &patch).await;
        let (rs, rb, kind) = rust_patch(&app, &patch).await;
        assert_eq!(ns, expected, "Node accepted {patch}: {nb}");
        assert_eq!(rs, ns, "Rust accepted {patch}: {rb}");
        if expected == 400 {
            assert_eq!(rb, nb, "invalid status error: {patch}");
        }
        assert_eq!(kind, None, "invalid patch must stay native: {patch}");
        assert_eq!(state(&pool, NODE).await, before_node, "Node: {patch}");
        assert_eq!(state(&pool, RUST).await, before_rust, "Rust: {patch}");
    }
    // State above focuses on note/tick semantics; check the other field in the
    // mixed invalid patch too, so partial updates cannot hide behind parity.
    let titles: Vec<String> =
        sqlx::query_scalar("SELECT title FROM tasks WHERE id IN ($1::uuid, $2::uuid)")
            .bind(NODE.0)
            .bind(RUST.0)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(titles, vec!["a line", "a line"]);

    let mut node_elapsed = std::time::Duration::ZERO;
    let mut rust_elapsed = std::time::Duration::ZERO;
    let mut previous_status = None;
    // Tick, untick, tick, the same status again (no write), reopen as in progress.
    for status in ["done", "open", "done", "done", "in_progress"] {
        let before_node = state(&pool, NODE).await;
        let before_rust = state(&pool, RUST).await;
        let patch = json!({ "status": status });
        let started = std::time::Instant::now();
        let (ns, nb) = node_patch(node.port, &patch).await;
        node_elapsed += started.elapsed();
        let started = std::time::Instant::now();
        let (rs, rb, kind) = rust_patch(&app, &patch).await;
        rust_elapsed += started.elapsed();
        assert_eq!(ns, 200, "{status}: Node {nb}\n{}", node.log_text());
        assert_eq!(kind, None, "{status}: the front must serve it natively");
        assert_eq!((rs, mask(&rb)), (ns, mask(&nb)), "{status}: reply");
        let (n, r) = (state(&pool, NODE).await, state(&pool, RUST).await);
        assert_eq!(r, n, "{status}: note, owed tick and revisions");
        if previous_status == Some(status) {
            assert_eq!(n, before_node, "Node repeated status must not revise note");
            assert_eq!(r, before_rust, "Rust repeated status must not revise note");
        }
        previous_status = Some(status);
        let ticked = matches!(status, "done");
        // A save drops the marker of a line no to-do links (`^todo-def456`), on both sides.
        let mark = if ticked { 'x' } else { ' ' };
        assert_eq!(
            n["body"],
            json!(format!(
                "# Plan\n- [{mark}] a line ^todo-abc123\n- [ ] other"
            )),
            "{status}"
        );
        assert_eq!(n["pending"], Value::Null, "{status}: nothing stays owed");
        assert_eq!(n["validSha"], json!(true));
    }
    eprintln!(
        "space note-line PATCH: five Node HTTP requests {node_elapsed:?}; five Rust router requests including Node healing {rust_elapsed:?} (observational, different transports)"
    );
    let revisions = state(&pool, NODE).await["revisions"].clone();
    assert!(
        revisions
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["tick"] == json!(true) && r["authors"] == json!([BOB])),
        "Node wrote no tick revision by the member: {revisions}"
    );
    drop(node);
    pool.close().await;
}
