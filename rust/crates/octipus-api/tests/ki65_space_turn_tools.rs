//! KI #65: a turn in a shared space (a room turn) carries Node's
//! `context.space`, so every tool call takes `routeApprovalFor`'s space
//! branch for its requester: an editor's read runs, a viewer, a guest's
//! write and a revoked member are refused with Node's texts, each read live
//! per call within one executor. Before, the turn executor built every
//! caller without a space scope and refused all calls in a space.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::Arc;

use octipus_api::AppState;
use octipus_api::pipeline::Native;
use octipus_api::turn_tools::{AgentRef, Turn, executor};
use serde_json::{Value, json};
use sqlx::PgPool;

const EDITOR: &str = "22222222-2222-4222-8222-222222222222";
const GUEST: &str = "33333333-3333-4333-8333-333333333333";
const VIEWER: &str = "44444444-4444-4444-8444-444444444444";
const SPACE: &str = "77777777-7777-4777-8777-777777777777";
const SESSION: &str = "88888888-8888-4888-8888-888888888888";

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap();
}

fn turn(user: &str) -> Turn {
    Turn {
        agent: AgentRef::Fixed("agent-1".into()),
        user_id: user.into(),
        session_id: SESSION.into(),
        workspace_id: Some(SPACE.into()),
        role: "general".into(),
        root: false,
        topic: Some("general".into()),
        model_name: None,
        funding: Some("own".into()),
        trigger: "user".into(),
        by_person: false,
        companion_revision: None,
    }
}

async fn run(state: &Arc<AppState>, user: &str, tool: &str, args: Value) -> Result<String, String> {
    let run = executor(state, turn(user)).await.unwrap();
    run(tool, args).unwrap().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn space_turn_tools_follow_the_requesters_live_membership() {
    let (pg, _url, pool) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    exec(
        &pool,
        &format!(
            "INSERT INTO users (id, username, preferences) VALUES
               ('{EDITOR}', 'editor', '{{}}'), ('{GUEST}', 'guest', '{{}}'), ('{VIEWER}', 'viewer', '{{}}');
             INSERT INTO workspaces (id, kind, name, slug, files_dir) VALUES ('{SPACE}', 'shared', 'Team', 'team', 'team');
             INSERT INTO workspace_members (workspace_id, user_id, role, scope) VALUES
               ('{SPACE}', '{EDITOR}', 'editor', NULL), ('{SPACE}', '{GUEST}', 'guest', '{{}}'::jsonb),
               ('{SPACE}', '{VIEWER}', 'viewer', NULL);
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id) VALUES
               ('{SESSION}', '{EDITOR}', '{SPACE}', 'webchat', 's');"
        ),
    )
    .await;
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category) VALUES ('workspace.rootPath', $1, 'string', 'test')",
    )
    .bind(root.path().to_string_lossy().to_string())
    .execute(&pool)
    .await
    .unwrap();
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(Native::new(
        pool.clone(),
        HashMap::from([(
            "MASTER_KEY".to_owned(),
            "test-only-master-key-0123456789abcdef".to_owned(),
        )]),
    )));
    let no_scope = "no space scope";

    // An editor's read runs in the space.
    let read = run(&state, EDITOR, "tasks__list_tasks", json!({})).await;
    assert!(
        !read
            .as_ref()
            .is_err_and(|e| e.contains(no_scope) || e.contains("refused")),
        "{read:?}"
    );

    // A viewer cannot run the agent at all.
    let viewer = run(&state, VIEWER, "tasks__list_tasks", json!({})).await;
    assert!(
        viewer
            .as_ref()
            .is_err_and(|e| e.contains("your role (viewer) cannot run the agent in this space")),
        "{viewer:?}"
    );

    // A guest reads and comments only.
    let guest = run(&state, GUEST, "shell__run", json!({"command": "true"})).await;
    assert!(
        guest.as_ref().is_err_and(|e| e.contains(
            "your role (guest) can only read and comment in this space; shell.run is not allowed"
        )),
        "{guest:?}"
    );

    // A member removed while the turn runs is refused at the next call of
    // the same executor.
    let editor = executor(&state, turn(EDITOR)).await.unwrap();
    exec(
        &pool,
        &format!("DELETE FROM workspace_members WHERE user_id = '{EDITOR}'"),
    )
    .await;
    let revoked = editor("tasks__list_tasks", json!({})).unwrap().await;
    assert!(
        revoked
            .as_ref()
            .is_err_and(|e| e.contains("you are no longer a member of this space")),
        "{revoked:?}"
    );
    pool.close().await;
    drop(pg);
}
