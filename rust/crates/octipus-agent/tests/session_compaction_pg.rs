//! The root turn compacts its session where Node calls `maybeCompactSession`
//! (after the answer is stored), with Node's thresholds: a session past
//! `COMPACTION_MESSAGE_THRESHOLD` rows gets a checkpoint and a
//! `compaction_entries` row, a short one does not.
//!
//! Throwaway Postgres migrated with the repository's migrations (Docker,
//! labelled `octipus-rust-test=1`, removed when the test ends); the summary
//! model is a fixed-answer HTTP server in this process.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Pg, repo_root};
use futures_util::future::BoxFuture;
use octipus_agent::agent_manager::AgentManager;
use octipus_agent::hub::Hub;
use octipus_agent::root_turn::RootTurnRunner;
use octipus_agent::service::{
    AgentService, ChatStore, MessageOptions, PgChatStore, RootAgent, RootAgentFactory, TurnPlan,
};
use octipus_agent::session_compaction::{
    COMPACTION_MESSAGE_THRESHOLD, SessionCompactor, SummaryModel, SummaryModels,
};
use octipus_agent::{Agent, ChatModel, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig};
use octipus_models::registry::ModelRegistry;
use octipus_models::{ClassifiedError, Completion, Dialect, Provider, Request, Usage};
use serde_json::Value;
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const U: &str = "11111111-1111-4111-8111-111111111111";
const LONG: &str = "22222222-2222-4222-8222-222222222222";
const SHORT: &str = "33333333-3333-4333-8333-333333333333";
const ROOM: &str = "44444444-4444-4444-8444-444444444444";

/// The root model: answers every call with `ok`.
#[derive(Clone)]
struct Ok;

impl ChatModel for Ok {
    async fn complete(&self, _req: &Request) -> Result<Completion, ClassifiedError> {
        Result::Ok(Completion {
            content: "ok".into(),
            tool_calls: Vec::new(),
            finish_reason: "stop".into(),
            usage: Usage::default(),
            model: "fake-model".into(),
            request_id: None,
            latency_ms: 1,
            reasoning_content: None,
            provider_raw: None,
        })
    }
}

struct Factory;

impl RootAgentFactory for Factory {
    type Model = Ok;
    fn build(&self, _plan: &TurnPlan<'_>) -> Result<RootAgent<Ok>, String> {
        Result::Ok(RootAgent {
            agent: Agent::new(
                Ok,
                LoopConfig {
                    model: "fake-model".into(),
                    max_iterations: 3,
                    context_window: 128_000,
                    max_token_budget: 0,
                    tool_output_soft_cap: DEFAULT_TOOL_OUTPUT_SOFT_CAP,
                    retry_backoff: Duration::from_millis(1),
                },
                "sys",
                Vec::new(),
            ),
            model: "fake-model".into(),
            model_name: None,
            provider: "custom-openai".into(),
            lite: false,
            composed: None,
        })
    }
}

/// An OpenAI-compatible endpoint whose every completion is `SUMMARY`.
async fn fake_summarizer() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Result::Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let body = r#"{"id":"c","object":"chat.completion","model":"fake-summary","choices":[{"index":0,"message":{"role":"assistant","content":"SUMMARY"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/v1")
}

struct Models(PgPool, String);

impl SummaryModels for Models {
    fn summary_model<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<SummaryModel, String>> {
        Box::pin(async move {
            let row = ModelRegistry::new(self.0.clone())
                .get_default_model()
                .await
                .map_err(|e| e.to_string())?
                .ok_or("No model configured for session compaction")?;
            let provider = Provider::new("custom-openai", Dialect::OpenAi, self.1.clone(), None)
                .map_err(|e| e.message)?;
            Result::Ok(SummaryModel { row, provider })
        })
    }
}

async fn entries(pool: &PgPool, session: &str) -> Vec<(String, i32, String)> {
    sqlx::query_as(
        "SELECT summary, messages_summarized, coalesce(trigger_reason, '')
           FROM compaction_entries WHERE session_id = $1::uuid",
    )
    .bind(session)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn context_of(pool: &PgPool, session: &str) -> Value {
    let text: String = sqlx::query_scalar("SELECT context::text FROM sessions WHERE id = $1::uuid")
        .bind(session)
        .fetch_one(pool)
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn the_root_turn_compacts_a_session_past_the_threshold() {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations = octipus_db::read_migrations(&repo_root().join("src/db/migrations")).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let url = fake_summarizer().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{U}', 'u', 'u@example.test');
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES
           ('{LONG}', '{U}', 'api', 'a'), ('{SHORT}', '{U}', 'api', 'b');
         INSERT INTO model_config (name, provider, model_id, endpoint, is_enabled, is_default)
              VALUES ('summary', 'custom-openai', 'fake-summary', '{url}', true, true);
         INSERT INTO messages (session_id, role, content, created_at)
              SELECT '{LONG}', CASE WHEN i % 2 = 0 THEN 'user' ELSE 'assistant' END::message_role,
                     'message ' || i, now() - interval '1 hour' + i * interval '1 second'
                FROM generate_series(0, {}) AS i;
         INSERT INTO messages (session_id, role, content, created_at) VALUES
           ('{SHORT}', 'user', 'hello', now() - interval '1 hour'),
           ('{SHORT}', 'assistant', 'hi', now() - interval '59 minutes');",
        COMPACTION_MESSAGE_THRESHOLD - 1
    )))
    .execute(&pool)
    .await
    .unwrap();

    let compactor = Arc::new(SessionCompactor::new(
        pool.clone(),
        Arc::new(Models(pool.clone(), url)),
    ));
    let service = AgentService::new(
        RootTurnRunner::new(Hub::new(50), AgentManager::new(4)),
        Arc::new(PgChatStore(pool.clone())) as Arc<dyn ChatStore>,
        Factory,
    )
    .with_compactor(compactor);

    for session in [LONG, SHORT] {
        let r = service
            .handle_message(session, U, "next", MessageOptions::default())
            .await
            .unwrap();
        assert_eq!(r.response, "ok");
    }
    // The pass runs after the answer, not awaited by it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while entries(&pool, LONG).await.is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "no checkpoint");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let long = entries(&pool, LONG).await;
    // 302 rows: the last 6 are kept from a user row on (`boundary`).
    assert_eq!(
        long,
        vec![("SUMMARY".to_owned(), 296, "first-pass".to_owned())]
    );
    let context = context_of(&pool, LONG).await;
    assert_eq!(
        context["checkpoint"]["summary"],
        "[Context Summary - 296 earlier messages compacted]\n\nSUMMARY"
    );
    assert_eq!(context["compactionState"]["compactionIneffective"], false);
    // A short session is below both thresholds: no pass.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(entries(&pool, SHORT).await.is_empty());
    let short = context_of(&pool, SHORT).await;
    assert!(short.get("checkpoint").is_none());

    // `/compact` on a room: a room pass needs the requester of its turn.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO sessions (id, user_id, channel_type, channel_id, kind, room_visibility)
              VALUES ('{ROOM}', '{U}', 'api', 'r', 'room', 'private');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let compactor =
        SessionCompactor::new(pool.clone(), Arc::new(Models(pool.clone(), String::new())));
    assert_eq!(
        compactor.compact_session_command(Some(ROOM), "").await,
        "Compaction failed: Room compaction needs the requester of the turn that triggered it"
    );
    assert_eq!(
        compactor.compact_session_command(None, "x").await,
        "No active session to compact."
    );
    drop(pool);
    drop(pg);
}
