//! N1(f) handlers on a real Postgres (Docker, label `octipus-rust-test=1`,
//! removed on drop); the Node upstream is `127.0.0.1:1`, so nothing reaches
//! Node: `POST /api/notes/{id}/todos` and a form link's `expiresAt`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::post;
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

async fn call(app: &Router, uri: &str, body: &str) -> (u16, Value) {
    let res = app
        .clone()
        .oneshot(
            Request::post(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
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

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn todos_from_note_and_form_link_expiry_are_native() {
    let (pg, _, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO notes (id, user_id, slug, title, body, body_sha256) VALUES
           ('{N1}', '{U1}', 'n', 'N', E'# Plan\\n- [ ] Buy **milk**\\n- [x] Done already\\n- [ ] Call', 'x');
         INSERT INTO record_types (id, user_id, key, name) VALUES ('{T1}', '{U1}', 'lead', 'Lead');"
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
        .route(
            "/api/notes/{id}/todos",
            post(crate::routes::tasks::todos_from_note),
        )
        .route(
            "/api/record-types/{id}/form-links",
            post(crate::routes::records::create_link),
        )
        .layer(axum::Extension(principal()))
        .with_state(Arc::clone(&state));

    // The route schema: `lines` integers ≥ 0, at most 200.
    for bad in [
        r#"{"lines":[-1]}"#,
        r#"{"lines":[1.5]}"#,
        r#"{"lines":"1"}"#,
        "[]",
    ] {
        let (status, _) = call(&app, &format!("/api/notes/{N1}/todos"), bad).await;
        assert_eq!(status, 422, "{bad}");
    }
    let (status, body) = call(
        &app,
        "/api/notes/00000000-0000-4000-8000-0000000000ff/todos",
        "",
    )
    .await;
    assert_eq!(
        (status, &body),
        (404, &json!({ "error": "Note not found" }))
    );

    // Every unticked line becomes a to-do (source `user`), marked in the note.
    let (status, body) = call(&app, &format!("/api/notes/{N1}/todos"), "").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["marked"], json!(true));
    assert!(body.get("reason").is_none());
    let titles: Vec<&str> = body["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Buy milk", "Call"]);
    assert!(
        body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["source"] == "user"
                && t["status"] == "open"
                && t["linkedNotes"][0]["id"] == N1)
    );
    let note: String = sqlx::query_scalar("SELECT body FROM notes WHERE id = $1::uuid")
        .bind(N1)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(note.matches(" ^todo-").count(), 2, "{note}");
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'task_mutated' AND details->>'op' = 'create'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(audits, 2);
    // The ticked line by number: a done to-do; lines already to-dos are skipped.
    let (status, body) = call(
        &app,
        &format!("/api/notes/{N1}/todos"),
        r#"{"lines":[1,2]}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(body["tasks"][0]["status"], "done");

    // `new Date(expiresAt)`: an Invalid Date is the route's 400, a date is stored.
    let links = format!("/api/record-types/{T1}/form-links");
    let (status, body) = call(&app, &links, r#"{"title":"F","expiresAt":"soon"}"#).await;
    assert_eq!(
        (status, &body),
        (
            400,
            &json!({ "error": "Invalid expiresAt \"soon\"", "problems": ["Invalid expiresAt \"soon\""] })
        )
    );
    let (status, body) = call(
        &app,
        &links,
        r#"{"title":"F","expiresAt":"Dec 31 2030 10:00:00 GMT+0100"}"#,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["expiresAt"], "2030-12-31T09:00:00.000Z");
    let (status, body) = call(&app, &links, r#"{"title":"F","expiresAt":""}"#).await;
    assert_eq!((status, &body["expiresAt"]), (200, &Value::Null));
    drop(pg);
}

#[tokio::test]
async fn consolidate_merges_expires_promotes_and_archives_lessons() {
    let (pg, _, db) = common::start_pg().await;
    let (p1, p2, p3, p4, l1) = (
        "cccccccc-cccc-4ccc-8ccc-000000000001",
        "cccccccc-cccc-4ccc-8ccc-000000000002",
        "cccccccc-cccc-4ccc-8ccc-000000000003",
        "cccccccc-cccc-4ccc-8ccc-000000000004",
        "aaaaaaaa-aaaa-4aaa-8aaa-000000000009",
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO skill_proposals (id, user_id, fingerprint, name, description, draft_prompt_template,
             exemplar_count, last_exemplar_at, status, embedding, signal, source_refs, created_at) VALUES
           ('{p1}', '{U1}', 'f1', 'deploy', 'Deploy it', '1. go', 2, now(), 'pending', '[1,0,0]', NULL, '[\"s1\"]', now() - interval '2 days'),
           ('{p2}', '{U1}', 'f2', 'deploy app', 'Deploy', '1. run', 1, now(), 'candidate', '[1,0,0]', NULL, '[\"s2\"]', now() - interval '1 day'),
           ('{p3}', '{U1}', 'f3', 'stale', 'Old', 'x', 1, now() - interval '40 days', 'candidate', NULL, NULL, '[]', now()),
           ('{p4}', '{U1}', 'f4', 'fix', 'Fix', 'y', 1, now(), 'candidate', NULL, 'correction', '[]', now());
         INSERT INTO notes (id, user_id, slug, title, body, body_sha256, note_kind, updated_at) VALUES
           ('{l1}', '{U1}', 'l', 'L', 'Old lesson', 'x', 'lesson', now() - interval '100 days');"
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
        .route(
            "/api/skills/proposals/consolidate",
            post(crate::routes::skill_proposals::consolidate_route),
        )
        .layer(axum::Extension(principal()))
        .with_state(state);

    // No merge model bound: the duplicate pair merges count-only (degraded).
    let (status, body) = call(&app, "/api/skills/proposals/consolidate", "").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body,
        json!({ "merged": 1, "expired": 1, "promoted": 1, "embedded": 0, "degraded": 1,
                "notesMerged": 0, "notesArchived": 1 })
    );
    let rows: Vec<(String, String, Option<String>, i32)> = sqlx::query_as(
        "SELECT id::text, status::text, merged_into_id::text, exemplar_count FROM skill_proposals ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (p1.into(), "pending".into(), None, 3),
            (p2.into(), "merged".into(), Some(p1.into()), 1),
            (p4.into(), "pending".into(), None, 1),
        ]
    );
    let archived: (bool, String) = sqlx::query_as(
        "SELECT archived_at IS NOT NULL, frontmatter::text FROM notes WHERE id = $1::uuid",
    )
    .bind(l1)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (
            archived.0,
            serde_json::from_str::<Value>(&archived.1).unwrap()
        ),
        (true, json!({ "archivedBy": "expiry" }))
    );
    drop(pg);
}
