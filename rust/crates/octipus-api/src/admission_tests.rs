//! Per-user `concurrentAgents` quota at spawn (`willExceed`), on a real Postgres.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use octipus_agent::agent_manager::SpawnAdmission;

use super::Admission;

const USER: &str = "7a000000-0000-4000-8000-000000000001";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_override_caps_running_agents() {
    let (_pg, _, db) = common::start_pg().await;
    for q in [
        "INSERT INTO users (id, username) VALUES ($1::uuid, 'u')",
        "INSERT INTO user_quotas (user_id, max_concurrent_agents) VALUES ($1::uuid, 1)",
    ] {
        sqlx::query(q).bind(USER).execute(&db).await.unwrap();
    }
    let gate = Admission {
        state: std::sync::Weak::new(),
        db: db.clone(),
    };
    assert!(gate.concurrent_agents(USER).await.is_ok());
    sqlx::query("INSERT INTO agents (id, session_id, user_id, status) VALUES ('a', gen_random_uuid(), $1, 'running')")
        .bind(USER)
        .execute(&db)
        .await
        .unwrap();
    let err = gate.concurrent_agents(USER).await.unwrap_err();
    assert!(
        err.starts_with("Quota exceeded for concurrentAgents: 1/1"),
        "{err}"
    );
}
