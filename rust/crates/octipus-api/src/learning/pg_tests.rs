//! The learning queue on a real Postgres: evidence is read from the
//! session's rows, group sessions are skipped, a foreign session fails the
//! job, a skill is filed once, and a turn enqueues a check only after enough
//! tool calls.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::Arc;

use octipus_core::config::Env;
use sqlx::PgPool;

use super::{
    Audience, Job, SkillItem, enqueue_turn_learning, file_skill, gather_evidence, process_job,
    session_audience,
};
use crate::AppState;
use crate::pipeline::Native;

const U: &str = "11111111-1111-4111-8111-0000000000d1";
const P: &str = "22222222-2222-4222-8222-0000000000d1";
const OWN: &str = "33333333-3333-4333-8333-0000000000d1";
const GROUP: &str = "33333333-3333-4333-8333-0000000000d2";

async fn seed(db: &PgPool) -> Arc<AppState> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO users (id, username, preferences) VALUES ('{U}', 'owner', '{{}}');
           INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind)
             VALUES ('{P}', '{U}', '{U}', 'default', 'Default', 'default', true, 'personal');
           INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, title, group_channel_id, context) VALUES
             ('{OWN}', '{U}', '{P}', 'web', 'c1', 'Own', NULL, '{{}}'),
             ('{GROUP}', '{U}', '{P}', 'telegram', 'c2', 'Group', '{GROUP}', '{{}}');
           INSERT INTO messages (session_id, role, content) VALUES
             ('{OWN}', 'user', 'please fix the build'),
             ('{OWN}', 'assistant', 'done');
           INSERT INTO agent_events (agent_id, session_id, user_id, type, data) VALUES
             ('a1', '{OWN}', '{U}', 'observation', '{{"results":[{{}},{{}}]}}'),
             ('a1', '{OWN}', '{U}', 'error', '{{"message":"boom"}}');"#
    )))
    .execute(db)
    .await
    .unwrap();
    Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(db.clone(), Env::new())),
    )
}

fn job(id: &str, session: &str, user: &str) -> Job {
    Job {
        id: id.into(),
        user_id: user.into(),
        workspace_id: Some(P.into()),
        payload: serde_json::json!({
            "sessionId": session, "trigger": "manual", "triggerKey": "k",
            "through": "2999-01-01T00:00:00.000Z",
        }),
    }
}

async fn queue(db: &PgPool, session: &str, user: &str) -> String {
    let id: String = sqlx::query_scalar(
        "INSERT INTO background_jobs (kind, status, user_id, workspace_id, title, payload)
         VALUES ('learning', 'running', $1::uuid, $2::uuid, 't', $3::jsonb) RETURNING id::text",
    )
    .bind(user)
    .bind(P)
    .bind(job("x", session, user).payload.to_string())
    .fetch_one(db)
    .await
    .unwrap();
    id
}

async fn queued(db: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM background_jobs WHERE payload->>'trigger' = 'substantial_turn'",
    )
    .fetch_one(db)
    .await
}

async fn stage(db: &PgPool, id: &str) -> (String, String, Option<String>) {
    sqlx::query_as("SELECT status, stage, error FROM background_jobs WHERE id = $1::uuid")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn learning_jobs_read_evidence_skip_shared_sessions_and_file_once() {
    let (_pg, _, db) = common::start_pg().await;
    let state = seed(&db).await;

    assert_eq!(
        session_audience(&db, OWN).await.unwrap(),
        Audience::Personal
    );
    assert_eq!(session_audience(&db, GROUP).await.unwrap(), Audience::Group);

    let evidence = gather_evidence(&db, U, OWN, "2999-01-01T00:00:00Z", None, 0, None)
        .await
        .unwrap();
    let kinds: Vec<&str> = evidence.iter().map(|e| e.kind).collect();
    assert!(
        kinds.contains(&"user") && kinds.contains(&"assistant"),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&"execution") && kinds.contains(&"request"),
        "{kinds:?}"
    );

    // A group session is skipped; a foreign owner fails the job.
    let group_job = queue(&db, GROUP, U).await;
    process_job(
        &state,
        &db,
        &Job {
            id: group_job.clone(),
            ..job("", GROUP, U)
        },
    )
    .await;
    let (status, stg, _) = stage(&db, &group_job).await;
    assert_eq!(
        (status.as_str(), stg.as_str()),
        ("done", "skipped_group_channel")
    );
    let own_job = queue(&db, OWN, U).await;
    let foreign = Job {
        id: own_job.clone(),
        ..job("", OWN, "99999999-9999-4999-8999-999999999999")
    };
    process_job(&state, &db, &foreign).await;
    let (status, stg, err) = stage(&db, &own_job).await;
    assert_eq!((status.as_str(), stg.as_str()), ("error", "failed"));
    assert!(err.unwrap().contains("ownership"));

    // The model is the one of the job's workspace.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO model_config (name, provider, model_id, is_enabled) VALUES ('off-model', 'openai', 'gpt-off', false);
         INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name) VALUES ('{P}', 'topic', 'background', 'primary', 'off-model')"
    )))
    .execute(&db)
    .await
    .unwrap();
    let own_job = queue(&db, OWN, U).await;
    process_job(
        &state,
        &db,
        &Job {
            id: own_job.clone(),
            ..job("", OWN, U)
        },
    )
    .await;
    let (_, stg, err) = stage(&db, &own_job).await;
    assert_eq!(stg, "failed");
    let err = err.unwrap();
    assert!(
        err.contains("uses the model 'off-model' for the topic 'background', but it is turned off"),
        "{err}"
    );

    // A learned skill is filed once; its second sighting is a duplicate.
    let item = SkillItem {
        name: "Fix the build".into(),
        description: "d".into(),
        content: "c".into(),
        signal: "correction",
    };
    let first = file_skill(&state, &db, &item, U, "learning:j:session:s")
        .await
        .unwrap();
    assert_eq!(first["status"], "proposed");
    let again = file_skill(&state, &db, &item, U, "learning:j:session:s")
        .await
        .unwrap();
    assert_eq!(again["status"], "duplicate");

    sqlx::query("DELETE FROM background_jobs")
        .execute(&db)
        .await
        .unwrap();
    // Two tool results are far below `reviewEveryToolCalls`: nothing queued.
    enqueue_turn_learning(&state, &db, OWN, "a1").await.unwrap();
    assert_eq!(queued(&db).await.unwrap(), 0);
    sqlx::query(
        "INSERT INTO agent_events (agent_id, session_id, user_id, type, data)
         SELECT 'a1', $1, $2, 'observation', '{\"type\":\"cli_tool_result\"}'::jsonb FROM generate_series(1, 40)",
    )
    .bind(OWN)
    .bind(U)
    .execute(&db)
    .await
    .unwrap();
    enqueue_turn_learning(&state, &db, OWN, "a1").await.unwrap();
    assert_eq!(queued(&db).await.unwrap(), 1);
    // Paced: the interval since the last check has not passed.
    enqueue_turn_learning(&state, &db, OWN, "a2").await.unwrap();
    assert_eq!(queued(&db).await.unwrap(), 1);
}
