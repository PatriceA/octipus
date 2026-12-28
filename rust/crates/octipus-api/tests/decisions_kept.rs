//! What the owner decided stays: lesson-note consolidation neither rewrites a
//! decision away nor expires it, and each closed Companion goal is written to
//! the day's note by code. Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const LOST: &str = "bbbbbbbb-0000-4000-8000-0000000000b1";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const KEPT: &str = "eeeeeeee-0000-4000-8000-000000000001";
const ABSORBED: &str = "eeeeeeee-0000-4000-8000-000000000002";
const OLD_PLAIN: &str = "eeeeeeee-0000-4000-8000-000000000003";
const OLD_SAID: &str = "eeeeeeee-0000-4000-8000-000000000004";
const OLD_KIND: &str = "eeeeeeee-0000-4000-8000-000000000005";
const GOAL: &str = "dddddddd-0000-4000-8000-000000000001";
const PROTECTED: &str = "dddddddd-0000-4000-8000-000000000002";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

/// A provider that answers every chat call with `answer` and keeps the bodies.
async fn model(answer: &str) -> (String, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (rec, answer) = (seen.clone(), answer.to_owned());
    let app = Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            rec.lock().unwrap().push(body);
            let answer = answer.clone();
            async move {
                axum::Json(json!({"id": "c1", "object": "chat.completion", "created": 0, "model": "chat-model",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": answer}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (root, seen, server)
}

async fn note(pool: &PgPool, id: &str, body: &str, kind: &str, days_old: i32) {
    sqlx::query(
        "INSERT INTO notes (id, user_id, workspace_id, slug, title, body, body_sha256, frontmatter, note_kind, updated_at)
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, 'Deploys', $5, $1, jsonb_build_object('lessonKind', $6::text),
                 'lesson', now() - make_interval(days => $7))",
    )
    .bind(id)
    .bind(ALICE)
    .bind(WS)
    .bind(format!("lesson-{id}"))
    .bind(body)
    .bind(kind)
    .bind(days_old)
    .execute(pool)
    .await
    .unwrap();
}

async fn app(pool: &PgPool, endpoint: &str) -> Router {
    sql(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');"
        ),
    )
    .await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools, topics)
         VALUES ('chat-model', 'custom-openai', 'chat-model', $1, $2::jsonb, true, true, true, '{background}')",
    )
    .bind(endpoint)
    .bind(
        json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
               "dataPolicy": {"hosting": "cloud"}})
        .to_string(),
    )
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let session = json!({
        "userId": ALICE, "username": "alice", "isAdmin": false, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    sqlx::query(
        "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
    )
    .bind(session_cache_key("alice"))
    .bind(session.to_string())
    .execute(pool)
    .await
    .unwrap();
    router(Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["skills".into()])
            .with_native(Native::new(
                pool.clone(),
                HashMap::from([(
                    "MASTER_KEY".to_owned(),
                    "test-only-master-key-0123456789abcdef".to_owned(),
                )]),
            )),
    ))
}

