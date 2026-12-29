//! The calls of background jobs and workers over protected content, against a
//! real Postgres and a recording provider: which model read what.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../tests/common/mod.rs"]
#[allow(clippy::duplicate_mod)]
mod common;

use std::sync::{Arc, Mutex};

use axum::{Json, Router, routing::post};
use octipus_agent::ChatModel as _;
use octipus_core::config::Env;
use octipus_models::content::Content;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use octipus_models::{Message, Request};
use octipus_tools::ToolContext;
use octipus_tools::browser::BrowserHost as _;
use octipus_tools::visual::VisualHost as _;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::agent_host::KeyedProvider;
use crate::pipeline::Native;

pub(crate) const USER: &str = "11111111-1111-4111-8111-0000000000e1";
pub(crate) const WS: &str = "22222222-2222-4222-8222-0000000000e1";
/// A conversation at level 3, and one with nothing protected in it.
pub(crate) const SHUT: &str = "33333333-3333-4333-8333-0000000000e3";
pub(crate) const OPEN: &str = "33333333-3333-4333-8333-0000000000e1";

/// The models an install has and what each was sent.
#[derive(Clone)]
pub(crate) struct Models {
    calls: Arc<Mutex<Vec<(String, String)>>>,
    /// What every chat call answers.
    pub(crate) answer: Arc<Mutex<String>>,
}

