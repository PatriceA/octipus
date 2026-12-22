//! Known issue #18: a NUL byte from a tool, a model or an error message
//! never breaks a write. Every `text` and `json`/`jsonb` value goes through
//! `text::storable` / `text::storable_json` (NUL → U+FFFD), and a tool row
//! that still cannot be saved reaches the agent as a tool error instead of
//! ending the worker. Throwaway Postgres (Docker, `octipus-rust-test=1`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::sync::Arc;

use common::{Pg, repo_root};
use octipus_agent::service::{ChatStore, NewMessage, PgChatStore, UsageContext, tool_sink};
use octipus_agent::text::{storable, storable_json};
use serde_json::json;
use sqlx::PgPool;

const USER: &str = "00000000-0000-4000-8000-0000000000c1";
const SESSION: &str = "00000000-0000-4000-8000-0000000000c2";

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{USER}', 'nul', 'nul@example.test');
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{SESSION}', '{USER}', 'webchat', 'nul-1');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    (pg, pool)
}

fn usage(session: &str) -> UsageContext {
    UsageContext {
        hidden: false,
        user_id: USER.into(),
        session_id: session.into(),
        agent_id: "agent-nul".into(),
        workspace_id: None,
        model_name: "m".into(),
        provider: "p".into(),
    }
}

#[tokio::test]
async fn nul_bytes_are_stored_as_replacement_characters_issue18() {
    let (_pg, pool) = migrated().await;
    let store: Arc<dyn ChatStore> = Arc::new(PgChatStore(pool.clone()));

    // A model message and its metadata (key and value) with NUL.
    store
        .create_message(
            NewMessage {
                session_id: SESSION.into(),
                role: "assistant",
                content: "model \0 text".into(),
                agent_id: Some("agent-nul".into()),
                metadata: json!({ "k\u{0}": "v\u{0}", "n": [1, "\u{0}"] }),
            },
            None,
        )
        .await
        .unwrap();
    // A tool result with NUL, through the loop's sink.
    let sink = tool_sink(Arc::clone(&store), usage(SESSION));
    assert_eq!(
        sink("call-1".into(), "t".into(), Ok("a\0b".into())).await,
        None
    );

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT content, metadata::text FROM messages WHERE session_id = $1::uuid ORDER BY created_at, role",
    )
    .bind(SESSION)
    .fetch_all(&pool)
    .await
    .unwrap();
    let contents: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert!(contents.contains(&"model \u{FFFD} text"), "{contents:?}");
    assert!(contents.contains(&"a\u{FFFD}b"), "{contents:?}");
    let meta: serde_json::Value =
        serde_json::from_str(&rows.iter().find(|r| r.0.starts_with("model")).unwrap().1).unwrap();
    assert_eq!(
        meta,
        json!({ "k\u{FFFD}": "v\u{FFFD}", "n": [1, "\u{FFFD}"] })
    );

    // The audit and event writers bind the same helpers.
    let data = json!({ "error": "worker said \u{0}" });
    sqlx::query(
        "INSERT INTO agent_events (agent_id, session_id, user_id, type, data) VALUES ('agent-nul', $1, $2, 'error', $3::jsonb)",
    )
    .bind(SESSION)
    .bind(USER)
    .bind(storable_json(&data))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details) VALUES ($1, 'agent_failed', 'agent', 'agent-nul', $2::jsonb)",
    )
    .bind(USER)
    .bind(storable_json(&data))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(storable("plain"), "plain");

    // A tool row that cannot be saved (here: a session id the column
    // refuses) is reported back without the payload, and nothing panics.
    let broken = tool_sink(Arc::clone(&store), usage("not-a-uuid"));
    let reason = broken("call-2".into(), "t".into(), Ok("secret\0payload".into()))
        .await
        .expect("a failed save is reported");
    assert!(!reason.contains("secret"), "{reason}");
}
