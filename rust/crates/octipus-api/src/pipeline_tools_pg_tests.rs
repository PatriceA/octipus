//! Who can answer the prompts of a pipeline that a turn starts, on a real
//! Postgres (Docker, label `octipus-rust-test=1`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use super::*;

const USER: &str = "61616161-6161-4616-8616-000000000001";
const WS: &str = "61616161-6161-4616-8616-000000000002";
const PLAIN: &str = "61616161-6161-4616-8616-000000000003";
const ASKS: &str = "61616161-6161-4616-8616-000000000004";

/// A pipeline of an unattended turn is unattended, unless the environment
/// lets background work ask; a monitor's always is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipeline_asks_when_the_turn_that_starts_it_may() {
    let (pg, _url, db) = common::start_pg().await;
    let root = tempfile::tempdir().unwrap();
    let environments = json!([{
        "id": "asks", "name": "asks", "userId": USER, "workspaceId": null,
        "backend": "host", "hostIdentity": true,
        "roots": [std::fs::canonicalize(root.path()).unwrap()],
        "enabled": true, "authority": "account", "background": "ask",
        "approval": "ask", "revision": 1,
    }]);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO users (id, username) VALUES ('{USER}', 'owner');
          INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind)
            VALUES ('{WS}', '{USER}', '{USER}', 'default', 'Default', 'default', true, 'personal');
          INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, context) VALUES
            ('{PLAIN}', '{USER}', '{WS}', 'webchat', 'a', '{{}}'),
            ('{ASKS}', '{USER}', '{WS}', 'webchat', 'b', '{{"executionEnvironmentId": "asks"}}');"#
    )))
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO settings (key, value, value_type, category) VALUES ('security.executionEnvironments', $1, 'json', 'security')")
        .bind(environments.to_string())
        .execute(&db)
        .await
        .unwrap();
    let native = crate::pipeline::Native::new(db.clone(), std::collections::HashMap::default());
    let state = Arc::new(AppState::new(None, None).unwrap().with_native(native));
    for (session, monitor, unattended, nobody) in [
        (PLAIN, false, false, false),
        (PLAIN, false, true, true),
        (ASKS, false, true, false),
        (ASKS, true, true, true),
    ] {
        let caller = Caller {
            state: Arc::downgrade(&state),
            db: db.clone(),
            user_id: USER.into(),
            session_id: session.into(),
            workspace_id: Some(WS.into()),
            parent: crate::turn_tools::AgentRef::Fixed("a1".into()),
            original_request: String::new(),
            monitor,
            unattended,
            asked: crate::turn_tools::Asked::Nobody,
        };
        let is = nobody_answers(&caller, &state).await.unwrap();
        assert_eq!(is, nobody, "{session} {monitor} {unattended}");
    }
    db.close().await;
    drop(pg);
}
