//! `GET /api/companion/threads` and `POST …/{id}/reviewed` (the project
//! home) against a throwaway Postgres: every group and which one wins, what
//! is a thread, isolation of users and workspaces, and the desk's answer,
//! which shares the reading of a session's state and must not change.
//! Needs Docker; the container is removed on drop.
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
const HOME: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const PROJECT: &str = "aaaaaaaa-0000-4000-8000-0000000000aa";
const BOBS: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const THREADS: &str = "/api/companion/threads";

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    who: &str,
    workspace: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {who}"))
        .header("x-octipus-workspace", workspace)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// The id of fixture `n`: goals, sessions and pipelines share the number.
fn id(n: u32) -> String {
    format!("cccccccc-0000-4000-8000-{n:012}")
}

async fn chat(pool: &PgPool, n: u32, user: &str, workspace: &str, status: &str) {
    exec(
        pool,
        &format!(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, status, updated_at)
             VALUES ('{}', '{user}', '{workspace}', 'webchat', 'c{n}', 'chat', 'Chat {n}', '{status}', '2026-01-02T00:00:00Z')",
            id(n)
        ),
    )
    .await;
}

/// A root run of session `n` that started at `hour`; an ended one took a half.
async fn run(pool: &PgPool, n: u32, status: &str, hour: u32) {
    let ended = if status == "running" {
        "NULL".to_owned()
    } else {
        format!("'2026-01-02T{hour:02}:30:00Z'")
    };
    exec(
        pool,
        &format!(
            "INSERT INTO agents (id, user_id, session_id, workspace_id, role, status, metadata, created_at, completed_at)
             SELECT 'run-{n}-{hour}', s.user_id::text, s.id, s.workspace_id, 'general', '{status}', '{{\"root\":true}}',
               '2026-01-02T{hour:02}:00:00Z', {ended} FROM sessions s WHERE s.id = '{}'",
            id(n)
        ),
    )
    .await;
}

