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

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
    COMPACTION_MESSAGE_THRESHOLD, CompactOptions, SessionCompactor, SummaryModel, SummaryModels,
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
    async fn build(&self, _plan: &TurnPlan<'_>) -> Result<RootAgent<Ok>, String> {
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
            model_from_workspace: false,
            provider: "custom-openai".into(),
            lite: false,
            attachments: Vec::new(),
            composed: None,
        })
    }
}

/// An OpenAI-compatible endpoint whose every completion is `SUMMARY`.
struct Summarizer {
    url: String,
    content: Arc<Mutex<String>>,
    calls: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Summarizer {
    async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Summarizer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fake_summarizer() -> Summarizer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let content = Arc::new(Mutex::new("SUMMARY".to_owned()));
    let calls = Arc::new(AtomicUsize::new(0));
    let (answer, count) = (content.clone(), calls.clone());
    let task = tokio::spawn(async move {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            let Result::Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let (answer, count) = (answer.clone(), count.clone());
            connections.spawn(async move {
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
                count.fetch_add(1, Ordering::SeqCst);
                let body = serde_json::json!({"id":"c","object":"chat.completion","model":"fake-summary",
                    "choices":[{"index":0,"message":{"role":"assistant","content":answer.lock().unwrap().clone()},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    Summarizer {
        url: format!("http://{addr}/v1"),
        content,
        calls,
        task,
    }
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
            Result::Ok(SummaryModel::of(row, provider))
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

async fn seeded_history(url: &str) -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{U}', 'u', 'u@example.test');
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES
           ('{LONG}', '{U}', 'api', 'a'), ('{SHORT}', '{U}', 'api', 'b');
         INSERT INTO model_config (name, provider, model_id, endpoint, is_enabled, is_default)
           VALUES ('summary', 'custom-openai', 'fake-summary', '{url}', true, true);
         INSERT INTO messages (session_id, role, content, created_at)
           SELECT '{LONG}', CASE WHEN i % 2 = 0 THEN 'user' ELSE 'assistant' END::message_role,
                  repeat('history ', 10), '2026-01-01'::timestamptz + i * interval '1 second'
             FROM generate_series(0, 299) AS i;"
    )))
    .execute(&pool)
    .await
    .unwrap();
    (pg, pool)
}

#[tokio::test]
async fn automatic_summary_failure_backs_off_but_manual_retry_preserves_other_sessions() {
    let model = fake_summarizer().await;
    *model.content.lock().unwrap() = String::new();
    let (pg, pool) = seeded_history(&model.url).await;
    let compactor = SessionCompactor::new(
        pool.clone(),
        Arc::new(Models(pool.clone(), model.url.clone())),
    );
    assert_eq!(
        compactor
            .maybe_compact_session(LONG, CompactOptions::default())
            .await,
        Err("Checkpoint summarization did not cover every chunk; conversation retained".into())
    );
    let failed = context_of(&pool, LONG).await;
    assert_eq!(failed["compactionState"]["failedPasses"], 1);
    assert!(failed["compactionState"]["lastFailedAt"].is_string());
    assert!(failed.get("checkpoint").is_none());
    assert!(entries(&pool, LONG).await.is_empty());
    let calls = model.calls.load(Ordering::SeqCst);
    assert!(calls > 0);
    assert!(
        !compactor
            .maybe_compact_session(LONG, CompactOptions::default())
            .await
            .unwrap()
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), calls);
    assert_eq!(context_of(&pool, LONG).await, failed);

    // Manual failures do not extend automatic backoff or change history.
    assert_eq!(
        compactor.compact_session_command(Some(LONG), "focus").await,
        "Compaction failed: Checkpoint summarization did not cover every chunk; conversation retained"
    );
    assert_eq!(context_of(&pool, LONG).await, failed);
    *model.content.lock().unwrap() = "SUMMARY".into();
    assert_eq!(
        compactor.compact_session_command(Some(LONG), "focus").await,
        octipus_agent::session_compaction::COMPACTED
    );
    let saved = context_of(&pool, LONG).await;
    assert!(saved["compactionState"].get("failedPasses").is_none());
    assert_eq!(
        entries(&pool, LONG).await,
        vec![("SUMMARY".into(), 294, "force".into())]
    );
    assert_eq!(context_of(&pool, SHORT).await, serde_json::json!({}));
    assert!(entries(&pool, SHORT).await.is_empty());
    let calls = model.calls.load(Ordering::SeqCst);
    for id in ["invalid-id", ROOM] {
        assert_eq!(
            compactor.compact_session_command(Some(id), "").await,
            octipus_agent::session_compaction::NOT_COMPACTED
        );
    }
    assert_eq!(model.calls.load(Ordering::SeqCst), calls);
    model.stop().await;
    pool.close().await;
    drop(pg);
}

/// Inject a clear while the summary model is resolved, after history was read.
/// No sleep or scheduler race: the generation changes before CAS is attempted.
struct ClearBeforeSummary(Models);

impl SummaryModels for ClearBeforeSummary {
    fn summary_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<SummaryModel, String>> {
        Box::pin(async move {
            sqlx::query("UPDATE sessions SET context = '{\"conversationGeneration\":\"new-generation\"}', native_conversation = NULL WHERE id = $1::uuid")
                .bind(session_id).execute(&self.0.0).await.unwrap();
            self.0.summary_model(session_id).await
        })
    }
}

#[tokio::test]
async fn clear_during_summary_never_publishes_old_generation_checkpoint() {
    let model = fake_summarizer().await;
    let (pg, pool) = seeded_history(&model.url).await;
    let compactor = SessionCompactor::new(
        pool.clone(),
        Arc::new(ClearBeforeSummary(Models(pool.clone(), model.url.clone()))),
    );
    assert_eq!(
        compactor.compact_session_command(Some(LONG), "").await,
        octipus_agent::session_compaction::NOT_COMPACTED
    );
    assert_eq!(
        context_of(&pool, LONG).await,
        serde_json::json!({"conversationGeneration":"new-generation"})
    );
    let native: Option<String> =
        sqlx::query_scalar("SELECT native_conversation::text FROM sessions WHERE id = $1::uuid")
            .bind(LONG)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(native.is_none());
    // Node keeps an audit entry even when publishing loses its generation CAS.
    assert_eq!(entries(&pool, LONG).await.len(), 1);
    assert_eq!(context_of(&pool, SHORT).await, serde_json::json!({}));
    model.stop().await;
    pool.close().await;
    drop(pg);
}

/// Parks the pass inside the session lock until the test releases it.
struct HeldSummary {
    models: Models,
    log: Arc<Mutex<Vec<&'static str>>>,
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: Arc<tokio::sync::Notify>,
}

impl SummaryModels for HeldSummary {
    fn summary_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<SummaryModel, String>> {
        Box::pin(async move {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            self.release.notified().await;
            self.log.lock().unwrap().push("pass-released");
            self.models.summary_model(session_id).await
        })
    }
}

/// Logs when the root turn builds its agent (after it read the session).
struct LoggingFactory(Arc<Mutex<Vec<&'static str>>>);

impl RootAgentFactory for LoggingFactory {
    type Model = Ok;
    async fn build(&self, plan: &TurnPlan<'_>) -> Result<RootAgent<Ok>, String> {
        self.0.lock().unwrap().push("turn-build");
        Factory.build(plan).await
    }
}

/// A root turn on a session whose compaction pass is running waits for the
/// pass (Node: both inside `withSessionConversation`), so neither publishes
/// a snapshot over the other at the same generation.
#[tokio::test]
async fn root_turn_waits_for_a_running_compaction_of_its_session() {
    let model = fake_summarizer().await;
    let (pg, pool) = seeded_history(&model.url).await;
    let log = Arc::new(Mutex::new(Vec::new()));
    let (tx, entered) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let compactor = Arc::new(SessionCompactor::new(
        pool.clone(),
        Arc::new(HeldSummary {
            models: Models(pool.clone(), model.url.clone()),
            log: Arc::clone(&log),
            entered: Mutex::new(Some(tx)),
            release: Arc::clone(&release),
        }),
    ));
    let pass = tokio::spawn({
        let compactor = Arc::clone(&compactor);
        async move {
            compactor
                .maybe_compact_session(LONG, CompactOptions::default())
                .await
        }
    });
    entered.await.unwrap();

    let service = Arc::new(AgentService::new(
        RootTurnRunner::new(Hub::new(50), AgentManager::new(4)),
        Arc::new(PgChatStore(pool.clone())) as Arc<dyn ChatStore>,
        LoggingFactory(Arc::clone(&log)),
    ));
    let mut turn = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service
                .handle_message(LONG, U, "next", MessageOptions::default())
                .await
        }
    });
    // Unlocked, the fake root model answers well inside this window.
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut turn)
            .await
            .is_err(),
        "the root turn ran while the pass held the session"
    );
    assert!(log.lock().unwrap().is_empty());

    release.notify_one();
    assert!(pass.await.unwrap().unwrap(), "the pass published");
    // The turn read the session after the pass: it cites the new checkpoint.
    assert_eq!(
        turn.await.unwrap().unwrap().response,
        "ok\n\n_Sources: session summary_"
    );
    assert_eq!(*log.lock().unwrap(), vec!["pass-released", "turn-build"]);
    assert!(context_of(&pool, LONG).await.get("checkpoint").is_some());
    model.stop().await;
    pool.close().await;
    drop(pg);
}

#[tokio::test]
async fn the_root_turn_compacts_a_session_past_the_threshold() {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    let model = fake_summarizer().await;
    let url = model.url.clone();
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
    while context_of(&pool, LONG).await.get("checkpoint").is_none() {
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
    model.stop().await;
    pool.close().await;
    drop(pg);
}

/// Soak on the database copy (item 2e2e9836): a session whose root CLI agent
/// owns the vendor conversation is left to the vendor, as Node's
/// `rootCliConversation` does. `agents.user_id` is TEXT; binding it as uuid
/// failed with `operator does not exist: text = uuid` on every such session.
#[tokio::test]
async fn a_root_cli_conversation_skips_compaction_without_a_type_error() {
    let model = fake_summarizer().await;
    let (pg, pool) = seeded_history(&model.url).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "UPDATE sessions SET context = '{{\"cliSessions\":{{\"claude\":{{\"generation\":\"\",\"ownerAgentId\":\"root-1\"}}}}}}'
           WHERE id = '{LONG}';
         INSERT INTO agents (id, session_id, user_id, metadata) VALUES ('root-1', '{LONG}', '{U}', '{{\"root\":\"true\"}}');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let compactor = SessionCompactor::new(
        pool.clone(),
        Arc::new(Models(pool.clone(), model.url.clone())),
    );
    assert_eq!(
        compactor
            .maybe_compact_session(LONG, CompactOptions::default())
            .await,
        Result::Ok(false)
    );
    assert!(entries(&pool, LONG).await.is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    model.stop().await;
    pool.close().await;
    drop(pg);
}
