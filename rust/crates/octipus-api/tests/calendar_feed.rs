//! The calendar feed against a throwaway Postgres: who may make the link, what
//! is in the file, what stays out of it, and that a replaced or removed link
//! stops working. Needs Docker; the container is removed on drop.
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
const BOBS: &str = "aaaaaaaa-0000-4000-8000-00000000000b";
const SPACE: &str = "aaaaaaaa-0000-4000-8000-0000000000ff";
const FEED: &str = "/api/me/calendar-feed";

/// A request as `who` (a session token or an API token), or with no sign-in.
async fn send(app: &Router, method: &str, uri: &str, who: Option<&str>) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(who) = who {
        req = req.header("authorization", format!("Bearer {who}"));
    }
    let mut req = req.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn setup() -> (common::Pg, PgPool, Router) {
    let (pg, _url, pool) = common::start_pg().await;
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
             UPDATE users SET preferences = '{{\"timezone\":\"Europe/Berlin\"}}' WHERE id = '{ALICE}';
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{HOME}', '{ALICE}', 'default', 'Default', 'a', true, 'personal'),
               ('{BOBS}', '{BOB}', 'default', 'Default', 'b', true, 'personal');
             INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES ('{SPACE}', 'team', 'Team', 'team', 'shared');
             INSERT INTO workspace_members (workspace_id, user_id, role) VALUES ('{SPACE}', '{ALICE}', 'owner');"
        ),
    )
    .await;
    for (token, user) in [("alice", ALICE), ("bob", BOB)] {
        let now = chrono::Utc::now();
        let iso = |d: chrono::DateTime<chrono::Utc>| {
            d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        };
        let value = json!({
            "userId": user, "username": token, "isAdmin": false, "createdAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(session_cache_key(token))
            .bind(value.to_string())
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO api_tokens (user_id, name, token_hash, prefix, scopes)
         VALUES ($1::uuid, 't', $2, 'octi_a', '{}')",
    )
    .bind(ALICE)
    .bind(hash_api_token("octi_aliceAliceAliceAliceAliceAliceAlice"))
    .execute(&pool)
    .await
    .unwrap();
    let state = AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        Env::from([
            (
                "MASTER_KEY".to_owned(),
                "test-only-master-key-0123456789abcdef".to_owned(),
            ),
            ("PUBLIC_URL".to_owned(), "https://o.example/".to_owned()),
        ]),
    ));
    (pg, pool, router(Arc::new(state)))
}

/// Alice's new link, as a path.
async fn link(app: &Router) -> String {
    let (status, body) = send(app, "POST", FEED, Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    let path = body["path"].as_str().unwrap().to_owned();
    assert_eq!(body["url"], format!("https://o.example{path}"));
    path
}

/// The feed at `path`, unfolded, read with no sign-in.
async fn read(app: &Router, path: &str) -> String {
    let (status, body) = send(app, "GET", path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.replace("\r\n ", "")
}

fn summaries(ics: &str) -> Vec<&str> {
    let mut all: Vec<&str> = ics
        .lines()
        .filter_map(|l| l.strip_prefix("SUMMARY:"))
        .collect();
    all.sort_unstable();
    all
}

async fn todo(pool: &PgPool, title: &str, user: &str, workspace: &str, due: &str, status: &str) {
    exec(
        pool,
        &format!(
            "INSERT INTO tasks (user_id, workspace_id, title, due_at, status)
             VALUES ('{user}', {workspace}, '{title}', {due}, '{status}')"
        ),
    )
    .await;
}

async fn goal(pool: &PgPool, title: &str, state: &str, level: i32, due: Option<&str>) {
    let task = if let Some(due) = due {
        let id: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "INSERT INTO tasks (user_id, workspace_id, title, due_at)
             VALUES ('{ALICE}', '{HOME}', '{title}', {due}) RETURNING id::text"
        )))
        .fetch_one(pool)
        .await
        .unwrap();
        format!("'{id}'")
    } else {
        "NULL".to_owned()
    };
    exec(
        pool,
        &format!(
            "INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, state, protection_level, task_id)
             VALUES ('{ALICE}', '{HOME}', gen_random_uuid(), '{title}', 'r', 'o', '[\"c\"]', '{state}', {level}, {task})"
        ),
    )
    .await;
}

async fn schedule(pool: &PgPool, name: &str, user: &str, cron: &str, enabled: bool) {
    exec(
        pool,
        &format!(
            "INSERT INTO hooks (user_id, name, trigger, trigger_config, action, action_config, is_enabled, next_run_at)
             VALUES ('{user}', '{name}', 'schedule', '{{\"cronExpression\":\"{cron}\"}}', 'spawn_agent', '{{}}',
               {enabled}, (now() AT TIME ZONE 'UTC') + interval '1 hour')"
        ),
    )
    .await;
}

