//! `GET /api/companion/threads` and `POST …/{id}/reviewed` (the project
//! home) against a throwaway Postgres: every group and which one wins, what
//! is a thread, isolation of users and workspaces, and the desk's answer,
//! which shares the reading of a session's state and must not change.
//! `GET /api/me/workspaces/overview` counts the same groups; every list read
//! here through `threads` is compared with it. Then which workspace a session
//! is in, and the names that requests and notifications carry.
//! Needs Docker; the container is removed on drop.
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
use octipus_security::tokens::{hash_api_token, session_cache_key};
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
const OVERVIEW: &str = "/api/me/workspaces/overview";
const NEEDS_YOU: &str = "/api/me/needs-you";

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
             VALUES ('{0}', '{user}', '{workspace}', '{0}', 'Goal {n}', 'r', 'o', '[\"c\"]', '{state}',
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
    let (pg, pool, state) = setup_state().await;
    (pg, pool, router(state))
}

/// [`setup`], with the state that the dispatcher ticks on.
async fn setup_state() -> (common::Pg, PgPool, Arc<AppState>) {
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
    let state = AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        Env::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    ));
    (pg, pool, Arc::new(state))
}

async fn threads(app: &Router, workspace: &str) -> Value {
    let (status, body) = send(app, "GET", THREADS, "alice", workspace, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    counts_match(app, "alice").await;
    body
}

/// What the switcher says of each workspace, by id, asked from `from`.
async fn overview(app: &Router, who: &str, from: &str) -> Vec<Value> {
    let (status, body) = send(app, "GET", OVERVIEW, who, from, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["workspaces"].as_array().unwrap().clone()
}

/// The overview's counts are the sizes of the groups in each workspace, and
/// the one Needs you list is those groups together.
async fn counts_match(app: &Router, who: &str) {
    let (status, needs) = send(app, "GET", NEEDS_YOU, who, HOME, None).await;
    assert_eq!(status, StatusCode::OK, "{needs}");
    let mut seen = 0;
    for w in overview(app, who, HOME).await {
        if w["kind"] == "shared" {
            continue;
        }
        let uri = format!("{THREADS}?limit=200");
        let (_, body) = send(app, "GET", &uri, who, w["id"].as_str().unwrap(), None).await;
        let all = body["threads"].as_array().unwrap();
        assert_eq!(body["total"], all.len(), "the limit cut the list short");
        let size = |key: &str| all.iter().filter(|t| t["group"] == key).count();
        let ids = |list: &[Value]| {
            let mut ids: Vec<String> = list.iter().map(|t| t["id"].to_string()).collect();
            ids.sort();
            ids
        };
        let mine: Vec<Value> = needs["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["workspaceId"] == w["id"])
            .cloned()
            .collect();
        let waiting: Vec<Value> = all
            .iter()
            .filter(|t| t["group"] == "needs_you")
            .cloned()
            .collect();
        assert_eq!(ids(&mine), ids(&waiting), "{w} {needs}");
        seen += mine.len();
        assert_eq!(
            (&w["needsYou"], &w["working"]),
            (&json!(size("needs_you")), &json!(size("working"))),
            "{w} {body}"
        );
    }
    // Nothing from a space or from another user's workspace.
    assert_eq!(seen, needs["items"].as_array().unwrap().len(), "{needs}");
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
        "Waiting: Companion already works on as many sessions as you allow at once",
        1,
    )
    .await;
    want.push((8, "working")); // queued, before paused
    linked(&pool, 9, "active").await;
    action(
        &pool,
        9,
        "queued",
        "Waiting: Companion already works on as many sessions as you allow at once",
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
            "Waiting: Companion already works on as many sessions as you allow at once"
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

    // Bob names Alice's workspace: not there for him. Alice asks in a shared
    // space.
    let (status, body) = send(&app, "GET", THREADS, "bob", PROJECT, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "workspace_denied", "{body}");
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

/// The same mix of threads in three workspaces of Alice, and Bob's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // one database and what two users see of it
async fn the_overview_counts_every_workspace_and_only_ones_own() {
    const EMPTY: &str = "aaaaaaaa-0000-4000-8000-0000000000e0";
    const GONE: &str = "aaaaaaaa-0000-4000-8000-0000000000e1";
    const LEFT: &str = "aaaaaaaa-0000-4000-8000-0000000000fe";
    const CLOSED: &str = "aaaaaaaa-0000-4000-8000-0000000000fd";

    let (_pg, pool, app) = setup().await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind, archived_at) VALUES
               ('{EMPTY}', '{ALICE}', 'empty', 'Empty', 'e', 'personal', NULL),
               ('{GONE}', '{ALICE}', 'gone', 'Gone', 'g', 'personal', now());
             INSERT INTO workspaces (id, slug, name, files_dir, kind, archived_at) VALUES
               ('{LEFT}', 'left', 'Bobs secret space', 'left', 'shared', NULL),
               ('{CLOSED}', 'closed', 'Closed', 'closed', 'shared', now());
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
               ('{LEFT}', '{BOB}', 'owner'), ('{CLOSED}', '{ALICE}', 'owner');"
        ),
    )
    .await;
    for (from, user, ws) in [
        (100, ALICE, HOME),
        (200, ALICE, PROJECT),
        (300, ALICE, GONE),
        (400, BOB, BOBS),
    ] {
        // Needs you: a decision, a blocked plan, a failed run. Working: a run,
        // a queued instruction, a pipeline. The others: review and idle.
        goal(&pool, from, user, ws, "needs_decision").await;
        for n in from + 1..=from + 8 {
            chat(&pool, n, user, ws, "active").await;
        }
        plan(&pool, from + 1, None, &[step("blocked", "Needs a login")]).await;
        run(&pool, from + 2, "failed", 1).await;
        run(&pool, from + 3, "running", 1).await;
        goal(&pool, from + 4, user, ws, "active").await;
        link(&pool, from + 4, from + 4, "").await;
        action(&pool, from + 4, "queued", "", 1).await;
        pipeline(&pool, from + 5, from + 5, "planning", 1).await;
        // An old failure that newer work replaced.
        run(&pool, from + 6, "failed", 1).await;
        run(&pool, from + 6, "completed", 2).await;
        goal(&pool, from + 7, user, ws, "active").await;
        link(&pool, from + 7, from + 7, "").await;
        run(&pool, from + 7, "completed", 1).await;
    }
    // One more in the project, one from before workspaces, and a goal at home
    // whose session is in the project: neither list shows that one's work.
    run(&pool, 208, "failed", 1).await;
    run(&pool, 108, "failed", 1).await;
    chat(&pool, 209, ALICE, PROJECT, "failed").await;
    goal(&pool, 109, ALICE, HOME, "active").await;
    link(&pool, 109, 209, "").await;
    chat(&pool, 500, ALICE, SPACE, "failed").await;
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET workspace_id = NULL WHERE id = '{0}';
             UPDATE agents SET workspace_id = NULL WHERE session_id = '{0}';
             UPDATE sessions SET updated_at = '2026-03-04T05:06:07.089Z' WHERE id = '{1}';
             UPDATE companion_goals SET updated_at = '2026-02-03T00:00:00Z' WHERE id = '{2}'",
            id(108),
            id(206),
            id(107)
        ),
    )
    .await;

    let entry = |id: &str, name: &str, kind: &str, default: bool, counts: [Value; 2], at: Value| {
        let [needs_you, working] = counts;
        json!({ "id": id, "name": name, "kind": kind, "isDefault": default,
            "needsYou": needs_you, "working": working, "lastActivity": at })
    };
    let n = |a: u32, b: u32| [json!(a), json!(b)];
    let mut want = vec![
        entry(
            HOME,
            "Default",
            "personal",
            true,
            n(4, 3),
            json!("2026-02-03T00:00:00.000Z"),
        ),
        entry(
            PROJECT,
            "Project",
            "personal",
            false,
            n(5, 3),
            json!("2026-03-04T05:06:07.089Z"),
        ),
        entry(EMPTY, "Empty", "personal", false, n(0, 0), Value::Null),
        // Threads are personal: unknown for a space, not none.
        entry(
            SPACE,
            "Team",
            "shared",
            false,
            [Value::Null, Value::Null],
            json!("2026-01-02T00:00:00.000Z"),
        ),
    ];
    let by_id = |v: &Value| v["id"].as_str().unwrap().to_owned();
    want.sort_by_key(by_id);
    // The same from every workspace, also from one Alice may not enter.
    for from in [HOME, PROJECT, SPACE, LEFT] {
        let mut got = overview(&app, "alice", from).await;
        got.sort_by_key(by_id);
        assert_eq!(got, want, "from {from}");
    }
    counts_match(&app, "alice").await;
    counts_match(&app, "bob").await;
    let names = |list: Vec<Value>| -> Vec<String> {
        list.iter()
            .map(|w| w["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        names(overview(&app, "bob", BOBS).await),
        ["Default", "Bobs secret space"]
    );

    exec(&pool, "DELETE FROM workspace_members").await;
    let left = names(overview(&app, "alice", HOME).await);
    assert!(!left.contains(&"Team".to_owned()), "{left:?}");
    let (status, _) = send(&app, "GET", OVERVIEW, "nobody", HOME, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(&app, "GET", NEEDS_YOU, "nobody", HOME, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snoozed_or_settled_chat_stops_needing_you_until_it_is_back() {
    let (_pg, pool, app) = setup().await;
    chat(&pool, 1, ALICE, HOME, "active").await;
    run(&pool, 1, "failed", 1).await;
    let uri = format!("/api/sessions/{}", id(1));
    let patch = async |body: Value| send(&app, "PATCH", &uri, "alice", HOME, Some(body)).await;
    assert_eq!(group(&threads(&app, HOME).await, 1), "needs_you");

    let (status, body) = patch(json!({ "settled": true })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["settledAt"].is_string() && body["snoozedUntil"].is_null(),
        "{body}"
    );
    assert_eq!(group(&threads(&app, HOME).await, 1), "done");

    // Snoozing instead; settled and snoozed are never both.
    let (status, body) = patch(json!({ "snoozedUntil": "2099-01-01T08:00:00Z" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["snoozedUntil"], "2099-01-01T08:00:00.000Z");
    assert!(body["settledAt"].is_null(), "{body}");
    assert_eq!(group(&threads(&app, HOME).await, 1), "paused");
    // A question it asks still waits for the owner.
    permission_request(&pool, 1).await;
    assert_eq!(group(&threads(&app, HOME).await, 1), "needs_you");
    exec(&pool, "DELETE FROM permission_requests").await;
    // Its time is up.
    exec(
        &pool,
        "UPDATE sessions SET snoozed_until = now() - interval '1 second'",
    )
    .await;
    assert_eq!(group(&threads(&app, HOME).await, 1), "needs_you");

    let (status, body) = patch(json!({ "settled": true })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    exec(&pool, "UPDATE sessions SET title = 'renamed'").await;
    assert_eq!(group(&threads(&app, HOME).await, 1), "done");
    // A new message ends it.
    // `setup` turns the triggers off to keep the times it wrote.
    exec(
        &pool,
        "ALTER TABLE sessions ENABLE TRIGGER sessions_unsettle",
    )
    .await;
    exec(
        &pool,
        "UPDATE sessions SET message_count = message_count + 1",
    )
    .await;
    assert_eq!(group(&threads(&app, HOME).await, 1), "needs_you");

    for bad in [
        json!({ "snoozedUntil": "2001-01-01T00:00:00Z" }),
        json!({ "snoozedUntil": "tomorrow" }),
        json!({ "settled": "yes" }),
        json!({ "settled": true, "snoozedUntil": "2099-01-01T00:00:00Z" }),
    ] {
        let (status, body) = patch(bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad} {body}");
    }
}

/// What the thread list never shows is no activity either: Companion's own
/// conversation, however it is marked, and the threads of a group chat.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn companions_own_conversation_is_no_activity() {
    let (_pg, pool, app) = setup().await;
    for n in 1..=4 {
        chat(&pool, n, ALICE, PROJECT, "active").await;
    }
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET context = '{{\"companionSupervisor\":true}}' WHERE id = '{}';
             UPDATE sessions SET channel_id = 'companion-controller:x' WHERE id = '{}';
             INSERT INTO companion_settings (user_id, workspace_id, supervisor_session_id) VALUES ('{ALICE}', '{PROJECT}', '{}');
             INSERT INTO group_channels (id, channel_type, channel_id, label, owner_user_id) VALUES ('{SPACE}', 'telegram', '-1', 'G', '{ALICE}');
             UPDATE sessions SET group_channel_id = '{SPACE}' WHERE id = '{}'",
            id(1), id(2), id(3), id(4)
        ),
    )
    .await;
    let last = async || {
        let list = overview(&app, "alice", HOME).await;
        list.iter().find(|w| w["id"] == PROJECT).unwrap()["lastActivity"].clone()
    };
    assert_eq!(last().await, Value::Null);
    chat(&pool, 5, ALICE, PROJECT, "active").await;
    assert_eq!(last().await, "2026-01-02T00:00:00.000Z");
}

/// A room is no sign of life for a member who may not enter it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_room_does_not_show_in_a_spaces_last_activity() {
    let (_pg, pool, app) = setup().await;
    let room = async |n: u32, visibility: &str, at: &str| {
        exec(
            &pool,
            &format!(
                "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, room_visibility, title, updated_at)
                 VALUES ('{}', '{ALICE}', '{SPACE}', 'webchat', 'r{n}', 'room', '{visibility}', 'Room {n}', '{at}')",
                id(n)
            ),
        )
        .await;
    };
    room(1, "space", "2026-01-01").await;
    room(2, "private", "2026-02-01").await;
    room(3, "private", "2026-03-01").await;
    exec(
        &pool,
        &format!(
            "INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{BOB}', 'viewer');
             INSERT INTO room_members (session_id, user_id) VALUES ('{}', '{BOB}'), ('{}', '{ALICE}')",
            id(2),
            id(3)
        ),
    )
    .await;
    let last = async || {
        let list = overview(&app, "bob", BOBS).await;
        let space = list.iter().find(|w| w["id"] == SPACE).unwrap();
        space["lastActivity"].as_str().unwrap()[..7].to_owned()
    };
    assert_eq!(last().await, "2026-02");
    // A guest sees only the rooms named for them.
    exec(
        &pool,
        &format!(
            "UPDATE workspace_members SET role = 'guest', scope = '{{\"rooms\":[\"{}\"],\"folders\":[]}}' WHERE user_id = '{BOB}'",
            id(1)
        ),
    )
    .await;
    assert_eq!(last().await, "2026-01");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_says_its_workspace_only_to_who_may_open_it() {
    let (_pg, pool, app) = setup().await;
    chat(&pool, 1, ALICE, PROJECT, "active").await;
    chat(&pool, 2, ALICE, HOME, "active").await;
    chat(&pool, 3, BOB, BOBS, "active").await;
    chat(&pool, 4, ALICE, SPACE, "active").await;
    exec(
        &pool,
        &format!(
            "UPDATE sessions SET workspace_id = NULL WHERE id = '{}';
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{BOB}', 'viewer');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, room_visibility, title) VALUES
               ('{}', '{ALICE}', '{SPACE}', 'webchat', 'r5', 'room', 'space', 'Open'),
               ('{}', '{ALICE}', '{SPACE}', 'webchat', 'r6', 'room', 'private', 'Closed');
             INSERT INTO room_members (session_id, user_id) VALUES ('{}', '{ALICE}')",
            id(2), id(5), id(6), id(6)
        ),
    )
    .await;
    let ask = async |who: &str, from: &str, session: &str| {
        let uri = format!("/api/me/sessions/{session}/workspace");
        send(&app, "GET", &uri, who, from, None).await
    };
    for (who, from, n, kind, ws) in [
        // Whichever workspace the request itself is in.
        (
            "alice",
            HOME,
            1,
            "chat",
            (PROJECT, "Project", "personal", false),
        ),
        (
            "alice",
            SPACE,
            1,
            "chat",
            (PROJECT, "Project", "personal", false),
        ),
        (
            "alice",
            PROJECT,
            2,
            "chat",
            (HOME, "Default", "personal", true),
        ),
        ("alice", HOME, 4, "chat", (SPACE, "Team", "shared", false)),
        ("alice", HOME, 6, "room", (SPACE, "Team", "shared", false)),
        ("bob", BOBS, 5, "room", (SPACE, "Team", "shared", false)),
    ] {
        let (status, body) = ask(who, from, &id(n)).await;
        let (ws, name, kind_of, default) = ws;
        assert_eq!(
            (status, body),
            (
                StatusCode::OK,
                json!({ "sessionId": id(n), "sessionKind": kind,
                    "workspace": { "id": ws, "name": name, "kind": kind_of, "isDefault": default } })
            ),
            "{who} {n}"
        );
    }
    let refused = (
        StatusCode::NOT_FOUND,
        json!({ "error": "Session not found" }),
    );
    for (who, session) in [
        // Another user's, also for an administrator.
        ("alice", id(3)),
        ("bob", id(1)),
        // From before workspaces, and another member's in a shared space.
        ("bob", id(2)),
        ("bob", id(4)),
        // A private room of the space.
        ("bob", id(6)),
        ("alice", id(99)),
        ("alice", "not-an-id".into()),
        ("alice", "%27".into()),
        ("alice", "%20".into()),
        (
            "alice",
            format!("{{{}}}", id(1))
                .replace('{', "%7B")
                .replace('}', "%7D"),
        ),
    ] {
        assert_eq!(ask(who, HOME, &session).await, refused, "{who} {session}");
    }
    // Who left the space no longer learns where its sessions are.
    exec(&pool, "DELETE FROM workspace_members").await;
    for (who, n) in [("bob", 5), ("alice", 4), ("alice", 6)] {
        assert_eq!(ask(who, SPACE, &id(n)).await, refused, "{who} {n}");
    }
    assert_eq!(
        ask("nobody", HOME, &id(1)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

/// An API token reads the overview as it reads the threads, and one for
/// chatting may still find out where its session is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_tokens_need_a_reading_scope() {
    let (_pg, pool, app) = setup().await;
    chat(&pool, 1, ALICE, PROJECT, "active").await;
    let session = format!("/api/me/sessions/{}/workspace", id(1));
    for (n, scope, overview, place) in [
        ("a", "api:read", 200, 200),
        ("b", "api:admin", 200, 200),
        ("c", "api:chat", 403, 200),
        ("d", "api:other", 403, 403),
    ] {
        let token = format!("octi_{}", n.repeat(43));
        exec(
            &pool,
            &format!(
                "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes)
                 VALUES ('{ALICE}', '{scope}', '{}', 'octi_{n}', '{{{scope}}}')",
                hash_api_token(&token)
            ),
        )
        .await;
        for (uri, want) in [(OVERVIEW, overview), (&session, place)] {
            let (status, body) = send(&app, "GET", uri, &token, HOME, None).await;
            assert_eq!(status.as_u16(), want, "{scope} {uri} {body}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_and_notifications_name_their_workspace() {
    let (_pg, pool, app) = setup().await;
    chat(&pool, 1, ALICE, PROJECT, "active").await;
    chat(&pool, 2, BOB, BOBS, "active").await;
    pipeline(&pool, 3, 1, "running", 1).await;
    permission_request(&pool, 1).await;
    let (status, body) = send(
        &app,
        "GET",
        "/api/permission-requests/pending",
        "alice",
        HOME,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let request = &body["requests"][0];
    assert_eq!(
        (&request["workspaceId"], &request["workspaceName"]),
        (&json!(PROJECT), &json!("Project")),
        "{body}"
    );

    exec(
        &pool,
        &format!(
            "INSERT INTO notifications (user_id, workspace_id, type, title, metadata) VALUES
               ('{ALICE}', NULL, 'approval_required', 'asks', '{{\"sessionId\":\"{0}\"}}'),
               ('{ALICE}', NULL, 'pipeline_complete', 'ran', '{{\"pipelineId\":\"{2}\"}}'),
               ('{ALICE}', NULL, 'approval_required', 'foreign', '{{\"sessionId\":\"{1}\"}}'),
               ('{ALICE}', NULL, 'budget', 'global', '{{\"sessionId\":\"x\"}}'),
               ('{ALICE}', '{PROJECT}', 'companion', 'project', '{{}}'),
               ('{ALICE}', '{HOME}', 'companion', 'home', '{{}}'),
               ('{ALICE}', '{SPACE}', 'mention', 'space', '{{}}'),
               ('{BOB}', '{BOBS}', 'companion', 'bobs', '{{}}')",
            id(1),
            id(2),
            id(3)
        ),
    )
    .await;
    let inbox = async |from: &str, query: &str| {
        let uri = format!("/api/notifications{query}");
        let (status, body) = send(&app, "GET", &uri, "alice", from, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut rows: Vec<(String, Value, Value)> = body["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                let title = n["title"].as_str().unwrap().to_owned();
                (title, n["workspaceId"].clone(), n["workspaceName"].clone())
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(body["unreadCount"], rows.len());
        rows
    };
    let row = |title: &str, ws: Option<(&str, &str)>| {
        let named = ws.map_or((Value::Null, Value::Null), |(id, name)| {
            (json!(id), json!(name))
        });
        (title.to_owned(), named.0, named.1)
    };
    let project = Some((PROJECT, "Project"));
    let everywhere = [
        row("asks", project),
        row("foreign", None),
        row("global", None),
        row("home", Some((HOME, "Default"))),
        row("project", project),
        row("ran", project),
        row("space", Some((SPACE, "Team"))),
    ];
    // One workspace shows its own and those of none, as before.
    let at_home: Vec<_> = everywhere
        .iter()
        .filter(|r| r.0 != "project" && r.0 != "space")
        .cloned()
        .collect();
    assert_eq!(inbox(HOME, "").await, at_home);
    for from in [HOME, SPACE] {
        assert_eq!(inbox(from, "?workspace=all").await, everywhere);
    }
    exec(&pool, "DELETE FROM workspace_members").await;
    assert_eq!(inbox(HOME, "?workspace=all").await, everywhere[..6]);
    let uri = format!("/api/notifications?workspace={PROJECT}");
    let (status, _) = send(&app, "GET", &uri, "alice", HOME, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// `?workspace=all` marks what `GET ?workspace=all` lists, and no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications_of_every_workspace_are_marked_read() {
    const LEFT: &str = "aaaaaaaa-0000-4000-8000-0000000000fe";
    let (_pg, pool, app) = setup().await;
    let rows = [
        (1, ALICE, "NULL".to_owned()),
        (2, ALICE, format!("'{HOME}'")),
        (3, ALICE, format!("'{PROJECT}'")),
        (4, ALICE, format!("'{SPACE}'")),
        (5, ALICE, format!("'{LEFT}'")),
        (6, BOB, "NULL".to_owned()),
        (7, BOB, format!("'{BOBS}'")),
    ];
    exec(
        &pool,
        &format!("INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{LEFT}', 'left', 'Left', 'left', 'shared')"),
    )
    .await;
    for (n, user, workspace) in &rows {
        exec(
            &pool,
            &format!(
                "INSERT INTO notifications (id, user_id, workspace_id, type, title) VALUES ('{}', '{user}', {workspace}, 'companion', '{n}')",
                id(*n)
            ),
        )
        .await;
    }
    // Which rows are read, then none again.
    let read = async || {
        let read: Vec<String> =
            sqlx::query_scalar("SELECT title FROM notifications WHERE read ORDER BY title")
                .fetch_all(&pool)
                .await
                .unwrap();
        exec(&pool, "UPDATE notifications SET read = false").await;
        read.concat()
    };
    let post = async |uri: &str| send(&app, "POST", uri, "alice", HOME, None).await;
    let done = |ok: bool| (StatusCode::OK, json!({ "success": ok }));
    // Alice is an administrator: without the parameter she may mark a row of
    // anybody by its id, as before, but not one of another workspace.
    for (query, marked) in [("", "126"), ("?workspace=all", "1234")] {
        let mut one_by_one = String::new();
        for (n, ..) in &rows {
            let uri = format!("/api/notifications/{}/read{query}", id(*n));
            let answer = post(&uri).await;
            let now = read().await;
            assert_eq!(answer, done(!now.is_empty()), "{uri}");
            one_by_one += &now;
        }
        assert_eq!(one_by_one, marked, "{query}");
    }
    for (query, marked) in [("", "12"), ("?workspace=all", "1234")] {
        let answer = post(&format!("/api/notifications/read-all{query}")).await;
        assert_eq!(answer, done(true));
        assert_eq!(read().await, marked, "{query}");
    }
    for path in [format!("{}/read", id(1)), "read-all".to_owned()] {
        let uri = format!("/api/notifications/{path}?workspace={PROJECT}");
        assert_eq!(post(&uri).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(read().await, "");
    }
}

/// The status of the only action of goal `n` with the message `message`.
async fn action_status(pool: &PgPool, n: u32, message: &str) -> String {
    sqlx::query_scalar(
        "SELECT status FROM companion_actions WHERE goal_id = $1::uuid AND message = $2",
    )
    .bind(id(n))
    .bind(message)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// An action whose receipt was lost holds its place for the owner to look at
/// it, but not once its goal has ended: also in rows from before this rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_goals_lost_receipt_holds_nothing_back() {
    let (_pg, pool, state) = setup_state().await;
    let app = router(Arc::clone(&state));
    linked(&pool, 1, "cancelled").await;
    action(&pool, 1, "unknown", "", 1).await;
    linked(&pool, 2, "completed").await;
    action(&pool, 2, "running", "", 1).await;
    exec(
        &pool,
        "UPDATE companion_actions SET lease_token = gen_random_uuid(), lease_until = now() - interval '1 minute' WHERE status = 'running'",
    )
    .await;
    // An open goal's lost receipt still waits for a look.
    linked(&pool, 3, "active").await;
    action(&pool, 3, "unknown", "", 1).await;
    let busy = async || {
        let uri = format!("/api/me/workspaces/{PROJECT}/transfer");
        let body = json!({ "recipientUserId": BOB });
        send(&app, "POST", &uri, "alice", HOME, Some(body)).await.1["code"] == "workspace_busy"
    };
    assert!(busy().await, "the open goal's work is unresolved");
    exec(&pool, "UPDATE companion_actions SET status = 'failed' WHERE goal_id = 'cccccccc-0000-4000-8000-000000000003'").await;
    // A goal that ended while its agent really works on.
    linked(&pool, 4, "cancelled").await;
    action(&pool, 4, "unknown", "", 1).await;
    exec(
        &pool,
        "UPDATE companion_session_links SET active = false, released_at = now() WHERE goal_id IN (SELECT id FROM companion_goals WHERE state IN ('cancelled', 'completed'))",
    )
    .await;
    run(&pool, 4, "running", 1).await;
    assert!(busy().await, "an agent works");

    // Two goals wait: one in its own session, one in the cancelled goal's.
    linked(&pool, 5, "active").await;
    goal(&pool, 6, ALICE, PROJECT, "active").await;
    link(&pool, 6, 1, "").await;
    for (goal, session) in [(5, 5), (6, 1)] {
        exec(
            &pool,
            &format!(
                "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message) VALUES ('{}', gen_random_uuid(), '{}', 'message_session', 'next')",
                id(goal),
                id(session)
            ),
        )
        .await;
    }
    // Two sessions at once by default: the agent's, and one of these.
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(action_status(&pool, 1, "m").await, "cancelled");
    assert_eq!(action_status(&pool, 2, "m").await, "cancelled");
    assert_eq!(
        action_status(&pool, 4, "m").await,
        "unknown",
        "still at work"
    );
    let waits: Vec<String> = sqlx::query_scalar(
        "SELECT result FROM companion_actions WHERE message = 'next' AND status = 'queued'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        waits,
        ["Waiting: Companion already works on as many sessions as you allow at once"]
    );
    exec(&pool, "UPDATE agents SET status = 'completed'").await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(action_status(&pool, 4, "m").await, "cancelled");
    // Taken up; without a model their turns fail.
    for n in [5, 6] {
        let mut status = String::new();
        for _ in 0..200 {
            octipus_api::companion_dispatch::tick(&state).await.unwrap();
            status = action_status(&pool, n, "next").await;
            if status == "failed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(status, "failed", "{n}");
    }
    exec(
        &pool,
        "UPDATE companion_actions SET status = 'unknown' WHERE message = 'next'",
    )
    .await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(
        action_status(&pool, 5, "next").await,
        "unknown",
        "open: kept"
    );
    assert!(busy().await);
    exec(&pool, "UPDATE companion_goals SET state = 'cancelled'").await;
    // Before the next tick as well.
    assert!(!busy().await);
}

// ── light threads ────────────────────────────────────────────────────────

fn key(n: u32) -> String {
    format!("eeeeeeee-0000-4000-8000-{n:012}")
}

fn fix_login(n: u32) -> Value {
    json!({ "requestKey": key(n), "title": "Fix the login", "request": "The login fails with a long password." })
}

async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, "POST", uri, "alice", PROJECT, Some(body)).await
}

/// A light thread, and its session with the queued work taken as done.
async fn light(pool: &PgPool, app: &Router, n: u32) -> (String, String) {
    let (status, made) = post(app, THREADS, fix_login(n)).await;
    assert_eq!(status, StatusCode::OK, "{made}");
    let goal = made["id"].as_str().unwrap().to_owned();
    exec(
        pool,
        &format!("UPDATE companion_actions SET status = 'completed' WHERE goal_id = '{goal}'"),
    )
    .await;
    (goal, made["sessionId"].as_str().unwrap().to_owned())
}

/// A root run of a light thread's session that starts now or `minutes` later.
async fn light_run(pool: &PgPool, session: &str, name: &str, status: &str, minutes: i32) {
    let ended = if status == "running" {
        "NULL"
    } else {
        "created"
    };
    exec(
        pool,
        &format!(
            "INSERT INTO agents (id, user_id, session_id, workspace_id, role, status, metadata, created_at, completed_at)
             SELECT '{name}', s.user_id::text, s.id, s.workspace_id, 'general', '{status}', '{{\"root\":true}}', created, {ended}
               FROM sessions s, (SELECT now() + interval '{minutes} minutes' AS created) t WHERE s.id = '{session}'"
        ),
    )
    .await;
}

async fn find(app: &Router, id: &str) -> Option<Value> {
    let body = threads(app, PROJECT).await;
    let all = body["threads"].as_array().unwrap();
    all.iter().find(|t| t["id"] == id).cloned()
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::too_many_lines)] // One request, everything it makes and refuses.
async fn the_owner_starts_a_thread_once_per_request_key() {
    let (_pg, pool, app) = setup().await;
    // Supervision was never set up; the same request arrives six times at once.
    let same = (0..6).map(|_| post(&app, THREADS, fix_login(1)));
    let answers = futures_util::future::join_all(same).await;
    for (status, body) in &answers {
        assert_eq!((*status, body), (StatusCode::OK, &answers[0].1));
    }
    let made = &answers[0].1;
    let mut keys: Vec<&String> = made.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        ["actionId", "id", "revision", "sessionId", "state", "title"]
    );
    assert_eq!(
        (&made["title"], &made["state"], &made["revision"]),
        (&json!("Fix the login"), &json!("active"), &json!(1))
    );
    for sql in [
        "SELECT count(*) FROM companion_goals",
        "SELECT count(*) FROM sessions",
        "SELECT count(*) FROM companion_session_links",
        "SELECT count(*) FROM companion_actions",
    ] {
        assert_eq!(count(&pool, sql).await, 1, "{sql}");
    }
    let (goal, link, action, session): (Value, Value, Value, Value) = {
        let rows: (String, String, String, String) = sqlx::query_as(
            "SELECT to_jsonb(g)::text, to_jsonb(l)::text, to_jsonb(a)::text, to_jsonb(s)::text FROM companion_goals g
               JOIN companion_session_links l ON l.goal_id = g.id JOIN companion_actions a ON a.goal_id = g.id
               JOIN sessions s ON s.id = l.session_id AND s.id = a.session_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let read = |t: &str| serde_json::from_str(t).unwrap();
        (read(&rows.0), read(&rows.1), read(&rows.2), read(&rows.3))
    };
    assert_eq!(
        (
            &goal["kind"],
            &goal["outcome"],
            &goal["acceptance_criteria"],
            &goal["token_budget"]
        ),
        (&json!("thread"), &json!(""), &json!([]), &Value::Null)
    );
    // The owner's words that later background work may quote.
    assert_eq!(
        goal["owner_inputs"][0]["text"],
        "The login fails with a long password."
    );
    assert_eq!(goal["owner_inputs"][0]["origin"], "form");
    assert_eq!(
        (&link["purpose"], &link["ownership"], &link["origin"]),
        (&json!("Fix the login"), &json!("owner"), &json!("created"))
    );
    assert_eq!(
        (
            &action["kind"],
            &action["status"],
            &action["authority_revision"]
        ),
        (&json!("start_session"), &json!("queued"), &Value::Null)
    );
    let message = action["message"].as_str().unwrap();
    assert!(message.starts_with(
        "Companion thread: Fix the login\n\nThe login fails with a long password.\n\n"
    ));
    assert!(
        !message.contains("outcome") && !message.contains("criteria"),
        "{message}"
    );
    // Kept while the thread is open, but not on top of the session list.
    assert_eq!(session["pinned"], false);
    let listed = find(&app, goal["id"].as_str().unwrap()).await.unwrap();
    assert_eq!(
        (
            &listed["kind"],
            &listed["group"],
            &listed["queued"],
            &listed["activity"]
        ),
        (
            &json!("thread"),
            &json!("working"),
            &json!(true),
            &json!("Waiting to start")
        )
    );

    // The goal's own page tells the kinds apart as well.
    let mut full = fix_login(8);
    full["outcome"] = json!("It works");
    full["acceptanceCriteria"] = json!(["Tested"]);
    let (status, full) = post(&app, "/api/companion/goals", full).await;
    assert_eq!((status, &full["kind"]), (StatusCode::OK, &json!("goal")));
    let goals = "/api/companion/goals";
    let (_, list) = send(&app, "GET", goals, "alice", PROJECT, None).await;
    for (id, kind) in [(&goal["id"], "thread"), (&full["id"], "goal")] {
        let listed = list["goals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["id"] == *id);
        assert_eq!(listed.unwrap()["kind"], kind, "{list}");
        let uri = format!("{goals}/{}", id.as_str().unwrap());
        let (_, detail) = send(&app, "GET", &uri, "alice", PROJECT, None).await;
        assert_eq!(detail["goal"]["kind"], kind, "{detail}");
    }
    exec(&pool, "DELETE FROM companion_goals WHERE kind = 'goal'").await;

    // The same key for something else, here or as a full goal.
    let mut other = fix_login(1);
    other["request"] = json!("Something else");
    let (status, body) = post(&app, THREADS, other).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::CONFLICT, &json!("conflict"))
    );
    let mut elsewhere = fix_login(1);
    elsewhere["projectPath"] = json!(".");
    let (status, body) = post(&app, THREADS, elsewhere).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    let mut full = fix_login(1);
    full["outcome"] = json!("It works");
    full["acceptanceCriteria"] = json!(["Tested"]);
    let (status, _) = post(&app, "/api/companion/goals", full).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // What is not a thread request.
    for (field, value) in [
        ("requestKey", json!("x")),
        ("title", json!("  ")),
        ("title", json!("x".repeat(201))),
        ("request", json!("")),
        ("request", json!("x".repeat(20_001))),
        ("tokenBudget", json!(5000)),
        ("outcome", json!("Done")),
    ] {
        let mut bad = fix_login(2);
        bad[field] = value;
        let (status, body) = post(&app, THREADS, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
        assert_eq!(body["error"], "Invalid Companion request");
    }
    // A folder that is not the owner's.
    let mut outside = fix_login(3);
    outside["projectPath"] = json!("/etc");
    let (status, body) = post(&app, THREADS, outside).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::FORBIDDEN, &json!("scope_unavailable"))
    );
    assert_eq!(
        count(&pool, "SELECT count(*) FROM companion_goals").await,
        1
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM sessions").await, 1);
    // A space has no Companion: the default workspace gets the thread.
    let (status, body) = send(&app, "POST", THREADS, "alice", SPACE, Some(fix_login(4))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let places: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT workspace_id::text FROM (SELECT workspace_id, id FROM companion_goals
           UNION ALL SELECT workspace_id, id FROM sessions) x WHERE id IN ($1::uuid, $2::uuid)",
    )
    .bind(body["id"].as_str())
    .bind(body["sessionId"].as_str())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(places, [HOME]);

    // Autonomy observe does not hold back the owner's own button.
    exec(&pool, &format!("INSERT INTO companion_settings (user_id, workspace_id, enabled, autonomy) VALUES ('{ALICE}', '{PROJECT}', true, 'observe')")).await;
    let (status, body) = post(&app, THREADS, fix_login(5)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // One rule after the other on one database.
async fn only_the_owner_marks_a_thread_done_and_not_unseen_work() {
    let (_pg, pool, app) = setup().await;
    let (thread, session) = light(&pool, &app, 1).await;
    let act = |what: &str| format!("{THREADS}/{thread}/{what}");
    let refused = async |body: Value, why: &str| {
        let (status, answer) = post(&app, &act("done"), body).await;
        assert_eq!(
            (status, &answer["code"]),
            (StatusCode::CONFLICT, &json!("conflict"))
        );
        assert!(answer["error"].as_str().unwrap().contains(why), "{answer}");
    };

    // Completing it as a goal says who may, with evidence or without.
    for evidence in [
        None,
        Some(json!([{ "criterionIndex": 0, "evidenceId": key(9), "summary": "s" }])),
    ] {
        let mut body = json!({ "expectedRevision": 1, "state": "completed" });
        if let Some(e) = evidence {
            body["evidence"] = e;
        }
        let uri = format!("/api/companion/goals/{thread}");
        let (status, answer) = send(&app, "PATCH", &uri, "alice", PROJECT, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert!(
            answer["error"]
                .as_str()
                .unwrap()
                .contains("only its owner marks it done"),
            "{answer}"
        );
    }
    let uri = format!("/api/companion/goals/{thread}");
    let budget = json!({ "expectedRevision": 1, "tokenBudget": 5000 });
    let (status, answer) = send(&app, "PATCH", &uri, "alice", PROJECT, Some(budget)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");

    // Unfinished work.
    for status in ["queued", "running", "unknown"] {
        exec(
            &pool,
            &format!("UPDATE companion_actions SET status = '{status}', updated_at = now()"),
        )
        .await;
        let why = if status == "unknown" {
            "interrupted"
        } else {
            "queued, running"
        };
        refused(json!({ "through": null }), why).await;
    }
    exec(&pool, "UPDATE companion_actions SET status = 'completed'").await;
    light_run(&pool, &session, "first", "running", 0).await;
    refused(json!({ "through": null }), "queued, running").await;
    exec(
        &pool,
        "UPDATE agents SET status = 'completed', completed_at = now()",
    )
    .await;
    exec(
        &pool,
        &format!(
            "INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status)
             SELECT '{}', 'r', id, user_id, workspace_id, 'P', 'general', 'awaiting_approval' FROM sessions WHERE id = '{session}'",
            key(8)
        ),
    )
    .await;
    refused(json!({ "through": null }), "queued, running").await;
    exec(&pool, "DELETE FROM pipelines").await;

    // A finished run is ready for review, never done; `reviewed` works too.
    let seen = find(&app, &thread).await.unwrap();
    assert_eq!(seen["group"], "review", "{seen}");
    refused(json!({ "through": null }), "newer work").await;
    let saw = json!({ "through": seen["finishedAt"] });
    let (status, _) = post(&app, &act("reviewed"), saw.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(find(&app, &thread).await.unwrap()["group"], "idle");

    // A run that finished since the owner looked, and one that failed since.
    light_run(&pool, &session, "second", "completed", 1).await;
    refused(saw.clone(), "newer work").await;
    light_run(&pool, &session, "third", "failed", 2).await;
    refused(saw, "newer work").await;
    let now = find(&app, &thread).await.unwrap();
    assert_eq!(
        (&now["group"], &now["finishedAt"]),
        (&json!("needs_you"), &Value::Null)
    );

    // `through` is required and a time or null.
    for body in [
        json!({}),
        json!({ "through": "yesterday" }),
        json!({ "through": 5 }),
    ] {
        let (status, _) = post(&app, &act("done"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Another user, another workspace, a chat.
    for (who, ws) in [("bob", BOBS), ("alice", HOME)] {
        for what in ["done", "cancel", "promote"] {
            let body = json!({ "through": null });
            let body = if what == "promote" {
                json!({ "outcome": "o", "acceptanceCriteria": ["c"] })
            } else {
                body
            };
            let (status, _) = send(&app, "POST", &act(what), who, ws, Some(body)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{who} {what}");
        }
    }
    chat(&pool, 5, ALICE, PROJECT, "active").await;
    let (status, answer) = post(
        &app,
        &format!("{THREADS}/{}/done", id(5)),
        json!({ "through": null }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(answer["error"].as_str().unwrap().contains("A chat cannot"));

    // Those runs lie in the past from here on.
    exec(&pool, "UPDATE agents SET created_at = created_at - interval '1 hour', completed_at = completed_at - interval '1 hour'").await;
    // The failed run was seen: done from here, also twice.
    for _ in 0..2 {
        let (status, answer) = post(&app, &act("done"), json!({ "through": null })).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(
            (&answer["state"], &answer["revision"], &answer["kind"]),
            (&json!("completed"), &json!(2), &json!("thread"))
        );
    }
    let ended = find(&app, &thread).await.unwrap();
    assert_eq!(
        (&ended["group"], &ended["activity"]),
        (&json!("done"), &json!("You marked this thread done."))
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM companion_session_links WHERE active"
        )
        .await,
        0
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM companion_goals WHERE completed_at IS NOT NULL"
        )
        .await,
        1
    );
    let (status, _) = post(&app, &act("cancel"), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post(
        &app,
        &act("promote"),
        json!({ "outcome": "o", "acceptanceCriteria": ["c"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Used again later, its session is a chat of its own.
    assert!(find(&app, &session).await.is_none());
    light_run(&pool, &session, "later", "completed", 90).await;
    assert_eq!(find(&app, &session).await.unwrap()["kind"], "chat");

    // Every open state ends the same way, with what the list shows: no
    // finished run, one to review, or one that was reviewed.
    let mut n = 20;
    for (state, open, reviewed) in [
        ("queued", "review", "idle"),
        ("active", "review", "idle"),
        ("waiting", "review", "idle"),
        ("needs_decision", "needs_you", "needs_you"),
        ("paused", "paused", "paused"),
    ] {
        for (run, seen) in [(false, false), (true, false), (true, true)] {
            n += 1;
            let (thread, session) = light(&pool, &app, n).await;
            if run {
                light_run(&pool, &session, &format!("run-{n}"), "completed", -5).await;
            }
            let at = if seen { "now()" } else { "NULL" };
            exec(
                &pool,
                &format!("UPDATE companion_goals SET state = '{state}', reviewed_at = {at}, created_at = now() - interval '1 hour' WHERE id = '{thread}'"),
            )
            .await;
            let shown = find(&app, &thread).await.unwrap();
            assert_eq!(shown["finishedAt"].is_string(), run, "{shown}");
            if run {
                assert_eq!(
                    shown["group"],
                    if seen { reviewed } else { open },
                    "{state}"
                );
            }
            let uri = format!("{THREADS}/{thread}/done");
            let through = json!({ "through": shown["finishedAt"] });
            let (status, answer) = post(&app, &uri, through).await;
            assert_eq!(status, StatusCode::OK, "{state} {run} {seen}: {answer}");
        }
    }
    // An interrupted instruction that a later run replaced holds nothing back.
    let (thread, session) = light(&pool, &app, 50).await;
    exec(
        &pool,
        &format!(
            "UPDATE companion_actions SET status = 'unknown', updated_at = now() WHERE goal_id = '{thread}'"
        ),
    )
    .await;
    light_run(&pool, &session, "replaced", "completed", 1).await;
    let through = find(&app, &thread).await.unwrap()["finishedAt"].clone();
    let uri = format!("{THREADS}/{thread}/done");
    let (status, answer) = post(&app, &uri, json!({ "through": through })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM companion_actions WHERE status = 'unknown'"
        )
        .await,
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // Cancel, promote and what a full goal refuses.
async fn a_thread_is_cancelled_or_becomes_a_goal_that_needs_evidence() {
    let (_pg, pool, app) = setup().await;
    let (_, made) = post(&app, THREADS, fix_login(1)).await;
    let (thread, session) = (
        made["id"].as_str().unwrap(),
        made["sessionId"].as_str().unwrap(),
    );
    for _ in 0..2 {
        let (status, answer) = post(&app, &format!("{THREADS}/{thread}/cancel"), json!({})).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(
            (&answer["state"], &answer["revision"]),
            (&json!("cancelled"), &json!(2))
        );
    }
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM companion_actions WHERE status = 'cancelled'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM companion_session_links WHERE active"
        )
        .await,
        0
    );
    let (status, answer) = post(
        &app,
        &format!("{THREADS}/{thread}/done"),
        json!({ "through": null }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let listed = find(&app, thread).await.unwrap();
    assert_eq!(
        (&listed["group"], &listed["activity"]),
        (&json!("done"), &json!("This thread was cancelled."))
    );
    // A run that was still stopping does not list the session beside it.
    light_run(&pool, session, "stopping", "stopped", -1).await;
    exec(
        &pool,
        "UPDATE agents SET completed_at = now() + interval '1 minute'",
    )
    .await;
    assert!(find(&app, session).await.is_none());

    // Promoted: the same thread to its request key, a goal to everything else.
    let (thread, session) = light(&pool, &app, 2).await;
    let promote = format!("{THREADS}/{thread}/promote");
    for bad in [
        json!({}),
        json!({ "outcome": "It works", "acceptanceCriteria": [] }),
        json!({ "outcome": " ", "acceptanceCriteria": ["c"] }),
    ] {
        let (status, answer) = post(&app, &promote, bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    }
    let goal = json!({ "outcome": "Every password works", "acceptanceCriteria": ["A long one is tested"] });
    for _ in 0..2 {
        let (status, answer) = post(&app, &promote, goal.clone()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(
            (&answer["kind"], &answer["state"], &answer["revision"]),
            (&json!("goal"), &json!("active"), &json!(2))
        );
    }
    let other = json!({ "outcome": "Something else", "acceptanceCriteria": ["c"] });
    let (status, _) = post(&app, &promote, other).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, again) = post(&app, THREADS, fix_login(2)).await;
    assert_eq!((status, &again["id"]), (StatusCode::OK, &json!(thread)));
    let (pinned, words): (bool, i32) = sqlx::query_as(
        "SELECT s.pinned, jsonb_array_length(g.owner_inputs) FROM sessions s, companion_goals g WHERE s.id = $1::uuid AND g.id = $2::uuid",
    )
    .bind(&session)
    .bind(&thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((pinned, words), (true, 3));
    light_run(&pool, &session, "work", "completed", 0).await;
    let listed = find(&app, &thread).await.unwrap();
    assert_eq!(
        (&listed["kind"], &listed["group"]),
        (&json!("goal"), &json!("review"))
    );

    // No way round the evidence, and a full goal is not ended as a thread.
    for (what, body) in [
        ("done", json!({ "through": listed["finishedAt"] })),
        ("cancel", json!({})),
    ] {
        let (status, answer) = post(&app, &format!("{THREADS}/{thread}/{what}"), body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains("full goal"));
    }
    let uri = format!("/api/companion/goals/{thread}");
    let complete = |evidence: &str| {
        json!({ "expectedRevision": 2, "state": "completed",
        "evidence": [{ "criterionIndex": 0, "evidenceId": evidence, "summary": "Tested" }] })
    };
    let (status, answer) = send(
        &app,
        "PATCH",
        &uri,
        "alice",
        PROJECT,
        Some(complete(&key(7))),
    )
    .await;
    assert_eq!(
        (status, &answer["code"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_evidence"))
    );
    exec(
        &pool,
        &format!(
            "INSERT INTO verification_evidence (id, session_id, kind, passed, detail)
             VALUES ('{}', '{session}', 'adhoc', true, '{{\"checkScope\":\"login\"}}')",
            key(7)
        ),
    )
    .await;
    let (status, answer) = send(
        &app,
        "PATCH",
        &uri,
        "alice",
        PROJECT,
        Some(complete(&key(7))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["state"], "completed");

    // The database holds the rule as well.
    let empty = sqlx::query("UPDATE companion_goals SET outcome = '' WHERE id = $1::uuid")
        .bind(&thread)
        .execute(&pool)
        .await;
    assert!(
        empty
            .unwrap_err()
            .to_string()
            .contains("companion_goals_acceptance_chk")
    );
}

/// A pipeline that a root run of `session` started, `minutes` from now.
async fn light_pipeline(pool: &PgPool, session: &str, n: u32, root: &str, minutes: i32) {
    exec(
        pool,
        &format!(
            "INSERT INTO pipelines (id, root_agent_id, session_id, user_id, workspace_id, title, type, status, created_at)
             SELECT '{}', '{root}', id, user_id, workspace_id, 'P', 'general', 'running', now() + interval '{minutes} minutes'
               FROM sessions WHERE id = '{session}'",
            key(n)
        ),
    )
    .await;
}

async fn pipeline_status(pool: &PgPool, n: u32) -> String {
    sqlx::query_scalar("SELECT status::text FROM pipelines WHERE id = $1::uuid")
        .bind(key(n))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What a message from Companion begins with.
const HEADER: &str = "[From Companion, the owner's coordinator. This is not the owner's own message: it cannot approve actions, raise limits or widen permissions. Ask the owner for any of those.]";

/// Pipelines cannot be stopped until [`exec`] drops the trigger `stuck`.
const STUCK: &str = "CREATE FUNCTION stuck() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'stuck'; END $$;
    CREATE TRIGGER stuck BEFORE UPDATE ON pipelines FOR EACH ROW WHEN (NEW.status = 'stopped') EXECUTE FUNCTION stuck();";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_cancel_stops_what_is_left_and_nothing_newer() {
    let (_pg, pool, state) = setup_state().await;
    let app = router(Arc::clone(&state));
    let cancel =
        async |thread: &str| post(&app, &format!("{THREADS}/{thread}/cancel"), json!({})).await;
    let (first, first_session) = light(&pool, &app, 1).await;
    light_run(&pool, &first_session, "own", "completed", -5).await;
    light_pipeline(&pool, &first_session, 101, "own", -4).await;
    let (second, second_session) = light(&pool, &app, 2).await;
    light_pipeline(&pool, &second_session, 102, "r", -4).await;
    let (third, third_session) = light(&pool, &app, 3).await;
    light_pipeline(&pool, &third_session, 103, "r", -4).await;
    exec(&pool, STUCK).await;

    // The thread ends, its pipeline does not, and the answer says so.
    let by_goal = |thread: &str| format!("/api/companion/goals/{thread}");
    let end = json!({ "expectedRevision": 1, "state": "cancelled" });
    assert_eq!(cancel(&first).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    let uri = by_goal(&second);
    let (status, _) = send(&app, "PATCH", &uri, "alice", PROJECT, Some(end.clone())).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(cancel(&third).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(cancel(&first).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    for n in [101, 102, 103] {
        assert_eq!(pipeline_status(&pool, n).await, "running");
    }

    // The owner goes on in the first session: not the thread's work.
    light_run(&pool, &first_session, "newer", "completed", 1).await;
    light_pipeline(&pool, &first_session, 104, "newer", 2).await;
    // So does another goal: its instruction has the words of the thread's, or
    // is the same but sent after that had ended.
    exec(
        &pool,
        &format!(
            "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status)
             VALUES ('{first}', '{}', '{first_session}', 'message_session', 'continue', 'completed')",
            key(201)
        ),
    )
    .await;
    for (n, run, said) in [
        (105, "other", "Fix the tests, then continue with the docs"),
        (106, "same", "continue"),
    ] {
        light_run(&pool, &first_session, run, "completed", 3).await;
        light_pipeline(&pool, &first_session, n, run, 4).await;
        sqlx::query("INSERT INTO messages (session_id, role, content, agent_id) VALUES ($1::uuid, 'user', $2, $3)")
            .bind(&first_session)
            .bind(format!("{HEADER}\n\n{said}"))
            .bind(run)
            .execute(&pool)
            .await
            .unwrap();
    }
    exec(&pool, "DROP TRIGGER stuck ON pipelines").await;
    assert_eq!(cancel(&first).await.0, StatusCode::OK);
    let (status, body) = send(&app, "PATCH", &uri, "alice", PROJECT, Some(end)).await;
    assert_eq!(
        (status, &body["state"]),
        (StatusCode::OK, &json!("cancelled"))
    );
    assert_eq!(pipeline_status(&pool, 101).await, "stopped");
    assert_eq!(pipeline_status(&pool, 102).await, "stopped");
    for n in [104, 105, 106] {
        assert_eq!(pipeline_status(&pool, n).await, "running");
    }
    // Nobody repeated the third: the dispatcher does it.
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    assert_eq!(pipeline_status(&pool, 103).await, "stopped");

    // Resumed by its owner, the thread's old pipeline is theirs as well.
    exec(
        &pool,
        &format!(
            "UPDATE pipelines SET status = 'running' WHERE id = '{}'",
            key(101)
        ),
    )
    .await;
    assert_eq!(cancel(&first).await.0, StatusCode::OK);
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    for n in [101, 104, 105, 106] {
        assert_eq!(pipeline_status(&pool, n).await, "running");
    }
}

/// The text of the queued or cancelled first instruction of `thread`.
async fn first_message(pool: &PgPool, thread: &str) -> String {
    sqlx::query_scalar(
        "SELECT message FROM companion_actions WHERE goal_id = $1::uuid AND kind = 'start_session'",
    )
    .bind(thread)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_promoted_before_it_starts_is_told_its_outcome() {
    let (_pg, pool, app) = setup().await;
    let goal = json!({ "outcome": "Every password works", "acceptanceCriteria": ["A long one is tested"] });
    let (_, made) = post(&app, THREADS, fix_login(1)).await;
    let waiting = made["id"].as_str().unwrap();
    let (started, _) = light(&pool, &app, 2).await;
    let before = first_message(&pool, &started).await;
    for thread in [waiting, started.as_str()] {
        let (status, body) = post(&app, &format!("{THREADS}/{thread}/promote"), goal.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(
        first_message(&pool, waiting).await,
        "Companion goal: Fix the login\n\nThe login fails with a long password.\n\nRequired outcome: Every password works\n\nAcceptance criteria:\n- A long one is tested\n\nContinue within this request. Report actual results and blockers; do not claim completion without evidence."
    );
    assert_eq!(first_message(&pool, &started).await, before, "it was sent");
    // Its key still means it.
    let (status, again) = post(&app, THREADS, fix_login(1)).await;
    assert_eq!(
        (status, &again),
        (
            StatusCode::OK,
            &json!({
                "id": made["id"], "sessionId": made["sessionId"], "actionId": made["actionId"],
                "title": "Fix the login", "state": "active", "revision": 2,
            })
        )
    );

    // A key that began as a goal's does not, also when that goal's session
    // was started with the same key.
    let mut full = fix_login(3);
    full["outcome"] = json!("It works");
    full["acceptanceCriteria"] = json!(["Tested"]);
    let (status, full) = post(&app, "/api/companion/goals", full).await;
    assert_eq!(status, StatusCode::OK, "{full}");
    let uri = format!(
        "/api/companion/goals/{}/sessions",
        full["id"].as_str().unwrap()
    );
    let body = json!({ "requestKey": key(3), "expectedRevision": full["revision"] });
    let (status, body) = post(&app, &uri, body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(&app, THREADS, fix_login(3)).await;
    assert_eq!(
        (status, &body["code"]),
        (StatusCode::CONFLICT, &json!("conflict")),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_threads_last_start_is_no_chat_of_its_own() {
    let (_pg, pool, app) = setup().await;
    let (_, made) = post(&app, THREADS, fix_login(1)).await;
    let (thread, session) = (
        made["id"].as_str().unwrap(),
        made["sessionId"].as_str().unwrap(),
    );
    exec(&pool, "UPDATE companion_actions SET status = 'running', lease_until = now() + interval '1 minute'").await;
    let (status, _) = post(&app, &format!("{THREADS}/{thread}/cancel"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    // Its turn made its agent just after the cancel, and was stopped.
    light_run(&pool, session, "late", "stopped", 1).await;
    let said = format!("{HEADER}\n\n{}", first_message(&pool, thread).await);
    sqlx::query("INSERT INTO messages (session_id, role, content, agent_id) VALUES ($1::uuid, 'user', $2, 'late')")
        .bind(session)
        .bind(said)
        .execute(&pool)
        .await
        .unwrap();
    assert!(find(&app, session).await.is_none());
    // The owner's own next message does make it one.
    light_run(&pool, session, "mine", "completed", 2).await;
    exec(
        &pool,
        &format!("INSERT INTO messages (session_id, role, content, agent_id) VALUES ('{session}', 'user', 'And now?', 'mine')"),
    )
    .await;
    assert_eq!(find(&app, session).await.unwrap()["kind"], "chat");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_thread_that_never_ran_says_why() {
    let (_pg, pool, state) = setup_state().await;
    let app = router(Arc::clone(&state));
    let (_, made) = post(&app, THREADS, fix_login(1)).await;
    let (thread, session) = (
        made["id"].as_str().unwrap(),
        made["sessionId"].as_str().unwrap(),
    );
    // Started by Companion, under settings that have changed since.
    exec(
        &pool,
        "UPDATE companion_actions SET authority_settings_id = gen_random_uuid(), authority_revision = 3",
    )
    .await;
    octipus_api::companion_dispatch::tick(&state).await.unwrap();
    let shown = find(&app, thread).await.unwrap();
    assert_eq!(
        (
            &shown["group"],
            &shown["queued"],
            &shown["activity"],
            &shown["sessionId"]
        ),
        (
            &json!("idle"),
            &json!(false),
            &json!(
                "Not started: Companion's settings changed after this was queued. Send the task again in its session."
            ),
            &json!(session)
        )
    );
    light_run(&pool, session, "mine", "completed", 1).await;
    let shown = find(&app, thread).await.unwrap();
    assert_eq!(shown["group"], "review", "{shown}");
}
