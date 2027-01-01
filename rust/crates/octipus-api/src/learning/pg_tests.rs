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
    Audience, Job, SkillItem, enqueue_turn_learning, file_skill, gather_evidence, gather_existing,
    process_job, session_audience,
};
use crate::AppState;
use crate::pipeline::Native;

const U: &str = "11111111-1111-4111-8111-0000000000d1";
const P: &str = "22222222-2222-4222-8222-0000000000d1";
const OWN: &str = "33333333-3333-4333-8333-0000000000d1";
const OTHER: &str = "22222222-2222-4222-8222-0000000000d2";
const SPACE: &str = "22222222-2222-4222-8222-0000000000d3";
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
#[allow(clippy::too_many_lines)] // one session followed from work to proposal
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
    let file = async |ws: Option<&str>| {
        let filed = file_skill(&state, &db, &item, U, ws, "learning:j:session:s").await;
        filed.unwrap()["status"].as_str().unwrap().to_owned()
    };
    // The same in another workspace is another proposal; what is known
    // everywhere is not proposed for one of them.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workspaces (id, user_id, slug, name, files_dir, kind) VALUES
           ('{OTHER}', '{U}', 'other', 'Other', 'other', 'personal'), ('{SPACE}', NULL, 's', 'S', 's', 'shared')"
    )))
    .execute(&db)
    .await
    .unwrap();
    for (ws, status) in [
        (Some(P), "proposed"),
        (Some(P), "duplicate"),
        (Some(OTHER), "proposed"),
        (Some(SPACE), "candidate"),
        (None, "duplicate"),
    ] {
        assert_eq!(file(ws).await, status, "{ws:?}");
    }
    let placed: Vec<Option<String>> =
        sqlx::query_scalar("SELECT workspace_id::text FROM skill_proposals ORDER BY created_at")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(placed, [Some(P.into()), Some(OTHER.into()), None]);
    let known = async |ws: &str| {
        let e = gather_existing(&db, U, ws, None).await.unwrap();
        e.value.to_string().matches("Fix the build").count()
    };
    assert_eq!((known(P).await, known(SPACE).await), (2, 1));
    sqlx::raw_sql("DELETE FROM skill_proposals WHERE workspace_id IS NULL")
        .execute(&db)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO skills (id, name, description, user_id, workspace_id) VALUES ('here', 'Fix-the build', 'd', '{U}', '{OTHER}');
         UPDATE skill_proposals SET status = 'promoted' WHERE workspace_id = '{OTHER}'"
    )))
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(file(Some(OTHER)).await, "duplicate", "its skill is there");
    assert_eq!(file(None).await, "candidate");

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

const SAID: &str = "44444444-4444-4444-8444-0000000000d1";

