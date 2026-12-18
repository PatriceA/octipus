//! Context hooks on a real Postgres (Docker, label `octipus-rust-test=1`,
//! removed on drop): an eligible start injects the notes index and writes a
//! `context_turns` row that finishing completes truthfully; a group thread,
//! a room of another install (content storage off), a space, an email turn
//! and the recall module off get neither a block nor a record.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::type_complexity)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use octipus_core::config::Env;
use serde_json::Value;
use sqlx::PgPool;

use super::{Start, context_for_agent_start, note_tool_use};
use crate::AppState;
use crate::pipeline::Native;

const U: &str = "11111111-1111-4111-8111-0000000000c1";
const P: &str = "22222222-2222-4222-8222-0000000000c1";
const S: &str = "22222222-2222-4222-8222-0000000000c2";
const OWN: &str = "33333333-3333-4333-8333-0000000000c1";
const GROUP: &str = "33333333-3333-4333-8333-0000000000c2";
const REMOTE: &str = "33333333-3333-4333-8333-0000000000c3";
const SPACE: &str = "33333333-3333-4333-8333-0000000000c4";

async fn state(db: &PgPool, modules: &str) -> Arc<AppState> {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('modules.enabled', $1, 'json', 'modules')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(modules)
    .execute(db)
    .await
    .unwrap();
    Arc::new(
        AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    )
}

async fn seed(db: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO users (id, username, preferences) VALUES ('{U}', 'owner', '{{}}');
           INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind) VALUES
             ('{P}', '{U}', '{U}', 'default', 'Default', 'default', true, 'personal'),
             ('{S}', NULL, '{U}', 'team', 'Team', 'team', false, 'shared');
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, group_channel_id, context) VALUES
             ('{OWN}', '{U}', '{P}', 'web', 'c1', 'Own', NULL, '{{}}'),
             ('{GROUP}', '{U}', '{P}', 'telegram', 'c2', 'Group', '{GROUP}', '{{}}'),
             ('{REMOTE}', '{U}', '{P}', 'web', 'c3', 'Remote', NULL, '{{"remoteRoom":{{"roomId":"r"}}}}'),
             ('{SPACE}', '{U}', '{S}', 'web', 'c4', 'Space', NULL, '{{}}');
           INSERT INTO notes (user_id, workspace_id, slug, title, body, body_sha256, pinned) VALUES
             ('{U}', NULL, 'pricing', 'Pricing Policy', 'Enterprise costs 4,950 EUR.', 'x', true),
             ('{U}', '{P}', 'journal', 'Journal', 'Today.', 'x', false),
             ('{U}', '{S}', 'team', 'Team Secret', 'Not personal.', 'x', false);"#
    )))
    .execute(db)
    .await
    .unwrap();
}

fn start(session: &str, channel: Option<&str>) -> Start {
    Start {
        event: "turn_start",
        user_id: U.into(),
        workspace_id: Some(P.into()),
        session_id: session.into(),
        query: "What does the enterprise plan cost per year?".into(),
        role: Some("general".into()),
        channel: channel.map(str::to_owned),
        access_on_start: false,
    }
}

async fn rows(db: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM context_turns")
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn eligible_turns_inject_and_record_and_shared_ones_do_neither() {
    let (_pg, _, db) = common::start_pg().await;
    seed(&db).await;
    let state = state(&db, r#"["recall"]"#).await;

    let out = context_for_agent_start(&state, start(OWN, Some("web"))).await;
    assert!(out.text.contains("<notes-index>"), "{}", out.text);
    assert!(
        out.text.contains("The user keeps 2 notes in Octipus."),
        "{}",
        out.text
    );
    assert!(
        out.text
            .contains("Pinned: Pricing Policy\nRecently changed: Journal"),
        "{}",
        out.text
    );
    assert!(!out.text.contains("Team Secret"));
    let turn = out.turn.expect("a record");
    note_tool_use(OWN, "knowledge", "search_knowledge", None);
    note_tool_use(OWN, "notes", "write_note", None);
    turn.finish(&db, None, Some("See Pricing Policy."), Some("success"))
        .await;
    let (event, role, channel, hooks, injected, knowledge, notes, cited, used, outcome, finished): (
        String,
        String,
        String,
        String,
        i32,
        i32,
        i32,
        i32,
        Option<i32>,
        String,
        bool,
    ) = sqlx::query_as(
        "SELECT event, role, channel, hooks::text, injected_items, knowledge_tool_calls,
                notes_tool_calls, cited_items, used_items, outcome, finished_at IS NOT NULL
           FROM context_turns WHERE session_id = $1",
    )
    .bind(OWN)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        (event.as_str(), role.as_str(), channel.as_str()),
        ("turn_start", "general", "web")
    );
    // The notes index is listed, not counted or cited; recall needs an embedding model.
    let hooks: Value = serde_json::from_str(&hooks).unwrap();
    let kinds: Vec<(&str, &str)> = hooks
        .as_array()
        .unwrap()
        .iter()
        .map(|h| (h["kind"].as_str().unwrap(), h["status"].as_str().unwrap()))
        .collect();
    assert_eq!(kinds, [("recall", "skipped"), ("notes_index", "injected")]);
    assert_eq!(hooks[0]["reason"], "no_embedding_model");
    assert_eq!(hooks[1]["items"], serde_json::json!([]));
    assert_eq!(
        (injected, knowledge, notes, cited, used),
        (0, 1, 0, 0, None)
    );
    assert_eq!((outcome.as_str(), finished), ("success", true));

    // Others read the reply, nothing may be copied, a space, a forgeable
    // channel, or the module off: no block, no record.
    for (session, channel) in [
        (GROUP, None),
        (REMOTE, None),
        (SPACE, None),
        (OWN, Some("email")),
    ] {
        let out = context_for_agent_start(&state, start(session, channel)).await;
        assert!(
            out.text.is_empty() && out.turn.is_none(),
            "{session} {channel:?}"
        );
    }
    let off = state_off(&db).await;
    let out = context_for_agent_start(&off, start(OWN, None)).await;
    assert!(out.text.is_empty() && out.turn.is_none());
    assert_eq!(rows(&db).await, 1);
}

async fn state_off(db: &PgPool) -> Arc<AppState> {
    state(db, "[]").await
}