async fn request(app: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", "Bearer alice")
        .header("content-type", "application/json")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consolidation_keeps_what_was_decided() {
    let (pg, _url, pool) = common::start_pg().await;
    // A rewrite that loses the decision of both notes.
    let merged =
        json!({"verdict": "merged", "title": "Deploys", "content": "Deploy with the script."});
    let (endpoint, seen, server) = model(&merged.to_string()).await;
    let app = app(&pool, &endpoint).await;
    // The notes belong to a workspace with a background model of its own.
    sql(
        &pool,
        &format!(
            "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled)
               SELECT 'jobs-model', provider, 'jobs-model', endpoint, metadata, true FROM model_config;
             INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name)
               VALUES ('{WS}', 'topic', 'background', 'primary', 'jobs-model');"
        ),
    )
    .await;
    note(
        &pool,
        KEPT,
        "Use the script.\nWe decided to deploy on Mondays.",
        "fact",
        1,
    )
    .await;
    note(
        &pool,
        ABSORBED,
        "- The owner rejected Friday deploys.",
        "fact",
        1,
    )
    .await;
    note(&pool, OLD_PLAIN, "The staging host is slow.", "fact", 200).await;
    note(&pool, OLD_SAID, "They approved the new logo.", "fact", 200).await;
    note(&pool, OLD_KIND, "Tabs, not spaces.", "decision", 200).await;
    for id in [KEPT, ABSORBED] {
        sqlx::query(
            "INSERT INTO embeddings (source_id, content, model, embedding, purpose, content_sha256, embedding_version, user_id)
             VALUES ('note:' || $1, 'deploys', 'm', '[1,0,0]', 'lesson', $1, 'test', $2::uuid)",
        )
        .bind(id)
        .bind(ALICE)
        .execute(&pool)
        .await
        .unwrap();
    }

    let (status, report) =
        request(&app, "POST", "/api/skills/proposals/consolidate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(
        (&report["notesMerged"], &report["notesArchived"]),
        (&json!(1), &json!(1)),
        "{report}"
    );
    let models: Vec<Value> = {
        let seen = seen.lock().unwrap();
        seen.iter().map(|c| c["model"].clone()).collect()
    };
    assert_eq!(models, ["jobs-model"]);
    let used: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT request_type, model_name, workspace_id::text FROM cost_log")
            .fetch_all(&pool)
            .await
            .unwrap();
    let expected = (
        "lesson-note-merge".into(),
        "jobs-model".into(),
        Some(WS.into()),
    );
    assert_eq!(used, [expected]);
    let live: Vec<(String, String)> =
        sqlx::query_as("SELECT id::text, body FROM notes WHERE archived_at IS NULL ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let ids: Vec<&str> = live.iter().map(|(id, _)| id.as_str()).collect();
    // One of the two merged notes is left; only the plain old one expired.
    assert_eq!(ids.len(), 3, "{live:?}");
    assert!(ids.contains(&OLD_SAID) && ids.contains(&OLD_KIND) && !ids.contains(&OLD_PLAIN));
    let body = &live
        .iter()
        .find(|(id, _)| id == KEPT || id == ABSORBED)
        .unwrap()
        .1;
    assert!(body.starts_with("Deploy with the script."), "{body}");
    assert!(
        body.contains("\n- We decided to deploy on Mondays."),
        "{body}"
    );
    assert!(
        body.contains("\n- The owner rejected Friday deploys."),
        "{body}"
    );

    server.abort();
    drop(pg);
}

/// A workspace whose background model is gone spends none of the run's calls:
/// the notes of the others are still merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_without_its_model_does_not_hold_up_the_others() {
    let (pg, _url, pool) = common::start_pg().await;
    let merged = json!({"verdict": "merged", "title": "Deploys", "content": "Merged."});
    let (endpoint, seen, server) = model(&merged.to_string()).await;
    let app = app(&pool, &endpoint).await;
    // 21 pairs of the workspace with the lost model, all more similar than the
    // one pair of the default workspace: one more than a run may ask.
    sql(
        &pool,
        &format!(
            "INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
               VALUES ('{LOST}', '{ALICE}', 'lost', 'Lost', 'lost', false, 'personal');
             INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name)
               VALUES ('{LOST}', 'topic', 'background', 'primary', 'gone-model');
             INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256, frontmatter, note_kind)
               SELECT '{ALICE}', w.id, w.part || '-' || n || '-' || side, w.part, w.part || n || side, w.part || n || side,
                      jsonb_build_object('lessonKind', 'fact', 'sightings', w.sightings), 'lesson'
                 FROM (VALUES ('{LOST}'::uuid, 'lost', 21, 9), ('{WS}'::uuid, 'kept', 1, 1)) AS w(id, part, pairs, sightings),
                      generate_series(1, w.pairs) AS n, (VALUES ('a'), ('b')) AS s(side);
             INSERT INTO embeddings (source_id, content, model, embedding, purpose, content_sha256, embedding_version, user_id)
               SELECT 'note:' || id, body, 'm',
                      (SELECT '[' || string_agg(CASE WHEN i = split_part(slug, '-', 2)::int THEN '1' ELSE '0' END, ',' ORDER BY i) || ']'
                         FROM generate_series(1, 21) AS i)::vector,
                      'lesson', id::text, 'test', user_id
                 FROM notes"
        ),
    )
    .await;
    let (status, report) =
        request(&app, "POST", "/api/skills/proposals/consolidate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    let gone: Vec<String> =
        sqlx::query_scalar("SELECT title FROM notes WHERE archived_at IS NOT NULL")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(gone.len(), 1, "{gone:?}");
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM notes WHERE title = 'lost' AND archived_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 42);
    server.abort();
    drop(pg);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_goal_is_written_to_the_days_note() {
    let (pg, _url, pool) = common::start_pg().await;
    let app = app(&pool, "http://127.0.0.1:9/v1").await;
    for (id, title, level) in [
        (GOAL, "Ship  the\nrelease", 1),
        (PROTECTED, "Salary review", 3),
    ] {
        sqlx::query(
            "INSERT INTO companion_goals (id, user_id, workspace_id, request_key, title, request, outcome,
               acceptance_criteria, protection_level)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $1::uuid, $4, 'r', 'o', '[\"done\"]', $5)",
        )
        .bind(id)
        .bind(ALICE)
        .bind(WS)
        .bind(title)
        .bind(level)
        .execute(&pool)
        .await
        .unwrap();
        let path = format!("/api/companion/goals/{id}");
        // A change that leaves it open writes nothing.
        let (status, body) = request(
            &app,
            "PATCH",
            &path,
            json!({"expectedRevision": 0, "priority": 2}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = request(
            &app,
            "PATCH",
            &path,
            json!({"expectedRevision": 1, "state": "cancelled"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let day: String = sqlx::query_scalar(
        "SELECT body FROM notes WHERE note_kind = 'daily' AND workspace_id = $1::uuid",
    )
    .bind(WS)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        day.contains(" Companion goal cancelled: Ship the release\n"),
        "{day}"
    );
    assert!(
        day.contains(" Companion goal cancelled: (protected goal)"),
        "{day}"
    );
    assert!(!day.contains("Salary"), "{day}");
    assert_eq!(day.matches("Companion goal").count(), 2, "{day}");

    drop(pg);
}
