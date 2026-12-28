//! Root turns leave Node's trajectory records (`TrajectoryRecorder` in
//! `runTurn`): one JSONL line under `<workspace>/trajectories/<UTC day>.jsonl`
//! and one `trajectory_runs` row per answered or failed turn, none for a
//! command; the row names the user's default workspace when the session has
//! none.
//!
//! Throwaway Postgres migrated with the repository's migrations (Docker,
//! labelled `octipus-rust-test=1`, removed when the test ends).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Pg, repo_root};
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use octipus_agent::agent_manager::AgentManager;
use octipus_agent::hub::Hub;
use octipus_agent::root_turn::RootTurnRunner;
use octipus_agent::service::{
    AgentService, ChatStore, MessageOptions, PgChatStore, RootAgent, RootAgentFactory,
    TrajectorySink, TurnPlan,
};
use octipus_agent::trajectories::trace::{FinishedTrace, TraceHost, TraceScope};
use octipus_agent::trajectories::{Mask, Outcome};
use octipus_agent::{Agent, ChatModel, DEFAULT_TOOL_OUTPUT_SOFT_CAP, LoopConfig};
use octipus_core::{ClassifiedError, FailoverReason, RecoveryAction};
use octipus_models::{Completion, Request, Usage};
use serde_json::Value;
use sqlx::PgPool;

const U: &str = "11111111-1111-4111-8111-111111111111";
const W: &str = "55555555-5555-4555-8555-555555555555";
const S: &str = "22222222-2222-4222-8222-222222222222";

/// Answers every call with `ok`, but `explode` with an error and `hang`
/// never.
#[derive(Clone)]
struct Ok;