async fn goal(pool: &PgPool, n: u32, user: &str, workspace: &str, state: &str) {
    exec(
        pool,
        &format!(
            "INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, created_at, updated_at)
             VALUES ('{0}', '{user}', '{workspace}', '{0}', 'Goal {n}', 'r', 'o', '[]', '{state}',
               '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            id(n)
        ),
    )
    .await;
}

/// Goal `n` with session `n` linked to it.
async fn linked(pool: &PgPool, n: u32, state: &str) {
    goal(pool, n, ALICE, PROJECT, state).await;
    chat(pool, n, ALICE, PROJECT, "active").await;
    link(pool, n, n, "").await;
}

async fn link(pool: &PgPool, goal: u32, session: u32, pipeline: &str) {
    let pipeline = if pipeline.is_empty() {
        "NULL".to_owned()
    } else {
        format!("'{pipeline}'")
    };
    exec(
        pool,
        &format!(
            "INSERT INTO companion_session_links (goal_id, session_id, pipeline_id, purpose) VALUES ('{}', '{}', {pipeline}, 'work')",
            id(goal),
            id(session)
        ),
    )
    .await;
}

async fn action(pool: &PgPool, n: u32, status: &str, result: &str, hour: u32) {
    exec(
        pool,
        &format!(
            "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status, result, created_at, updated_at)
             VALUES ('{0}', gen_random_uuid(), '{0}', 'message_session', 'm', '{status}', nullif('{result}', ''),
               '2026-01-02T{hour:02}:00:00Z', '2026-01-02T{hour:02}:00:00Z')",
            id(n)
        ),
    )
    .await;
}

async fn pipeline(pool: &PgPool, n: u32, session: u32, status: &str, hour: u32) {
    exec(
        pool,
        &format!(
            "INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status, created_at, updated_at)
             SELECT '{}', 'r', s.id, s.user_id, s.workspace_id, 'P', 'general', '{status}',
               '2026-01-02T{hour:02}:00:00Z', '2026-01-02T{hour:02}:30:00Z' FROM sessions s WHERE s.id = '{}'",
            id(n),
            id(session)
        ),
    )
    .await;
}

async fn permission_request(pool: &PgPool, session: u32) {
    exec(
        pool,
        &format!(
            "INSERT INTO permission_requests (user_id, agent_id, session_id, skill_id, action, context)
             VALUES ('{ALICE}', 'a', '{}', 'shell', 'run', '{{}}')",
            id(session)
        ),
    )
    .await;
}

fn step(status: &str, title: &str) -> Value {
    json!({ "id": title, "title": title, "status": status })
}

async fn plan(pool: &PgPool, session: u32, pipeline: Option<u32>, steps: &[Value]) {
    let mut current = json!({
        "id": id(900 + session), "revision": 3, "title": "Plan", "goal": "Goal", "steps": steps,
        "updatedAt": "2026-01-02T00:00:00.000Z", "feedback": [],
        "history": [{ "revision": 3, "at": "2026-01-02T00:00:00.000Z", "actor": "agent", "summary": "Started" }],
    });
    if let Some(p) = pipeline {
        current["sourcePipelineId"] = json!(id(p));
    }
    sqlx::query("UPDATE sessions SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(id(session))
        .bind(
            json!({ "workPlan": { "revision": 3, "current": current, "previous": [] } })
                .to_string(),
        )
        .execute(pool)
        .await
        .unwrap();
}

async fn setup() -> (common::Pg, PgPool, Router) {
    let (pg, _url, pool) = common::start_pg().await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', true), ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{HOME}', '{ALICE}', 'default', 'Default', 'a', true, 'personal'),
               ('{PROJECT}', '{ALICE}', 'project', 'Project', 'p', false, 'personal'),
               ('{BOBS}', '{BOB}', 'default', 'Default', 'b', true, 'personal');
             INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');
             -- The fixtures set their own `updated_at`.
             ALTER TABLE sessions DISABLE TRIGGER USER;"
        ),
    )
    .await;
    for (token, user) in [("alice", ALICE), ("bob", BOB)] {
        let now = chrono::Utc::now();
        let iso = |d: chrono::DateTime<chrono::Utc>| {
            d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let value = json!({
            "userId": user, "username": token, "isAdmin": token == "alice", "createdAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(session_cache_key(token))
            .bind(value.to_string())
            .execute(&pool)
            .await
            .unwrap();
    }
    let state = AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::default()));
    (pg, pool, router(Arc::new(state)))
}

