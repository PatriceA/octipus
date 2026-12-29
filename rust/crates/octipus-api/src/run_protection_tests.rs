//! A remote model for tests of what reaches it: it can act as a run whose
//! tool read protected data (its first answer raises every session to level 4
//! and asks for a tool), so the next call of the run must not arrive.

use std::sync::{Arc, Mutex};

use axum::response::IntoResponse;
use octipus_models::content::Content;
use octipus_models::registry::ModelRegistry;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;
use crate::agent_host::KeyedProvider;
use crate::pipeline::Native;

#[path = "../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

pub(crate) const USER: &str = "7a000000-0000-4000-8000-000000000001";
pub(crate) const WORKSPACE: &str = "7a000000-0000-4000-8000-000000000002";

pub(crate) struct Rig {
    _pg: common::Pg,
    pub(crate) db: PgPool,
    pub(crate) state: Arc<AppState>,
    /// The messages of every request the model got.
    pub(crate) sent: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    /// A session of [`USER`] at `level`.
    pub(crate) async fn session(&self, level: i16) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, protection_level)
             VALUES ($1::uuid, $2::uuid, $3::uuid, 'api', $1, $4)",
        )
        .bind(&id)
        .bind(USER)
        .bind(WORKSPACE)
        .bind(level)
        .execute(&self.db)
        .await
        .unwrap();
        id
    }

    pub(crate) fn hits(&self) -> usize {
        self.sent.lock().unwrap().len()
    }

    /// One call reached the model, and the run's next one was refused.
    pub(crate) fn assert_stopped(&self, error: &str) {
        assert_eq!(self.hits(), 1, "{error}");
        assert!(error.contains("protection level 4"), "{error}");
    }

    pub(crate) async fn exec(&self, sql: &str) {
        sqlx::raw_sql(AssertSqlSafe(sql.to_owned()))
            .execute(&self.db)
            .await
            .unwrap();
    }
}

async fn model(db: PgPool, sent: Arc<Mutex<Vec<String>>>, raises: bool) -> String {
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let (db, sent) = (db.clone(), Arc::clone(&sent));
            async move {
                let call = {
                    let mut sent = sent.lock().unwrap();
                    sent.push(body["messages"].to_string());
                    sent.len()
                };
                let (message, finish) = if raises && call == 1 {
                    sqlx::query("UPDATE sessions SET protection_level = 4")
                        .execute(&db)
                        .await
                        .unwrap();
                    let calls = json!([{ "index": 0, "id": "c1", "type": "function",
                        "function": { "name": "lookup", "arguments": "{}" } }]);
                    (
                        json!({ "role": "assistant", "content": "", "tool_calls": calls }),
                        "tool_calls",
                    )
                } else {
                    (json!({ "role": "assistant", "content": "done" }), "stop")
                };
                let usage =
                    json!({ "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 });
                let reply = |object: &str, key: &str| {
                    let mut choice = json!({ "index": 0, "finish_reason": finish });
                    choice[key] = message.clone();
                    json!({ "id": "c", "object": object, "created": 0, "model": body["model"],
                        "choices": [choice], "usage": usage })
                };
                if body["stream"] == json!(true) {
                    let chunk = reply("chat.completion.chunk", "delta");
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                    )
                        .into_response()
                } else {
                    axum::Json(reply("chat.completion", "message")).into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    origin
}

/// An install with the protection module on whose default model is remote.
/// `raises`: its first answer raises the sessions and asks for a tool.
pub(crate) async fn rig(raises: bool) -> Rig {
    let (pg, _url, db) = common::start_pg().await;
    let env = octipus_core::config::Env::from([(
        "MASTER_KEY".to_owned(),
        "run-test-master-key-0123456789abcdef".to_owned(),
    )]);
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_dark_groups(vec!["agents".into(), "chat".into()])
            .with_native(Native::new(db.clone(), env)),
    );
    // The router starts the agent host runs live on.
    let _ = crate::router(Arc::clone(&state));
    let sent = Arc::default();
    let origin = model(db.clone(), Arc::clone(&sent), raises).await;
    let rig = Rig {
        _pg: pg,
        db,
        state,
        sent,
    };
    rig.exec(&format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{USER}', 'owner', true);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir) VALUES ('{WORKSPACE}', '{USER}', 'w', 'W', 'w');
         INSERT INTO settings (key, value, value_type, category)
         VALUES ('modules.enabled', '[\"protection\",\"artifacts\",\"mail\",\"inbox\"]', 'json', 'test');"
    ))
    .await;
    sqlx::query(
        "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools)
         VALUES ('remote', 'custom-openai', 'remote-model', $1, $2::jsonb, true, true, true)",
    )
    .bind(format!("{origin}/v1"))
    .bind(
        json!({ "customProvider": { "auth": { "type": "none" }, "pathOverride": "/chat/completions" },
                "dataPolicy": { "hosting": "cloud" } })
        .to_string(),
    )
    .execute(&rig.db)
    .await
    .unwrap();
    rig
}

/// A background job's model, a plugin's that may see level 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_job_leaves_a_plugin_model_above_its_level() {
    let rig = rig(false).await;
    rig.exec(
        "INSERT INTO model_config (name, provider, model_id, topic_roles, metadata, is_enabled)
         VALUES ('plugin/demo/m', 'plugin', 'm', '{\"background\":\"primary\"}',
                 '{\"plugin\":{\"maxProtection\":1}}', true);",
    )
    .await;
    let row = ModelRegistry::new(rig.db.clone())
        .get_bound_plugin_model("plugin/demo/m")
        .await
        .unwrap()
        .unwrap();
    let job = |level| {
        let content = Content::of_level(Some(level));
        KeyedProvider::for_job(&rig.state, row.clone(), content, USER)
    };
    assert_eq!(job(1).await.unwrap().0.name, "plugin/demo/m");
    let refused = job(2).await.err().unwrap();
    assert!(refused.contains("receives at most level 1"), "{refused}");
    rig.exec(
        "INSERT INTO model_config (name, provider, model_id, endpoint, is_enabled)
         VALUES ('here', 'ollama', 'llama3', 'http://127.0.0.1:1', true);",
    )
    .await;
    assert_eq!(job(2).await.unwrap().0.name, "here");
}
