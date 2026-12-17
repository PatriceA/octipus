//! The former Node hand-overs of the personal notes and tasks routes, on a
//! real Postgres (Docker, label `octipus-rust-test=1`, removed on drop) with
//! the Node upstream at `127.0.0.1:1`: a save's to-do markers and the
//! reconcile of the to-dos its ticks change, a credential template, capture
//! days, `?due=today` and a role agent of an unknown role.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::{get, post, put};
use octipus_core::config::Env;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::AppState;
use crate::pipeline::{Credential, Native, Principal, User};

const U1: &str = "11111111-1111-4111-8111-111111111111";
const N1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-000000000001";
const T1: &str = "bbbbbbbb-bbbb-4bbb-8bbb-000000000001";

fn principal() -> Principal {
    Principal {
        user: Some(User {
            id: U1.into(),
            username: "u1".into(),
            is_admin: false,
            scopes: vec![],
            credential: Credential::ApiToken,
            actor_user_id: None,
        }),
        workspace: None,
    }
}

async fn call(app: &Router, method: &str, uri: &str, body: &Value) -> (u16, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(if body.is_null() {
                    Body::empty()
                } else {
                    Body::from(body.to_string())
                })
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn task_state(db: &sqlx::PgPool) -> (String, bool) {
    sqlx::query_as("SELECT status, completed_at IS NOT NULL FROM tasks WHERE id = $1::uuid")
        .bind(T1)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn marker_saves_capture_days_due_today_and_roles_are_native() {
    let (_pg, _, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO notes (id, user_id, slug, title, body, body_sha256) VALUES
           ('{N1}', '{U1}', 'n', 'N', E'- [ ] a ^todo-abc123\\n- [ ] b ^todo-zzz999', 'x');
         INSERT INTO tasks (id, user_id, title, status) VALUES ('{T1}', '{U1}', 'a', 'open');
         INSERT INTO task_note_links (task_id, note_id, anchor, created_by)
           VALUES ('{T1}', '{N1}', 'abc123', '{U1}');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let state = Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    );
    let app = Router::new()
        .route("/api/notes", post(crate::routes::notes_write::save_route))
        .route(
            "/api/notes/capture",
            post(crate::routes::notes_write::capture),
        )
        .route("/api/tasks", get(crate::routes::tasks::list))
        .route(
            "/api/tasks/role-agents",
            put(crate::routes::tasks::role_agents),
        )
        .layer(axum::Extension(principal()))
        .with_state(Arc::clone(&state));

    // Ticking the anchored line completes its to-do; the stray marker and
    // the copied one come off their lines (`normalizeMarkers`).
    let ticked = "- [x] a ^todo-abc123\n- [ ] b ^todo-zzz999\n- [ ] c ^todo-abc123";
    let (status, body) = call(
        &app,
        "POST",
        "/api/notes",
        &json!({ "id": N1, "title": "N", "body": ticked }),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["note"]["body"],
        "- [x] a ^todo-abc123\n- [ ] b\n- [ ] c"
    );
    assert_eq!(task_state(&db).await, ("done".to_owned(), true));
    let audit: Vec<String> = sqlx::query_scalar(
        "SELECT details::text FROM audit_log WHERE action = 'task_mutated' AND user_id = $1 ORDER BY created_at, id",
    )
    .bind(U1)
    .fetch_all(&db)
    .await
    .unwrap();
    let audit: Vec<Value> = audit
        .iter()
        .map(|d| serde_json::from_str(d).unwrap())
        .collect();
    assert_eq!(
        audit,
        [json!({
            "taskId": T1, "op": "complete", "change": ["status"],
            "actor": { "kind": "user", "id": U1 }, "runId": null,
        })]
    );

    // Unticking reopens it; a save that leaves the tick alone changes nothing.
    let unticked = "- [ ] a ^todo-abc123\n- [ ] b\n- [ ] c";
    for _ in 0..2 {
        let (status, body) = call(
            &app,
            "POST",
            "/api/notes",
            &json!({ "id": N1, "title": "N", "body": unticked }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(task_state(&db).await, ("open".to_owned(), false));
    }
    let audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_log WHERE action = 'task_mutated'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(audits, 2);

    // A new note's markers name no link: they come off.
    let (status, body) = call(
        &app,
        "POST",
        "/api/notes",
        &json!({ "title": "fresh", "body": "- [ ] a ^todo-abcdef12" }),
    )
    .await;
    assert_eq!((status, &body["note"]["body"]), (200, &json!("- [ ] a")));

    // A credential template is Node's policy refusal: its 500, nothing written.
    let (status, body) = call(
        &app,
        "POST",
        "/api/notes",
        &json!({ "title": "{{ secret:k }}", "body": "x" }),
    )
    .await;
    assert_eq!(
        (status, body),
        (500, json!({ "error": "Internal server error" }))
    );

    // Capture days: a date-time is its UTC day; a day that does not exist,
    // or a free form the ISO reader refuses, is the route's 400.
    let (status, body) = call(
        &app,
        "POST",
        "/api/notes/capture",
        &json!({ "text": "late", "date": "2026-03-04T23:30:00-05:00" }),
    )
    .await;
    assert_eq!((status, &body["slug"]), (200, &json!("daily/2026-03-05")));
    for day in ["2026-02-31", "March 4", ""] {
        let (status, body) = call(
            &app,
            "POST",
            "/api/notes/capture",
            &json!({ "text": "x", "date": day }),
        )
        .await;
        assert_eq!(
            (status, body),
            (
                400,
                json!({ "error": format!("Invalid date for daily note: {day}") })
            ),
            "{day}"
        );
    }

    // `?due=today`: open to-dos due by the end of the server's day.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO tasks (user_id, title, status, due_at) VALUES
           ('{U1}', 'today', 'open', date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' + interval '1 hour'),
           ('{U1}', 'later', 'open', now() + interval '3 days');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let (status, body) = call(&app, "GET", "/api/tasks?due=today", &Value::Null).await;
    assert_eq!(status, 200, "{body}");
    let titles: Vec<&str> = body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert_eq!(titles, ["today"], "{body}");

    // Node rejects an unknown role before resolving or changing a pipeline template.
    let (status, body) = call(
        &app,
        "PUT",
        "/api/tasks/role-agents",
        &json!({ "role": "plugin-role", "enabled": true, "pipelineTemplate": "missing" }),
    )
    .await;
    assert_eq!(
        (status, body),
        (400, json!({ "error": "Unknown role \"plugin-role\"" }))
    );
    let hooks: i64 = sqlx::query_scalar("SELECT count(*) FROM hooks")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(hooks, 0);
}