async fn threads(app: &Router, workspace: &str) -> Value {
    let (status, body) = send(app, "GET", THREADS, "alice", workspace, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// `(kind, group, queued, activity)` of thread `n`; `None` when not listed.
fn thread(body: &Value, n: u32) -> Option<(&str, &str, bool, &str)> {
    let t = body["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id(n))?;
    Some((
        t["kind"].as_str().unwrap(),
        t["group"].as_str().unwrap(),
        t["queued"].as_bool().unwrap(),
        t["activity"].as_str().unwrap(),
    ))
}

fn group(body: &Value, n: u32) -> &str {
    thread(body, n)
        .unwrap_or_else(|| panic!("thread {n} is missing: {body}"))
        .1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One database, one row per rule.
async fn every_group_and_the_first_match_wins() {
    let (_pg, pool, app) = setup().await;
    let mut want: Vec<(u32, &str)> = vec![];

    // ── goals ──
    linked(&pool, 1, "completed").await;
    permission_request(&pool, 1).await;
    want.push((1, "done")); // even with a request left over
    linked(&pool, 2, "cancelled").await;
    run(&pool, 2, "failed", 1).await;
    want.push((2, "done"));
    linked(&pool, 3, "needs_decision").await;
    run(&pool, 3, "running", 1).await;
    want.push((3, "needs_you")); // before working
    linked(&pool, 4, "active").await;
    run(&pool, 4, "failed", 1).await;
    action(&pool, 4, "queued", "", 2).await;
    want.push((4, "needs_you")); // a failed run, before the queued action
    linked(&pool, 5, "active").await;
    plan(&pool, 5, None, &[step("blocked", "Needs a login")]).await;
    want.push((5, "needs_you"));
    linked(&pool, 6, "active").await;
    pipeline(&pool, 6, 6, "awaiting_approval", 1).await;
    want.push((6, "needs_you"));
    linked(&pool, 7, "active").await;
    run(&pool, 7, "running", 1).await;
    want.push((7, "working"));
    linked(&pool, 8, "paused").await;
    action(
        &pool,
        8,
        "queued",
        "Waiting: supervised concurrency limit",
        1,
    )
    .await;
    want.push((8, "working")); // queued, before paused
    linked(&pool, 9, "active").await;
    action(
        &pool,
        9,
        "queued",
        "Waiting: supervised concurrency limit",
        1,
    )
    .await;
    want.push((9, "working"));
    linked(&pool, 10, "paused").await;
    run(&pool, 10, "completed", 1).await;
    want.push((10, "paused")); // before ready for review
    linked(&pool, 11, "active").await;
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET status = 'paused' WHERE id = '{}'",
            id(11)
        ),
    )
    .await;
    want.push((11, "paused"));
    linked(&pool, 12, "waiting").await;
    run(&pool, 12, "completed", 1).await;
    want.push((12, "review"));
    linked(&pool, 13, "queued").await;
    want.push((13, "idle"));
    // An instruction whose turn never became a run; a later run replaces it.
    linked(&pool, 14, "active").await;
    action(&pool, 14, "unknown", "The agent runtime is not running", 1).await;
    want.push((14, "needs_you"));
    linked(&pool, 15, "active").await;
    action(&pool, 15, "failed", "x", 1).await;
    run(&pool, 15, "completed", 2).await;
    want.push((15, "review"));
    // Linked to one pipeline: the session's other work does not count.
    goal(&pool, 16, ALICE, PROJECT, "active").await;
    chat(&pool, 16, ALICE, PROJECT, "active").await;
    pipeline(&pool, 16, 16, "completed", 1).await;
    link(&pool, 16, 16, &id(16)).await;
    run(&pool, 16, "failed", 2).await;
    want.push((16, "review"));
    // A released session no longer speaks for its goal.
    linked(&pool, 17, "active").await;
    run(&pool, 17, "failed", 1).await;
    exec(
        &pool,
        "UPDATE companion_session_links SET active = false, released_at = '2026-01-03'
          WHERE goal_id = 'cccccccc-0000-4000-8000-000000000017'",
    )
    .await;
    want.push((17, "idle"));
    // The owner stopped the delegated run; its action is stored as failed.
    // The action's row is written after the run ended, so its time is later.
    let delegated = async |n: u32, status: &str| {
        linked(&pool, n, "active").await;
        action(&pool, n, "failed", "x", 3).await;
        exec(
            &pool,
            &format!(
                "UPDATE companion_actions SET created_at = '2026-01-02T00:30:00Z' WHERE goal_id = '{}'",
                id(n)
            ),
        )
        .await;
        run(&pool, n, status, 1).await;
    };
    delegated(18, "stopped").await;
    want.push((18, "paused"));
    delegated(19, "failed").await;
    want.push((19, "needs_you"));
    // The stopped run is older than the action, which failed without a run.
    linked(&pool, 20, "active").await;
    run(&pool, 20, "stopped", 1).await;
    action(&pool, 20, "failed", "x", 3).await;
    want.push((20, "needs_you"));
    // Its session is paused; a run that failed there still needs the owner.
    for (n, last, group) in [(21, "completed", "paused"), (22, "failed", "needs_you")] {
        delegated(n, last).await;
        exec(
            &pool,
            &format!(
                "UPDATE sessions SET status = 'paused' WHERE id = '{}'",
                id(n)
            ),
        )
        .await;
        want.push((n, group));
    }

    // ── chats without a goal ──
    for (n, session, last, group) in [
        (31, "completed", Some("failed"), "done"),
        (32, "active", Some("failed"), "needs_you"),
        (33, "failed", None, "needs_you"),
        (34, "active", Some("running"), "working"),
        (35, "paused", Some("completed"), "paused"),
        (36, "active", Some("stopped"), "paused"),
        // No read marker for a chat: it never waits for a review.
        (37, "active", Some("completed"), "idle"),
        (38, "active", None, "idle"),
    ] {
        chat(&pool, n, ALICE, PROJECT, session).await;
        if let Some(status) = last {
            run(&pool, n, status, 1).await;
        }
        want.push((n, group));
    }

    let body = threads(&app, PROJECT).await;
    for (n, expected) in &want {
        assert_eq!(group(&body, *n), *expected, "thread {n}: {body}");
    }
    assert_eq!(body["total"], want.len());
    assert_eq!(body["warnings"], json!([]));
    assert_eq!(
        thread(&body, 9),
        Some((
            "goal",
            "working",
            true,
            "Waiting: supervised concurrency limit"
        ))
    );
    assert_eq!(
        thread(&body, 8).unwrap().3,
        "Waiting: this goal is paused",
        "{body}"
    );
    assert_eq!(thread(&body, 5).unwrap().3, "Needs a login");
    let ready = body["threads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id(12))
        .unwrap();
    assert_eq!(
        ready,
        &json!({
            "id": id(12), "kind": "goal", "title": "Goal 12", "group": "review", "queued": false,
            "activity": "The last run finished. Its result is in the session.",
            "sessionId": id(12), "sessions": [{ "id": id(12), "title": "Chat 12" }],
            "finishedAt": "2026-01-02T01:30:00.000Z", "updatedAt": "2026-01-02T01:30:00.000Z",
        })
    );
    // Only the session that decided the group: a decision is on the goal's page,
    // where its other sessions are too. A chat is its own session.
    let session = |n: u32| {
        let all = body["threads"].as_array().unwrap();
        all.iter().find(|t| t["id"] == id(n)).unwrap()["sessionId"].clone()
    };
    for n in [1, 3, 10, 13] {
        assert_eq!(session(n), Value::Null, "goal {n}");
    }
    for n in [4, 12, 31, 38] {
        assert_eq!(session(n), id(n), "thread {n}");
    }
    // What needs the owner comes first, done last.
    let mut order: Vec<&str> = body["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["group"].as_str().unwrap())
        .collect();
    order.dedup();
    assert_eq!(
        order,
        ["needs_you", "review", "working", "paused", "idle", "done"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_approval_moves_a_thread_to_needs_you() {
    let (_pg, pool, app) = setup().await;
    linked(&pool, 1, "active").await;
    run(&pool, 1, "running", 1).await;
    chat(&pool, 2, ALICE, PROJECT, "active").await;
    run(&pool, 2, "running", 1).await;
    let body = threads(&app, PROJECT).await;
    assert_eq!((group(&body, 1), group(&body, 2)), ("working", "working"));

    permission_request(&pool, 1).await;
    exec(
        &pool,
        &format!(
            "INSERT INTO agent_approvals (id, user_id, session_id, agent_id, boot_id, summary, question)
             VALUES ('{}', '{ALICE}', '{}', 'a', 'b', 's', 'Continue?')",
            id(50),
            id(2)
        ),
    )
    .await;
    let body = threads(&app, PROJECT).await;
    let asks = "A pending request needs your answer.";
    assert_eq!(
        thread(&body, 1),
        Some(("goal", "needs_you", false, asks)),
        "{body}"
    );
    assert_eq!(thread(&body, 2), Some(("chat", "needs_you", false, asks)));

    exec(
        &pool,
        "UPDATE permission_requests SET status = 'approved'; UPDATE agent_approvals SET status = 'approved'",
    )
    .await;
    let body = threads(&app, PROJECT).await;
    assert_eq!((group(&body, 1), group(&body, 2)), ("working", "working"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reviewed_goal_waits_for_the_next_finished_run() {
    let (_pg, pool, app) = setup().await;
    linked(&pool, 1, "active").await;
    run(&pool, 1, "completed", 1).await;
    let uri = format!("{THREADS}/{}/reviewed", id(1));
    let mark = |who: &'static str, workspace: &'static str, through: Value| {
        let (app, uri) = (app.clone(), uri.clone());
        async move {
            let body = Some(json!({ "through": through }));
            send(&app, "POST", &uri, who, workspace, body).await
        }
    };
    let seen = json!("2026-01-02T01:30:00.000Z");
    // Another user, and the owner from another workspace, change nothing.
    for (who, workspace) in [("bob", BOBS), ("alice", HOME)] {
        let (status, body) = mark(who, workspace, seen.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    // The database has no year 0, also not one that UTC makes of year 1.
    for bad in ["soon", "0000-01-01T00:00:00Z", "0001-01-01T00:00:00+01:00"] {
        assert_eq!(
            mark("alice", PROJECT, json!(bad)).await.0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{bad}"
        );
    }
    assert_eq!(group(&threads(&app, PROJECT).await, 1), "review");

    // A run that ended after the page was read is not reviewed with it.
    run(&pool, 1, "completed", 3).await;
    let (status, body) = mark("alice", PROJECT, seen.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reviewedAt"], seen);
    assert_eq!(group(&threads(&app, PROJECT).await, 1), "review");

    let (status, _) = mark("alice", PROJECT, json!("2026-01-02T03:30:00.000Z")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(group(&threads(&app, PROJECT).await, 1), "idle");
    // An older page cannot take the mark back.
    let (_, body) = mark("alice", PROJECT, seen).await;
    assert_eq!(body["reviewedAt"], "2026-01-02T03:30:00.000Z");
    run(&pool, 1, "completed", 5).await;
    assert_eq!(group(&threads(&app, PROJECT).await, 1), "review");

    // The goal's own answers are as they were: the mark is the list's.
    let goals = "/api/companion/goals";
    let (status, listed) = send(&app, "GET", goals, "alice", PROJECT, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let one = format!("{goals}/{}", id(1));
    let (status, detail) = send(&app, "GET", &one, "alice", PROJECT, None).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let change = Some(json!({ "expectedRevision": listed["goals"][0]["revision"], "priority": 2 }));
    let (status, changed) = send(&app, "PATCH", &one, "alice", PROJECT, change).await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    for answer in [&listed, &detail, &changed] {
        let text = answer.to_string();
        assert!(
            text.contains("acceptanceCriteria") && !text.contains("reviewedAt"),
            "{text}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goals_that_need_attention_come_before_idle_ones() {
    let (_pg, pool, app) = setup().await;
    // Old goals, each with something to see to.
    linked(&pool, 1, "active").await;
    run(&pool, 1, "failed", 1).await;
    linked(&pool, 2, "active").await;
    pipeline(&pool, 2, 2, "awaiting_approval", 1).await;
    linked(&pool, 3, "active").await;
    action(&pool, 3, "failed", "x", 1).await;
    linked(&pool, 4, "active").await;
    plan(&pool, 4, None, &[step("blocked", "Needs a login")]).await;
    linked(&pool, 5, "active").await;
    run(&pool, 5, "completed", 1).await;
    linked(&pool, 6, "active").await;
    run(&pool, 6, "running", 1).await;
    linked(&pool, 7, "active").await;
    action(&pool, 7, "queued", "", 1).await;
    goal(&pool, 8, ALICE, PROJECT, "active").await;
    chat(&pool, 8, ALICE, PROJECT, "active").await;
    pipeline(&pool, 8, 8, "running", 1).await;
    link(&pool, 8, 8, &id(8)).await;
    // Idle goals changed later; one of them was reviewed, to the millisecond.
    for n in 11..=14 {
        linked(&pool, n, "active").await;
    }
    run(&pool, 14, "completed", 1).await;
    exec(
        &pool,
        &format!(
            "UPDATE companion_goals SET updated_at = '2026-02-01' WHERE title IN ('Goal 11', 'Goal 12', 'Goal 13', 'Goal 14');
             UPDATE agents SET completed_at = '2026-01-02T01:30:00.000900Z' WHERE id = 'run-14-1';
             UPDATE companion_goals SET reviewed_at = '2026-01-02T01:30:00Z' WHERE id = '{}';
             -- Its goal row is the oldest, its session the latest.
             UPDATE companion_goals SET updated_at = '2025-01-01' WHERE id = '{}';
             UPDATE sessions SET updated_at = '2026-03-01' WHERE id = '{}'",
            id(14),
            id(13),
            id(13)
        ),
    )
    .await;
    let shown = async |limit: usize| {
        let uri = format!("{THREADS}?limit={limit}");
        let (status, body) = send(&app, "GET", &uri, "alice", PROJECT, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 12);
        let mut shown: Vec<String> = body["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["title"].as_str().unwrap()[5..].to_owned())
            .collect();
        shown.sort_by_key(|n| n.parse::<u32>().unwrap());
        shown.join(" ")
    };
    // First what needs the owner, then results to review, then work.
    assert_eq!(shown(4).await, "1 2 3 4");
    assert_eq!(shown(5).await, "1 2 3 4 5");
    assert_eq!(shown(8).await, "1 2 3 4 5 6 7 8");
    // Then the latest activity, wherever it was.
    assert_eq!(shown(9).await, "1 2 3 4 5 6 7 8 13");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One database: who sees what.
async fn threads_stay_with_their_user_and_workspace() {
    let (_pg, pool, app) = setup().await;
    linked(&pool, 1, "active").await;
    chat(&pool, 2, ALICE, PROJECT, "active").await;
    goal(&pool, 3, ALICE, HOME, "active").await;
    chat(&pool, 4, ALICE, HOME, "active").await;
    goal(&pool, 5, BOB, BOBS, "active").await;
    chat(&pool, 6, BOB, BOBS, "active").await;
    chat(&pool, 7, ALICE, SPACE, "active").await;
    // From before workspaces: the default workspace's.
    chat(&pool, 8, ALICE, HOME, "active").await;
    // Not chats of the owner's own: a room, an automation, a group.
    for n in [9, 10, 11] {
        chat(&pool, n, ALICE, PROJECT, "active").await;
    }
    // Companion's own conversation, and one it opened to maintain itself.
    for n in [12, 13, 14, 15] {
        chat(&pool, n, ALICE, PROJECT, "active").await;
    }
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET workspace_id = NULL WHERE id = '{}';
             UPDATE sessions SET kind = 'automation' WHERE id = '{}';
             UPDATE sessions SET context = '{{\"companionSupervisor\":true}}' WHERE id = '{}';
             UPDATE sessions SET channel_id = 'companion-controller:x' WHERE id = '{}';
             UPDATE sessions SET context = '{{\"companionMaintenance\":true}}' WHERE id = '{}';
             DELETE FROM sessions WHERE id IN ('{}', '{}');
             INSERT INTO companion_settings (user_id, workspace_id, enabled, supervisor_session_id)
               VALUES ('{ALICE}', '{PROJECT}', true, '{}');",
            id(8),
            id(9),
            id(12),
            id(13),
            id(14),
            id(10),
            id(11),
            id(15)
        ),
    )
    .await;
    for n in [2, 6] {
        run(&pool, n, "completed", 1).await;
    }
    // A run of someone else in the session, a briefing and a helper's run are
    // not the thread's last run.
    exec(
        &pool,
        &format!(
            "INSERT INTO agents (id, user_id, session_id, workspace_id, role, status, metadata, parent_agent_id, created_at) VALUES
               ('other', '{BOB}', '{0}', '{PROJECT}', 'general', 'failed', '{{\"root\":true}}', NULL, '2026-01-02T05:00:00Z'),
               ('brief', '{ALICE}', '{0}', '{PROJECT}', 'general', 'failed', '{{\"root\":true,\"companionBriefing\":true}}', NULL, '2026-01-02T05:00:00Z'),
               ('child', '{ALICE}', '{0}', '{PROJECT}', 'coder', 'failed', '{{\"root\":false}}', 'run-2-1', '2026-01-02T05:00:00Z')",
            id(2)
        ),
    )
    .await;

    let ids = |body: &Value| {
        let mut ids: Vec<String> = body["threads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    let project = threads(&app, PROJECT).await;
    assert_eq!(ids(&project), [id(1), id(2)], "{project}");
    assert_eq!(group(&project, 2), "idle");
    assert_eq!(ids(&threads(&app, HOME).await), [id(3), id(4), id(8)]);
    let (_, bobs) = send(&app, "GET", THREADS, "bob", BOBS, None).await;
    assert_eq!(ids(&bobs), [id(5), id(6)]);

    // Bob names Alice's workspace and gets his own default one. Alice asks in
    // a shared space.
    let (status, body) = send(&app, "GET", THREADS, "bob", PROJECT, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), [id(5), id(6)], "{body}");
    // A space has no Companion: such a request means the default workspace.
    assert_eq!(ids(&threads(&app, SPACE).await), [id(3), id(4), id(8)]);
    let (status, _) = send(&app, "GET", THREADS, "nobody", PROJECT, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // A chat its goal let go is a thread again once it is used.
    exec(
        &pool,
        "UPDATE companion_session_links SET active = false, released_at = '2026-01-02T02:00:00Z'",
    )
    .await;
    assert_eq!(ids(&threads(&app, PROJECT).await), [id(1), id(2)]);
    exec(&pool, "DELETE FROM companion_goals WHERE title = 'Goal 3'").await;
    goal(&pool, 20, ALICE, PROJECT, "cancelled").await;
    chat(&pool, 21, ALICE, PROJECT, "active").await;
    link(&pool, 20, 21, "").await;
    exec(
        &pool,
        "UPDATE companion_session_links SET active = false, released_at = '2026-01-02T02:00:00Z'",
    )
    .await;
    assert!(thread(&threads(&app, PROJECT).await, 21).is_none());
    run(&pool, 21, "running", 3).await;
    assert_eq!(group(&threads(&app, PROJECT).await, 21), "working");

    // Work that began in the goal and ended after it, badly: a run, and a
    // pipeline.
    for n in [22, 23, 24] {
        chat(&pool, n, ALICE, PROJECT, "active").await;
        link(&pool, 20, n, "").await;
    }
    run(&pool, 22, "failed", 1).await;
    pipeline(&pool, 23, 23, "failed", 1).await;
    run(&pool, 24, "failed", 1).await;
    exec(
        &pool,
        &format!(
            "UPDATE companion_session_links SET active = false, released_at = '2026-01-02T01:10:00Z';
             UPDATE companion_session_links SET released_at = '2026-01-02T02:00:00Z' WHERE session_id = '{}'",
            id(24)
        ),
    )
    .await;
    let body = threads(&app, PROJECT).await;
    assert_eq!(
        (group(&body, 22), group(&body, 23)),
        ("needs_you", "needs_you")
    );
    assert!(thread(&body, 24).is_none(), "ended before the release");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_is_limited_with_urgent_threads_first() {
    let (_pg, pool, app) = setup().await;
    for n in 1..=4 {
        linked(&pool, n, "active").await;
        chat(&pool, 10 + n, ALICE, PROJECT, "active").await;
    }
    // The oldest of both kinds asks something.
    exec(
        &pool,
        &format!(
            "UPDATE companion_goals SET updated_at = '2025-01-01' WHERE id = '{}';
             UPDATE sessions SET updated_at = '2025-01-01' WHERE id = '{}'",
            id(1),
            id(11)
        ),
    )
    .await;
    permission_request(&pool, 1).await;
    permission_request(&pool, 11).await;
    let limited = format!("{THREADS}?limit=2");
    let (status, body) = send(&app, "GET", &limited, "alice", PROJECT, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["threads"].as_array().unwrap().len(), 4, "{body}");
    assert_eq!(
        (&body["total"], &body["limit"]),
        (&json!(8), &json!(2)),
        "{body}"
    );
    assert_eq!(
        (group(&body, 1), group(&body, 11)),
        ("needs_you", "needs_you")
    );
    for bad in ["0", "201", "x"] {
        let uri = format!("{THREADS}?limit={bad}");
        let (status, _) = send(&app, "GET", &uri, "alice", PROJECT, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    // A plan that cannot be read is said, and hides nothing.
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET metadata = '{{\"workPlan\":{{\"current\":7}}}}' WHERE id = '{}'",
            id(12)
        ),
    )
    .await;
    let body = threads(&app, PROJECT).await;
    assert_eq!(body["warnings"], json!(["Plan unavailable for Chat 12."]));
    assert_eq!(group(&body, 12), "idle");
}

/// The desk reads a session's state through the same code as the threads.
/// Recorded from the desk as it was before that: its answer must not change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_desk_answers_as_it_did_before_the_threads() {
    let (_pg, pool, app) = setup().await;
    let seeds: [(u32, &str, Option<&str>, Option<&str>); 14] = [
        (1, "paused", Some("running"), None),
        (2, "active", Some("running"), Some("awaiting_approval")),
        (3, "active", Some("completed"), Some("paused")),
        (4, "active", Some("failed"), Some("stopped")),
        (5, "active", Some("completed"), Some("failed")),
        (6, "failed", None, None),
        (7, "active", Some("failed"), None),
        (8, "active", Some("running"), None),
        (9, "active", None, Some("running")),
        (10, "active", Some("stopped"), Some("completed")),
        (11, "active", Some("completed"), None),
        (12, "completed", None, None),
        (13, "active", None, None),
        (14, "active", Some("completed"), None),
    ];
    for (n, session, last, held) in seeds {
        chat(&pool, n, ALICE, PROJECT, session).await;
        if let Some(status) = last {
            run(&pool, n, status, 1).await;
        }
        if let Some(status) = held {
            pipeline(&pool, n, n, status, 1).await;
            let steps = [
                step("done", "First"),
                step("working", "Second"),
                step("pending", "Third"),
            ];
            plan(&pool, n, Some(n), &steps).await;
        }
    }
    plan(&pool, 7, None, &[step("blocked", "Needs a login")]).await;
    // A plan that names a pipeline that is gone.
    plan(&pool, 14, Some(99), &[step("pending", "Later")]).await;
    permission_request(&pool, 13).await;

    let (status, mut body) = send(&app, "GET", "/api/sessions/desk", "alice", PROJECT, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["observedAt"].is_string());
    body["observedAt"] = json!("now");
    // Equal ranks and times have no order of their own.
    body["sessions"]
        .as_array_mut()
        .unwrap()
        .sort_by_key(|s| s["id"].as_str().unwrap().to_owned());
    let text = format!("{}\n", serde_json::to_string_pretty(&body).unwrap());
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/desk.json");
    if std::env::var_os("RECORD_DESK").is_some() {
        std::fs::write(file, &text).unwrap();
    }
    assert_eq!(text, std::fs::read_to_string(file).unwrap());
}
