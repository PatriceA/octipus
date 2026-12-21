//! Known issue #83 through the real walker on a throwaway Postgres (Docker,
//! labelled `octipus-rust-test=1`, removed on drop): a stage report that
//! quotes the vault placeholder syntax in a code span is stored as written,
//! handed to the next stage, and the run completes instead of pausing on
//! "Policy enforcement requires repair". Stage workers are scripted.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::sync::{Arc, Mutex};

use common::{Pg, repo_root};
use octipus_agent::pipeline::Stage;
use octipus_agent::pipeline_stops::StageCounters;
use octipus_agent::pipeline_walk::{
    Answer, Ask, PipelineEffects, PipelineManager, RunConfig, StageResult, StageRun, StageSpec,
};
use sqlx::PgPool;

const USER: &str = "00000000-0000-4000-8000-0000000000c3";
const SESSION: &str = "00000000-0000-4000-8000-0000000000d3";
const REPORT: &str = "Done. The tests cover `{{ secret:api_key }}` and `${vault.token}` \
    placeholders, which the shell tool refuses.";

#[derive(Default)]
struct Fx {
    /// The stage context each later stage received.
    seen: Mutex<Vec<(String, String)>>,
}

impl PipelineEffects for Fx {
    async fn run_stage(&self, run: StageRun) -> StageResult {
        self.seen
            .lock()
            .unwrap()
            .push((run.name.clone(), run.stage_context.clone()));
        let text = if run.name == "Report" {
            REPORT.to_owned()
        } else {
            "Next stage done.".to_owned()
        };
        StageResult::Reply {
            output: text.clone(),
            raw: text,
            tokens: 0,
            counters: StageCounters::default(),
        }
    }

    async fn ask(&self, _pipeline_id: &str, _ask: Ask) -> Answer {
        panic!("no stage asks");
    }
}

fn stage(name: &str) -> StageSpec {
    StageSpec {
        stage: Stage {
            name: name.into(),
            stage_type: None,
            max_retries: Some(1),
            retry_target_stage: None,
            loop_over_plan: false,
        },
        role: "general".into(),
        prompt_template: format!("{name}: {{{{previousOutput}}}}"),
        ..StageSpec::default()
    }
}

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{USER}', 'quotes', 'quotes@example.test');
         INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{SESSION}', '{USER}', 'webchat', 'quotes-1');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    (pg, pool)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stage_report_quoting_vault_syntax_is_stored_and_the_run_continues() {
    let (pg, pool) = migrated().await;
    let fx = Fx::default();
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let config = RunConfig {
        root_agent_id: "orch-quotes".into(),
        session_id: SESSION.into(),
        user_id: USER.into(),
        workspace_id: None,
        title: "quotes".into(),
        type_: "quotes".into(),
        description: "stage report quoting the vault syntax".into(),
        params: Vec::new(),
        max_retries: None,
        attended: None,
        default_token_budget: 0,
        remote: false,
        space: false,
    };
    let (id, result) = manager
        .create_and_run(&config, &[stage("Report"), stage("Next")], |_| {})
        .await
        .unwrap();
    let (status, summary): (String, Option<String>) =
        sqlx::query_as("SELECT status::text, summary FROM pipelines WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "completed", "{result} / {summary:?}");
    assert!(
        !summary.unwrap_or_default().contains("requires repair"),
        "paused for policy repair"
    );
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT output FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND name = 'Report'",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        stored.as_deref().is_some_and(|o| o.contains(REPORT)),
        "{stored:?}"
    );
    let seen = manager.effects().seen.lock().unwrap().clone();
    let next = seen
        .iter()
        .find(|(name, _)| name == "Next")
        .expect("Next ran");
    assert!(next.1.contains("{{ secret:api_key }}"), "{:?}", next.1);
    pool.close().await;
    drop(pg);
}