impl ChatModel for Ok {
    async fn complete(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let asked = req.messages.last().map_or("", |m| m.content.as_str());
        if asked.contains("explode") {
            return Err(ClassifiedError::new(
                FailoverReason::EndpointUnreachable,
                RecoveryAction::RetryNow,
                "ECONNREFUSED",
            ));
        }
        if asked.contains("hang") {
            std::future::pending::<()>().await;
        }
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

/// Builds an `Ok` root, or fails the turn when the message is `boom`.
struct Factory;

impl RootAgentFactory for Factory {
    type Model = Ok;
    async fn build(&self, plan: &TurnPlan<'_>) -> Result<RootAgent<Ok>, String> {
        if plan.message == "boom" {
            return Err("no model".into());
        }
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

async fn runs(pool: &PgPool, want: i64) -> Vec<Value> {
    // Finalize is not awaited by the turn (Node: `.catch(...)`), so wait for it.
    for _ in 0..100 {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM trajectory_runs")
            .fetch_one(pool)
            .await
            .unwrap();
        if n >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sqlx::query_scalar::<_, String>(
        "SELECT jsonb_build_object('user', user_id::text, 'workspace', workspace_id::text,
                'session', root_session_id::text, 'outcome', outcome::text, 'tokens', total_tokens,
                'path', jsonl_path, 'line', jsonl_line, 'ordered', started_at <= ended_at)::text
           FROM trajectory_runs ORDER BY jsonl_line",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|t| serde_json::from_str(t).unwrap())
    .collect()
}

/// The user, their default workspace and a session without one.
async fn database() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    // A session without a workspace: the row names the user's default.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{U}', 'u', 'u@example.test');
         INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir, is_default)
              VALUES ('{W}', '{U}', 'personal', 'A', 'a', 'a', true);
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{S}', '{U}', 'api', 'a');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    (pg, pool)
}

fn service(pool: &PgPool, root: PathBuf) -> AgentService<Factory> {
    AgentService::new(
        RootTurnRunner::new(Hub::new(50), AgentManager::new(4)),
        Arc::new(PgChatStore(pool.clone())) as Arc<dyn ChatStore>,
        Factory,
    )
    .with_trajectories(TrajectorySink {
        db: pool.clone(),
        root: Arc::new(move || {
            let root = root.clone();
            Box::pin(async move { root })
        }),
        mask: Arc::new(|user, ws| {
            assert_eq!((user.as_str(), ws.as_deref()), (U, Some(W)));
            Box::pin(async { Some(Arc::new(|s: &str| s.replace("boom", "[X]")) as Mask) })
        }),
    })
}

#[tokio::test]
async fn root_turns_are_recorded_like_node() {
    let (pg, pool) = database().await;
    let dir = tempfile::tempdir().unwrap();
    let root: PathBuf = dir.path().to_path_buf();
    let service = service(&pool, root);
    let send = |m: &'static str| {
        let service = &service;
        async move {
            service
                .handle_message(S, U, m, MessageOptions::default())
                .await
                .unwrap()
        }
    };

    assert_eq!(send("write to a@b.de please").await.response, "ok");
    let first = runs(&pool, 1).await;
    // A command is answered before the root runs: nothing is recorded.
    send("/help").await;
    send("boom").await;
    let all = runs(&pool, 2).await;
    drop(pg);

    let path = dir
        .path()
        .join("trajectories")
        .join(format!("{}.jsonl", chrono::Utc::now().format("%Y-%m-%d")));
    assert_eq!(first.len(), 1);
    assert_eq!(all.len(), 2, "{all:?}");
    for (row, (outcome, line)) in all.iter().zip([("success", 1), ("failure", 2)]) {
        assert_eq!(row["user"], U);
        assert_eq!(row["workspace"], W);
        assert_eq!(row["session"], S);
        assert_eq!(row["outcome"], outcome);
        assert_eq!(row["tokens"], 0);
        assert_eq!(row["line"], line);
        assert_eq!(row["ordered"], true);
        assert_eq!(row["path"], path.to_string_lossy().as_ref());
    }

    let lines: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    let ok = &lines[0];
    assert_eq!(ok["schemaVersion"], 1);
    assert_eq!(ok["userMessage"], "write to [EMAIL] please");
    assert_eq!(ok["finalResponse"], "ok");
    assert_eq!(ok["piiRedacted"], true);
    assert_eq!(ok["outcome"], "success");
    assert_eq!(ok["classification"]["type"], "casual");
    assert!(ok.get("failureReason").is_none());
    let failed = &lines[1];
    assert_eq!(failed["outcome"], "failure");
    assert_eq!(failed["userMessage"], "[X]");
    assert_eq!(failed["failureReason"], "no model");
    assert_eq!(failed["finalResponse"], "");
    assert_eq!(failed["piiRedacted"], false);
    // Node's failure path never sets the classification.
    assert_eq!(
        failed["classification"],
        serde_json::json!({"confidence": 0})
    );
}

type Stored = Arc<Mutex<Vec<(String, Outcome, String)>>>;

struct Scope(Stored);

impl TraceScope for Scope {
    fn limit(&self) -> usize {
        usize::MAX
    }
    fn store(&self, t: FinishedTrace) -> BoxFuture<'static, Option<String>> {
        self.0
            .lock()
            .unwrap()
            .push((t.run.agent_id, t.outcome, t.final_response));
        async { Some("trajectories/traces/x".to_owned()) }.boxed()
    }
    // The child agents' files, of which there are none here.
    fn discard(&self) {}
}

/// Every turn that ran an agent stores one trace with how it ended; a
/// command, a turn that never reached its agent, one whose conversation was
/// cleared meanwhile and a room's turn store none.
#[tokio::test]
async fn a_trace_says_how_the_turn_ended() {
    let (pg, pool) = database().await;
    let dir = tempfile::tempdir().unwrap();
    let stored: Stored = Arc::default();
    let sink = Arc::clone(&stored);
    let host: TraceHost = Arc::new(move |turn| {
        assert_eq!(turn.workspace_id, W);
        let scope: Arc<dyn TraceScope> = Arc::new(Scope(Arc::clone(&sink)));
        async { Some(scope) }.boxed()
    });
    let service = service(&pool, dir.path().to_path_buf()).with_traces(host);
    let send = |m: &'static str, opts: MessageOptions| service.handle_message(S, U, m, opts);
    // While the model hangs, `stop` or clear the session.
    let interrupt = |clear: bool| {
        let (pool, service) = (pool.clone(), &service);
        async move {
            while service.runner.manager.get_by_user(U).is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            if clear {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "UPDATE sessions SET context = jsonb_build_object('conversationGeneration', 'new') WHERE id = '{S}'"
                )))
                .execute(&pool)
                .await
                .unwrap();
            }
            let _ = service.runner.manager.stop_session(S, None);
        }
    };
    let plain = MessageOptions::default;

    send("hello", plain()).await.unwrap();
    send("/help", plain()).await.unwrap();
    send("boom", plain()).await.unwrap();
    send("explode", plain()).await.unwrap();
    let room = MessageOptions {
        group_context: Some("others said".into()),
        ..plain()
    };
    send("hello", room).await.unwrap();
    let (stopped, ()) = tokio::join!(send("hang", plain()), interrupt(false));
    stopped.unwrap();
    // One record per turn but the command.
    runs(&pool, 5).await;
    let (cleared, ()) = tokio::join!(send("hang", plain()), interrupt(true));
    cleared.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut outcomes: Vec<(Outcome, String)> = stored
        .lock()
        .unwrap()
        .iter()
        .map(|(_, o, text)| (*o, text.clone()))
        .collect();
    outcomes.sort_by_key(|(o, _)| o.as_str());
    let kinds: Vec<Outcome> = outcomes.iter().map(|(o, _)| *o).collect();
    assert_eq!(
        kinds,
        [Outcome::Cancelled, Outcome::Failure, Outcome::Success],
        "{outcomes:?}"
    );
    assert_eq!(outcomes[2].1, "ok");
    drop(pg);
}