/// A provider that reviews a chat with two similar facts of the user, so that
/// the second is judged; it keeps `(model, judge call)` of each chat call.
async fn reviewer() -> (String, Arc<std::sync::Mutex<Vec<(String, bool)>>>) {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    let seen: Arc<std::sync::Mutex<Vec<(String, bool)>>> = Arc::default();
    let rec = Arc::clone(&seen);
    let chat = move |Json(body): Json<Value>| {
        let judge = body["messages"].to_string().contains("CANDIDATE (");
        let model = body["model"].as_str().unwrap().to_owned();
        rec.lock().unwrap().push((model, judge));
        let memory = |content: &str, quote: &str| {
            json!({"factType": "preference", "kind": "preference", "content": content,
                   "confidence": 0.9, "quote": quote, "sources": [format!("message:{SAID}")]})
        };
        let answer = if judge {
            json!({"action": "NOOP"})
        } else {
            json!({"reason": "Preferences", "memories": [
                memory("The user prefers tabs for indentation", "I prefer tabs for indentation"),
                memory("The user prefers short names in code", "I prefer short names in code"),
            ]})
        };
        async move {
            Json(
                json!({"id": "c", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": answer.to_string()}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}}),
            )
        }
    };
    let embed = || async {
        Json(
            json!({"object": "list", "model": "e", "usage": {"prompt_tokens": 3, "total_tokens": 3},
                   "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2, 0.3]}]}),
        )
    };
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/embeddings", post(embed));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    // Ends with the test's runtime.
    tokio::spawn(async move { axum::serve(listener, app).await });
    (root, seen)
}

/// The check of a chat, and the judge of what it finds, ask the model of the
/// chat's workspace; for a chat without one the general model, although its
/// lessons go to the default workspace.
#[tokio::test]
async fn a_check_uses_the_model_of_the_chats_workspace_or_the_general_one() {
    let (_pg, _, db) = common::start_pg().await;
    let state = seed(&db).await;
    crate::note_embed::bind(&state);
    let (root, seen) = reviewer().await;
    let mine = format!("u/{U}/mine");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, topics, owner_user_id)
             SELECT n, p, n, '{root}' || path,
                    '{{"customProvider": {{"auth": {{"type": "none"}}, "pathOverride": "/chat/completions"}}}}'::jsonb,
                    true, t, o::uuid
               FROM (VALUES ('general', 'custom-openai', '/v1', ARRAY['background'], NULL), ('embedder', 'ollama', '', ARRAY['embedding'], NULL),
                            ('{mine}', 'custom-openai', '/v1', NULL, '{U}')) AS v(n, p, path, t, o);
           INSERT INTO workspace_models (workspace_id, scope, name, slot, model_name)
             VALUES ('{P}', 'topic', 'background', 'primary', '{mine}');
           INSERT INTO messages (id, session_id, role, content)
             VALUES ('{SAID}', '{OWN}', 'user', 'I prefer tabs for indentation. I prefer short names in code.')"#
    )))
    .execute(&db)
    .await
    .unwrap();
    for (workspace, model) in [(None, "general"), (Some(P), mine.as_str())] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(
            "DELETE FROM memories; DELETE FROM background_jobs; DELETE FROM cost_log".to_owned(),
        ))
        .execute(&db)
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET workspace_id = $2::uuid WHERE id = $1::uuid")
            .bind(OWN)
            .bind(workspace)
            .execute(&db)
            .await
            .unwrap();
        seen.lock().unwrap().clear();
        let id = queue(&db, OWN, U).await;
        let job = Job {
            id: id.clone(),
            workspace_id: workspace.map(Into::into),
            ..job("", OWN, U)
        };
        process_job(&state, &db, &job).await;
        let (status, stg, _) = stage(&db, &id).await;
        let result: Option<String> =
            sqlx::query_scalar("SELECT result::text FROM background_jobs WHERE id = $1::uuid")
                .bind(&id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            (status.as_str(), stg.as_str()),
            ("done", "checked"),
            "{result:?}"
        );
        let asked = std::mem::take(&mut *seen.lock().unwrap());
        let model = model.to_owned();
        assert_eq!(asked, [(model.clone(), false), (model.clone(), true)]);
        // Both calls count, against the user when the model is their own.
        let used: Vec<(String, String, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT request_type, model_name, workspace_id::text, funding::text, input_tokens::bigint
               FROM cost_log WHERE user_id = $1::uuid AND model_name <> 'embedder' ORDER BY 1",
        )
        .bind(U)
        .fetch_all(&db)
        .await
        .unwrap();
        let paid = if workspace.is_some() {
            "own"
        } else {
            "install"
        };
        let row = |job: &str| {
            let of = workspace.map(str::to_owned);
            (job.to_owned(), model.clone(), of, paid.to_owned(), 100)
        };
        assert_eq!(used, [row("learning_review"), row("memory_extraction")]);
    }
}