#[tokio::test]
async fn only_the_user_in_person_makes_the_link_and_it_can_be_replaced_and_removed() {
    let (_pg, pool, app) = setup().await;
    for method in ["GET", "POST", "DELETE"] {
        let (status, _) = send(&app, method, FEED, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method}");
    }
    for method in ["POST", "DELETE"] {
        let (status, body) = send(
            &app,
            method,
            FEED,
            Some("octi_aliceAliceAliceAliceAliceAliceAlice"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {body}");
    }
    let (_, body) = send(&app, "GET", FEED, Some("alice")).await;
    assert!(body.contains("\"active\":false"), "{body}");

    let first = link(&app).await;
    let stored: String = sqlx::query_scalar("SELECT token_hash FROM calendar_feeds")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!first.contains(&stored), "only the hash is stored");
    read(&app, &first).await;
    let (status, _) = send(&app, "HEAD", &first, None).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = send(&app, "GET", FEED, Some("alice")).await;
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["active"], true);
    assert!(body["lastReadAt"].is_string(), "{body}");

    // Bob sees nothing of it, and his removal leaves Alice's alone.
    let (_, body) = send(&app, "GET", FEED, Some("bob")).await;
    assert!(body.contains("\"active\":false"), "{body}");
    send(&app, "DELETE", FEED, Some("bob")).await;
    read(&app, &first).await;

    let second = link(&app).await;
    assert_ne!(first, second);
    for gone in [first.as_str(), "/api/feeds/calendar/nothing.ics"] {
        let (status, _) = send(&app, "GET", gone, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
    }
    read(&app, &second).await;

    exec(
        &pool,
        &format!("UPDATE users SET is_active = false WHERE id = '{ALICE}'"),
    )
    .await;
    let (status, _) = send(&app, "GET", &second, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a disabled account");
    exec(
        &pool,
        &format!("UPDATE users SET is_active = true WHERE id = '{ALICE}'"),
    )
    .await;

    let (status, _) = send(&app, "DELETE", FEED, Some("alice")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&app, "GET", &second, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a removed link");
}

/// To-dos, goals and schedules of both users: some for the feed, some not.
async fn seed(pool: &PgPool) {
    let home = format!("'{HOME}'");
    let soon = "now() + interval '2 days'";
    todo(pool, "Timed", ALICE, &home, soon, "open").await;
    todo(pool, "No workspace", ALICE, "NULL", soon, "in_progress").await;
    // The end of a day in Berlin is 22:59:59.999 UTC in winter: that day.
    todo(
        pool,
        "Whole day",
        ALICE,
        &home,
        "(date_trunc('day', now() AT TIME ZONE 'Europe/Berlin') + interval '3 days' - interval '1 millisecond') AT TIME ZONE 'Europe/Berlin'",
        "open",
    )
    .await;
    todo(pool, "Undated", ALICE, &home, "NULL", "open").await;
    todo(pool, "Picked", ALICE, &home, "NULL", "open").await;
    todo(pool, "Done", ALICE, &home, soon, "done").await;
    todo(
        pool,
        "Long ago",
        ALICE,
        &home,
        "now() - interval '200 days'",
        "open",
    )
    .await;
    todo(
        pool,
        "In a space",
        ALICE,
        &format!("'{SPACE}'"),
        soon,
        "open",
    )
    .await;
    todo(pool, "Bobs", BOB, &format!("'{BOBS}'"), soon, "open").await;
    exec(
        pool,
        &format!(
            "INSERT INTO task_user_state (task_id, user_id, my_day_on)
             SELECT id, '{ALICE}', (now() AT TIME ZONE 'Europe/Berlin')::date FROM tasks WHERE title = 'Picked'"
        ),
    )
    .await;
    goal(pool, "Dated goal", "active", 1, Some(soon)).await;
    goal(pool, "Asking goal", "needs_decision", 1, None).await;
    goal(pool, "Quiet goal", "active", 1, None).await;
    goal(pool, "Over goal", "completed", 1, None).await;
    goal(pool, "Secret goal", "needs_decision", 3, Some(soon)).await;
    // Stored as level 1 and unlabelled: what their conversations say counts.
    goal(pool, "Secret by level", "needs_decision", 1, None).await;
    goal(pool, "Secret by label", "needs_decision", 1, None).await;
    for (n, title, level, label) in [
        (1, "Secret by level", 3, "{}"),
        (2, "Secret by label", 1, "{\"secret\": true}"),
    ] {
        let session = format!("cccccccc-0000-4000-8000-{n:012}");
        exec(
            pool,
            &format!(
                "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind, title, protection_level, flow_label)
                 VALUES ('{session}', '{ALICE}', '{HOME}', 'webchat', 'c{n}', 'chat', 'Chat', {level}, '{label}');
                 UPDATE companion_goals SET source_session_id = '{session}' WHERE title = '{title}'"
            ),
        )
        .await;
    }
    schedule(pool, "Daily", ALICE, "0 9 * * *", true).await;
    schedule(pool, "Used up", ALICE, "0 9 * * *", true).await;
    exec(
        pool,
        "UPDATE hooks SET max_executions = 3, execution_count = 3 WHERE name = 'Used up'",
    )
    .await;
    schedule(pool, "Busy", ALICE, "*/5 * * * *", true).await;
    schedule(pool, "Off", ALICE, "0 9 * * *", false).await;
    schedule(pool, "Bobs run", BOB, "0 9 * * *", true).await;
}

#[tokio::test]
async fn the_feed_holds_the_owners_dated_todos_goals_and_schedules_and_nothing_else() {
    let (_pg, pool, app) = setup().await;
    seed(&pool).await;

    let ics = read(&app, &link(&app).await).await;
    let mut all = summaries(&ics);
    let daily = all.iter().filter(|s| **s == "Scheduled: Daily").count();
    assert!((30..=32).contains(&daily), "{daily}");
    all.retain(|s| *s != "Scheduled: Daily");
    assert_eq!(
        all,
        [
            "Goal: Dated goal",
            "Goal: Protected goal",
            "Needs you: Asking goal",
            "Needs you: Protected goal",
            "Needs you: Protected goal",
            "Needs you: Protected goal",
            "No workspace",
            "Picked",
            "Scheduled: Busy",
            "Timed",
            "Whole day",
        ],
        "{ics}"
    );
    assert!(!ics.contains("Secret"), "{ics}");
    let whole = ics
        .split("BEGIN:VEVENT")
        .find(|e| e.contains("SUMMARY:Whole day"))
        .unwrap();
    assert!(whole.contains("DTSTART;VALUE=DATE:"), "{whole}");
}