impl Models {
    /// `remote-chat` (the default, for background jobs and everyday),
    /// `local-chat`, and a remote `embedder` and `decider`, with protection on.
    #[allow(clippy::too_many_lines)] // the provider and the five models it serves
    pub(crate) async fn install(db: &PgPool) -> Self {
        let models = Self {
            calls: Arc::default(),
            answer: Arc::new(Mutex::new("other".into())),
        };
        let rec = |models: &Self, body: &Value| {
            let model = body["model"].as_str().unwrap_or_default().to_owned();
            models.calls.lock().unwrap().push((model, body.to_string()));
        };
        let (m, e, d) = (models.clone(), models.clone(), models.clone());
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| async move {
                    rec(&m, &body);
                    let answer = m.answer.lock().unwrap().clone();
                    Json(json!({"id": "c", "object": "chat.completion", "created": 0, "model": body["model"],
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": answer}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}))
                }),
            )
            .route(
                "/v1/embeddings",
                post(move |Json(body): Json<Value>| async move {
                    rec(&e, &body);
                    let n = body["input"].as_array().map_or(1, Vec::len);
                    let data: Vec<Value> = (0..n)
                        .map(|i| json!({"object": "embedding", "index": i, "embedding": [0.1, 0.2, 0.3]}))
                        .collect();
                    Json(json!({"object": "list", "model": "e", "data": data, "usage": {"prompt_tokens": 1, "total_tokens": 1}}))
                }),
            )
            .route(
                "/api/chat",
                post(move |Json(body): Json<Value>| async move {
                    rec(&d, &body);
                    Json(json!({"message": {"role": "assistant", "content": "A"},
                        "logprobs": [{"token": "A", "logprob": 0.95_f64.ln(), "top_logprobs": [
                            {"token": "A", "logprob": 0.95_f64.ln()}, {"token": "B", "logprob": 0.05_f64.ln()}]}]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        // Ends with the test's runtime.
        tokio::spawn(async move { axum::serve(listener, app).await });
        let custom = |hosting: &str| {
            json!({"customProvider": {"auth": {"type": "none"}, "pathOverride": "/chat/completions"},
                   "dataPolicy": {"hosting": hosting}})
            .to_string()
        };
        let remote =
            json!({"dataPolicy": {"hosting": "cloud", "retention": "none", "trainsOnInput": false}})
                .to_string();
        for (name, provider, path, metadata, default, topics) in [
            (
                "remote-chat",
                "custom-openai",
                "/v1",
                custom("cloud"),
                true,
                vec!["background", "everyday"],
            ),
            (
                "local-chat",
                "custom-openai",
                "/v1",
                custom("local"),
                false,
                vec![],
            ),
            (
                "embedder",
                "ollama",
                "",
                remote.clone(),
                false,
                vec!["embedding"],
            ),
            ("decider", "ollama", "", remote, false, vec!["decision"]),
        ] {
            let roles: serde_json::Map<String, Value> = topics
                .iter()
                .map(|t| ((*t).to_owned(), json!("primary")))
                .collect();
            sqlx::query(
                "INSERT INTO model_config (name, provider, model_id, endpoint, metadata, is_enabled, is_default, supports_tools, topics, topic_roles)
                 VALUES ($1, $2, $1, $3, $4::jsonb, true, $5, true, $6, $7::jsonb)",
            )
            .bind(name)
            .bind(provider)
            .bind(format!("{root}{path}"))
            .bind(metadata)
            .bind(default)
            .bind(topics)
            .bind(Value::Object(roles).to_string())
            .execute(db)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category)
             VALUES ('modules.enabled', '[\"protection\"]', 'json', 'modules')",
        )
        .execute(db)
        .await
        .unwrap();
        models
    }

    /// The models that were sent `marker`, each once.
    pub(crate) fn readers(&self, marker: &str) -> Vec<String> {
        let calls = self.calls.lock().unwrap();
        let mut out: Vec<String> = calls
            .iter()
            .filter(|(_, body)| body.contains(marker))
            .map(|(model, _)| model.clone())
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// An install of one user with a workspace and the two conversations.
pub(crate) struct World {
    _pg: common::Pg,
    pub(crate) db: PgPool,
    pub(crate) state: Arc<AppState>,
    pub(crate) models: Models,
}

impl World {
    pub(crate) async fn start() -> Self {
        let (pg, _, db) = common::start_pg().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO users (id, username) VALUES ('{USER}', 'owner');
             INSERT INTO workspaces (id, user_id, created_by, slug, name, files_dir, is_default, kind)
               VALUES ('{WS}', '{USER}', '{USER}', 'default', 'Default', 'default', true, 'personal');
             INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id, protection_level) VALUES
               ('{SHUT}', '{USER}', '{WS}', 'web', 'c3', 3), ('{OPEN}', '{USER}', '{WS}', 'web', 'c1', NULL);"
        )))
        .execute(&db)
        .await
        .unwrap();
        let models = Models::install(&db).await;
        let key = "test-only-master-key-0123456789abcdef";
        let env = Env::from([("MASTER_KEY".to_owned(), key.to_owned())]);
        let state = Arc::new(
            AppState::new(None, None)
                .unwrap()
                .with_native(Native::new(db.clone(), env)),
        );
        crate::note_embed::bind(&state);
        Self {
            _pg: pg,
            db,
            state,
            models,
        }
    }

    pub(crate) async fn row(&self, name: &str) -> ModelConfigRow {
        ModelRegistry::new(self.db.clone())
            .get_model(name)
            .await
            .unwrap()
            .unwrap()
    }

    pub(crate) async fn exec(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(&self.db)
            .await
            .unwrap();
    }
}

/// The conversation a request names counts, whatever the caller said of it:
/// the workers of a heartbeat, a plugin and an artifact.
#[tokio::test]
async fn a_request_carries_the_level_of_its_conversation() {
    let w = World::start().await;
    let ask = async |session: &str, text: &str| {
        let row = w.row("remote-chat").await;
        KeyedProvider::new(&w.state, row, Content::unprotected())
            .complete(&Request {
                model: "remote-chat".into(),
                messages: vec![Message::user(text)],
                session_id: Some(session.into()),
                ..Request::default()
            })
            .await
            .map(|c| c.content)
            .map_err(|e| e.message)
    };
    assert_eq!(ask(OPEN, "WORK-OPEN").await, Ok("other".into()));
    let refused = ask(SHUT, "WORK-SHUT").await.unwrap_err();
    assert!(refused.contains("protection level 3"), "{refused}");
    // A level raised in this process counts, stored or not.
    octipus_tools::session_level::SessionLevels::new(w.db.clone(), true).raise(OPEN, Some(4));
    assert!(ask(OPEN, "WORK-RAISED").await.is_err());
    assert_eq!(w.models.readers("WORK-"), ["remote-chat"]);
    assert_eq!(w.models.readers("WORK-SHUT"), Vec::<String>::new());
    assert_eq!(w.models.readers("WORK-RAISED"), Vec::<String>::new());
}

/// The page a browser shows is read by the decision model only where the
/// conversation's level lets it; a screenshot is refused with the reason.
#[tokio::test]
async fn pages_and_screenshots_follow_their_conversation() {
    let w = World::start().await;
    let host = crate::install_host::InstallHost::load(&w.state)
        .await
        .unwrap();
    let ctx = |session: &str| ToolContext {
        user_id: USER.into(),
        session_id: session.into(),
        ..ToolContext::default()
    };
    let question = json!({"login": {"type": "noul", "instructions": "The page asks for a login.",
        "criteria": {"true": "a login form", "false": "anything else"}}});
    for (session, text) in [(OPEN, "PAGE-OPEN"), (SHUT, "PAGE-SHUT")] {
        let state = json!({"text": text});
        host.decide_page_state(&ctx(session), state, question.clone())
            .await;
    }
    assert_eq!(w.models.readers("PAGE-OPEN"), ["decider"]);
    assert_eq!(w.models.readers("PAGE-SHUT"), Vec::<String>::new());

    let vision = octipus_models::image_lane::ModelRow {
        name: "remote-chat".into(),
        provider: "custom-openai".into(),
        model_id: "remote-chat".into(),
        ..Default::default()
    };
    let shot = host.complete(&vision, &ctx(SHUT), json!([]), 0.0).await;
    let refused = shot.unwrap_err();
    assert!(refused.contains("protection level 3"), "{refused}");
}