/// Lessons learned in a protected chat: a remote embedder does not get them, a
/// local model merges two of them, and a review on a remote model is not shown
/// what its own chat could not hold.
#[tokio::test]
async fn lessons_of_a_protected_chat_stay_off_remote_models() {
    use crate::protection_policy::pg_tests::{OPEN, SHUT, USER, WS, World};
    let w = World::start().await;
    let file = async |text: &str, session: &str| {
        let lesson = super::Lesson {
            title: format!("{text} title"),
            content: format!("{text} is how the door is locked"),
            kind: "fact",
            extends: None,
        };
        super::file_lesson(&w.db, &lesson, USER, WS, session, "job")
            .await
            .unwrap();
    };
    file("LESSON-OPEN", OPEN).await;
    file("LESSON-ONE", SHUT).await;
    file("LESSON-TWO", SHUT).await;
    assert_eq!(w.models.readers("LESSON-OPEN"), ["embedder"]);
    assert_eq!(w.models.readers("LESSON-ONE"), Vec::<String>::new());
    let shown = async |ceiling| {
        let existing = super::gather_existing(&w.db, USER, WS, ceiling)
            .await
            .unwrap();
        ["LESSON-OPEN", "LESSON-ONE"].map(|m| existing.value.to_string().contains(m))
    };
    assert_eq!(shown(Some(1)).await, [true, false]);
    assert_eq!(shown(None).await, [true, true]);

    // Two of one subject, found alike by an earlier local embedder.
    w.exec(
        "DELETE FROM embeddings;
         INSERT INTO embeddings (user_id, workspace_id, purpose, source_id, content, embedding, model, content_sha256, embedding_version)
           SELECT user_id, workspace_id, 'lesson', 'note:' || id, body, '[0.1,0.2,0.3]', 'embedder', body_sha256, 'embedder'
             FROM notes WHERE body LIKE 'LESSON-ONE%' OR body LIKE 'LESSON-TWO%'",
    )
    .await;
    *w.models.answer.lock().unwrap() = serde_json::json!({"verdict": "merged", "title": "Doors",
        "content": "LESSON-MERGED one way to lock"})
    .to_string();
    let merged = crate::routes::skill_proposals::consolidate::consolidate(&w.state, USER)
        .await
        .unwrap();
    assert_eq!(merged.notes_merged, 1);
    assert_eq!(w.models.readers("LESSON-ONE"), ["local-chat"]);
    assert_eq!(w.models.readers("LESSON-MERGED"), Vec::<String>::new());
}

/// Once a chat holds a guest's row, what its agents did cannot be told from
/// work for the guest: a pipeline's stage and a running swarm's child name no
/// turn. No lesson review reads any of it, and the owner's facts are read with
/// only what the owner typed for context.
#[tokio::test]
async fn a_chat_with_a_guests_row_is_not_reviewed() {
    let (_pg, _, db) = common::start_pg().await;
    let state = seed(&db).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        r#"INSERT INTO messages (session_id, role, content, agent_id, metadata) VALUES
             ('{OWN}', 'user', 'also run the tests', NULL, '{{}}'),
             ('{OWN}', 'user', 'guest-words', 'g1', '{{"trigger":"guest"}}'),
             ('{OWN}', 'assistant', 'guest-answer', 'g1', '{{}}');
           INSERT INTO agent_events (agent_id, session_id, user_id, type, data)
             SELECT a, '{OWN}', '{U}', 'observation', '{{"type":"cli_tool_result"}}'::jsonb
               FROM unnest(ARRAY['pipeline-stage', 'running-child']) a, generate_series(1, 40);"#
    )))
    .execute(&db)
    .await
    .unwrap();

    enqueue_turn_learning(&state, &db, OWN, "a1").await.unwrap();
    assert_eq!(queued(&db).await.unwrap(), 0);
    // Nor is a check asked for by hand, or queued before the guest wrote.
    let id = queue(&db, OWN, U).await;
    process_job(
        &state,
        &db,
        &Job {
            id: id.clone(),
            ..job("", OWN, U)
        },
    )
    .await;
    let (status, stg, err) = stage(&db, &id).await;
    assert_eq!(
        (status.as_str(), stg.as_str()),
        ("done", "skipped_guest"),
        "{err:?}"
    );

    let owner: String =
        sqlx::query_scalar("SELECT id::text FROM messages WHERE content = 'please fix the build'")
            .fetch_one(&db)
            .await
            .unwrap();
    let context = crate::meta_tools::recent_context(&db, OWN, &owner)
        .await
        .unwrap();
    assert_eq!(
        context,
        [("user".to_owned(), "also run the tests".to_owned())]
    );
}
