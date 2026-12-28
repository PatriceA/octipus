//! `self_changes`: each kind of change is taken back while the item is still
//! as the change left it, refused once it has moved on, and only ever for the
//! owner of the conversation. Needs Docker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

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
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const WS: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
const CHAT: &str = "cccccccc-0000-4000-8000-000000000001";
const ADDED: &str = "dddddddd-0000-4000-8000-000000000001";
const OLD: &str = "dddddddd-0000-4000-8000-000000000002";
const NEW: &str = "dddddddd-0000-4000-8000-000000000003";
const FORGOTTEN: &str = "dddddddd-0000-4000-8000-000000000004";
const REPLACED: &str = "eeeeeeee-0000-4000-8000-000000000001";
const SAVED: &str = "eeeeeeee-0000-4000-8000-000000000002";
const PERSONA: &str = "ffffffff-0000-4000-8000-000000000001";

async fn sql(pool: &PgPool, q: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(q.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

async fn text(pool: &PgPool, q: &str) -> String {
    sqlx::query_scalar(sqlx::AssertSqlSafe(q.to_owned()))
        .fetch_one(pool)
        .await
        .unwrap()
}

fn change(id: u8, kind: &str, target: &str, detail: &Value) -> String {
    format!(
        "INSERT INTO self_changes (id, user_id, session_id, kind, summary, target_id, detail, created_at) VALUES
           ('99999999-0000-4000-8000-0000000000{id:02}', '{ALICE}', '{CHAT}', '{kind}', 'line {id}', '{target}',
            '{detail}', now() + interval '{id} seconds');"
    )
}

async fn seed(pool: &PgPool) {
    let memory = |id: &str, content: &str, extra: &str| {
        format!(
            "INSERT INTO memories (id, user_id, workspace_id, fact_type, content, embedding, embedding_version) VALUES
               ('{id}', '{ALICE}', '{WS}', 'preference', '{content}', '[1,0,0]', 'test');
             {extra}"
        )
    };
    sql(
        pool,
        &format!(
            "INSERT INTO users (id, username, is_admin) VALUES ('{ALICE}', 'alice', false), ('{BOB}', 'bob', false);
             INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
               ('{WS}', '{ALICE}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, kind) VALUES
               ('{CHAT}', '{ALICE}', '{WS}', 'webchat', 'c1', 'chat');
             {added}{new}{old}{forgotten}
             INSERT INTO companion_instructions (id, user_id, workspace_id, text, quote, state, retired_reason, retired_at) VALUES
               ('{REPLACED}', '{ALICE}', '{WS}', 'old rule', 'old rule', 'retired', 'replaced', now()),
               ('{SAVED}', '{ALICE}', '{WS}', 'new rule', 'new rule', 'active', NULL, NULL);
             INSERT INTO profiles (id, user_id, name, category, facts) VALUES ('{PERSONA}', '{ALICE}', 'Octi', 'assistant',
               '[{{\"key\": \"tone\", \"value\": \"dry\"}}, {{\"key\": \"extra:0\", \"value\": \"likes maps\"}}]');
             INSERT INTO skills (id, name, description, content, user_id) VALUES
               ('notes', 'Notes', 'How to write notes', 'new steps', '{ALICE}');",
            added = memory(ADDED, "added", ""),
            new = memory(NEW, "new", ""),
            old = memory(
                OLD,
                "old",
                &format!("UPDATE memories SET superseded_by = '{NEW}', archive_reason = 'superseded' WHERE id = '{OLD}';")
            ),
            forgotten = memory(
                FORGOTTEN,
                "forgotten",
                &format!("UPDATE memories SET valid_until = now(), archive_reason = 'contradicted' WHERE id = '{FORGOTTEN}';")
            ),
        ),
    )
    .await;
    let extra = json!({ "key": "extra:0", "value": "likes maps" });
    sql(
        pool,
        &[
            change(1, "memory_added", ADDED, &json!({})),
            change(2, "memory_replaced", NEW, &json!({ "old": OLD })),
            change(3, "memory_forgotten", FORGOTTEN, &json!({})),
            change(4, "instruction_saved", SAVED, &json!({ "replaced": REPLACED })),
            change(5, "instruction_retired", SAVED, &json!({})),
            change(6, "persona", PERSONA, &json!({ "before": { "fact:extra:0": null }, "after": { "fact:extra:0": extra } })),
            change(7, "skill", "notes", &json!({ "before": { "content": "old steps" }, "after": { "content": "new steps" } })),
            change(8, "skill", "notes", &json!({ "before": { "content": "x" }, "after": { "content": "not what is there" } })),
        ]
        .concat(),
    )
    .await;
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (token, id) in [("alice", ALICE), ("bob", BOB)] {
        let session = json!({
            "userId": id, "username": token, "isAdmin": false, "createdAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
        });
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(session_cache_key(token))
            .bind(session.to_string())
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn request(app: &Router, user: &str, method: &str, path: &str) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {user}"))
        .body(Body::empty())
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

async fn undo(app: &Router, user: &str, id: u8) -> StatusCode {
    let path =
        format!("/api/sessions/{CHAT}/self-changes/99999999-0000-4000-8000-0000000000{id:02}/undo");
    request(app, user, "POST", &path).await.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_change_is_taken_back_once_and_only_while_unchanged() {
    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let app = router(state);
    let list = format!("/api/sessions/{CHAT}/self-changes");

    // Someone else sees nothing and can undo nothing.
    let (_, seen) = request(&app, "bob", "GET", &list).await;
    assert_eq!(seen["changes"], json!([]));
    assert_eq!(undo(&app, "bob", 1).await, StatusCode::NOT_FOUND);
    let (status, seen) = request(&app, "alice", "GET", &list).await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["changes"].as_array().unwrap().len(), 8);
    assert_eq!(seen["changes"][0]["summary"], "line 1");

    // The added fact is retired.
    assert_eq!(undo(&app, "alice", 1).await, StatusCode::OK);
    assert_eq!(
        text(
            &pool,
            &format!("SELECT (valid_until IS NOT NULL)::text FROM memories WHERE id = '{ADDED}'")
        )
        .await,
        "true"
    );
    assert_eq!(undo(&app, "alice", 1).await, StatusCode::NOT_FOUND);
    // The replaced one comes back.
    assert_eq!(undo(&app, "alice", 2).await, StatusCode::OK);
    let live = format!(
        "SELECT string_agg(content, ',' ORDER BY content) FROM memories
          WHERE id IN ('{OLD}', '{NEW}') AND superseded_by IS NULL AND valid_until IS NULL"
    );
    assert_eq!(text(&pool, &live).await, "old");
    // And the forgotten one.
    assert_eq!(undo(&app, "alice", 3).await, StatusCode::OK);
    assert_eq!(
        text(&pool, &format!("SELECT coalesce(archive_reason, 'live') FROM memories WHERE id = '{FORGOTTEN}' AND valid_until IS NULL")).await,
        "live"
    );
    // The instruction goes and the one it replaced returns.
    assert_eq!(undo(&app, "alice", 4).await, StatusCode::OK);
    let instructions = format!(
        "SELECT string_agg(text || '=' || state, ',' ORDER BY text) FROM companion_instructions WHERE user_id = '{ALICE}'"
    );
    assert_eq!(
        text(&pool, &instructions).await,
        "new rule=retired,old rule=active"
    );
    // "Removed" no longer describes it: it was retired by the undo above.
    assert_eq!(undo(&app, "alice", 5).await, StatusCode::CONFLICT);
    assert_eq!(undo(&app, "alice", 6).await, StatusCode::OK);
    assert_eq!(
        text(
            &pool,
            &format!("SELECT jsonb_array_length(facts)::text FROM profiles WHERE id = '{PERSONA}'")
        )
        .await,
        "1"
    );
    // A skill that has moved on is left alone; the matching change applies.
    assert_eq!(undo(&app, "alice", 8).await, StatusCode::CONFLICT);
    assert_eq!(undo(&app, "alice", 7).await, StatusCode::OK);
    assert_eq!(
        text(&pool, "SELECT content FROM skills WHERE id = 'notes'").await,
        "old steps"
    );

    let (_, seen) = request(&app, "alice", "GET", &list).await;
    let undone: Vec<bool> = seen["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["undone"] == true)
        .collect();
    assert_eq!(undone, [true, true, true, true, false, true, true, false]);
    drop(pg);
}
