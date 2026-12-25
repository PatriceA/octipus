//! Known issue #57 on the serial (`maxParallelItems` 1) and lane (2)
//! paths: live `pipeline_event`s, the decision model on a passing audit,
//! the post-merge gates through the trait's own runner, partial-output
//! persistence, the resume watchdog and the replay review on resume.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{OnceLock, Weak};

use octipus_agent::pipeline_walk::RESUME_WATCHDOG;

use super::*;

const LOGIN: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login";

/// [`Fx`] plus the #57 effects under test. `post_merge_gates` is NOT
/// overridden: the trait's default (production's) runs the gates through
/// [`Kx::verify_command`].
struct Kx {
    fx: Fx,
    events: Mutex<Vec<Value>>,
    /// Replay reviews asked (their summaries) and the answer given.
    replays: Mutex<Vec<String>>,
    approve_replay: AtomicBool,
    /// QA escalations: their issues.
    escalations: Mutex<Vec<String>>,
    decision: Option<f64>,
    decisions: AtomicUsize,
    /// Post-merge gate runs (`VerifyRun.cwd` set); the first `red` fail.
    gates: Mutex<Vec<VerifyRun>>,
    red: AtomicUsize,
    /// While set, `workspace_head` never answers: no stage can start.
    hang: AtomicBool,
    /// `Implement:A`'s first attempt saves this progress, then its login
    /// expires (the run pauses).
    partial: Option<&'static str>,
    runs: Mutex<Vec<StageRun>>,
    manager: OnceLock<Weak<PipelineManager<Kx>>>,
}

impl Kx {
    fn new(fx: Fx) -> Self {
        Self {
            fx,
            events: Mutex::default(),
            replays: Mutex::default(),
            approve_replay: AtomicBool::new(true),
            escalations: Mutex::default(),
            decision: None,
            decisions: AtomicUsize::new(0),
            gates: Mutex::default(),
            red: AtomicUsize::new(0),
            hang: AtomicBool::new(false),
            partial: None,
            runs: Mutex::default(),
            manager: OnceLock::new(),
        }
    }

    fn runs_of(&self, name: &str, title: &str) -> Vec<StageRun> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.name == name && r.item.as_ref().is_some_and(|i| i.1 == title))
            .cloned()
            .collect()
    }

    fn events_named(&self, event: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e["event"] == event)
            .cloned()
            .collect()
    }
}

impl PipelineEffects for Kx {
    async fn pipeline_autonomy(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
        context: &Value,
    ) -> Result<Option<AutonomyEnvironment>, String> {
        self.fx
            .pipeline_autonomy(user_id, workspace_id, context)
            .await
    }
    async fn notify(&self, notice: Notice) {
        self.fx.notify(notice).await;
    }
    async fn verify_command(&self, run: VerifyRun) -> String {
        if run.cwd.is_none() {
            return self.fx.verify_command(run).await;
        }
        // try_update is newer than the workspace minimum Rust version.
        #[allow(deprecated)]
        let red = self
            .red
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        self.gates.lock().unwrap().push(run.clone());
        if red {
            format!(
                "VERIFY COMMAND (run by the pipeline, not by you): `{}`\nRESULT: FAILED.\nThe command exited 1.",
                run.command
            )
        } else {
            format!(
                "VERIFY COMMAND (run by the pipeline, not by you): `{}`\nRESULT: exit 0.",
                run.command
            )
        }
    }
    async fn qa_decision(&self, _report: String) -> Option<f64> {
        self.decisions.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
    fn pipeline_event(&self, user_id: &str, session_id: &str, data: Value) {
        assert_eq!((user_id, session_id), (USER, SESSION));
        self.events.lock().unwrap().push(data);
    }
    async fn run_stage(&self, run: StageRun) -> StageResult {
        let first_a = {
            let mut runs = self.runs.lock().unwrap();
            runs.push(run.clone());
            run.name == "Implement"
                && run.item.as_ref().is_some_and(|i| i.1 == "A")
                && runs
                    .iter()
                    .filter(|r| r.name == "Implement" && r.item == run.item)
                    .count()
                    == 1
        };
        if let (Some(text), true) = (self.partial, first_a) {
            let m = self.manager.get().and_then(Weak::upgrade).unwrap();
            let item = run.item.as_ref().map(|i| i.0.as_str());
            m.save_partial(&run.pipeline_id, &run.attempt_id, item, Some(text))
                .await;
            return StageResult::Failed {
                message: LOGIN.into(),
                tokens: 0,
                kind: octipus_agent::pipeline_walk::classify_failure(LOGIN, "cli/claude"),
            };
        }
        self.fx.run_stage(run).await
    }
    async fn ask(&self, pipeline_id: &str, ask: Ask) -> Answer {
        match &ask {
            Ask::Replay { summary, .. } => {
                self.replays.lock().unwrap().push(summary.clone());
                return Answer {
                    approved: self.approve_replay.load(Ordering::SeqCst),
                    ..Answer::default()
                };
            }
            Ask::QaEscalation { verdict, .. } => {
                self.escalations
                    .lock()
                    .unwrap()
                    .push(verdict.issues.join("\n"));
            }
            _ => {}
        }
        self.fx.ask(pipeline_id, ask).await
    }
    fn lanes(&self) -> Option<GitLanes> {
        self.fx.lanes()
    }
    async fn workspace_head(&self, cwd: Option<&str>) -> Option<String> {
        if self.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.fx.workspace_head(cwd).await
    }
}

async fn kwalk(
    pool: &PgPool,
    items: Vec<Item>,
    parallel: i64,
    stages: &[StageSpec],
    setup: impl FnOnce(&mut Kx),
    window: Option<Duration>,
) -> (Arc<PipelineManager<Kx>>, String, tempfile::TempDir) {
    let (dir, git) = repo();
    let mut kx = Kx::new(Fx::new(
        pool,
        git,
        items,
        json!({ "maxParallelItems": parallel }),
    ));
    setup(&mut kx);
    let mut manager = PipelineManager::new(pool.clone(), kx);
    if let Some(window) = window {
        manager = manager.with_resume_watchdog(window, Duration::from_millis(50));
    }
    let manager = Arc::new(manager);
    manager
        .effects()
        .manager
        .set(Arc::downgrade(&manager))
        .unwrap();
    let (id, _) = manager
        .create_and_run(&config(), stages, |_| {})
        .await
        .unwrap();
    (manager, id, dir)
}

fn two_items() -> Vec<Item> {
    vec![
        Item {
            file: Some("a.txt"),
            ..item("A", lane(&["a.txt"]))
        },
        Item {
            file: Some("b.txt"),
            ..item("B", lane(&["b.txt"]))
        },
    ]
}

/// #57 part 4: the `pipeline_event`s Node emits reach the effect on both
/// paths: created, each stage's start and completion (with the attempt's
/// identity), the item starts of the serial loop and the run's end.
#[tokio::test]
async fn pipeline_events_reach_the_session_on_both_paths_issue57() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (m, id, _dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &specs(&["Implement", "QA"]),
            |_| {},
            None,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let fx = m.effects();
        let created = fx.events_named("pipeline_created");
        assert_eq!(created.len(), 1, "parallel {parallel}");
        assert_eq!(created[0]["pipelineId"], id);
        assert_eq!(
            created[0]["stageCount"], 4,
            "Plan, loop head, Implement, QA"
        );
        for title in ["A", "B"] {
            let item_id = &o.ids[title];
            let started: Vec<Value> = fx
                .events_named("stage_started")
                .into_iter()
                .filter(|e| e["name"] == "Implement" && e["itemId"] == *item_id)
                .collect();
            assert_eq!(started.len(), 1, "parallel {parallel} {title}");
            assert_eq!(started[0]["itemTitle"], title);
            assert!(started[0]["attemptId"].is_string());
            let done = fx
                .events_named("stage_completed")
                .into_iter()
                .filter(|e| e["name"] == "Implement" && e["itemId"] == *item_id)
                .count();
            assert_eq!(done, 1, "parallel {parallel} {title}");
        }
        if parallel == 1 {
            assert_eq!(fx.events_named("plan_item_started").len(), 2);
        }
        let last = fx.events.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last["event"], "pipeline_completed", "parallel {parallel}");
    }
}

/// #57 part 2: a confident decision-model rejection fails a passing audit
/// on both paths (`applyDecisionQaVerdict`); the escalation names it.
#[tokio::test]
async fn the_bound_decision_model_rejects_a_passing_audit_issue57() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (m, id, _dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &specs(&["Implement", "QA"]),
            |k| k.decision = Some(0.1),
            None,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_ne!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let fx = m.effects();
        assert!(
            fx.decisions.load(Ordering::SeqCst) > 0,
            "parallel {parallel}"
        );
        let escalations = fx.escalations.lock().unwrap().clone();
        assert!(
            escalations
                .iter()
                .any(|e| e.contains("The decision model found blocking issues")),
            "parallel {parallel}: {escalations:?}"
        );

        // A decision model that agrees leaves the run alone.
        let (_pg2, pool) = migrated().await;
        let (m, id, _dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &specs(&["Implement", "QA"]),
            |k| k.decision = Some(0.9),
            None,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert!(m.effects().decisions.load(Ordering::SeqCst) >= 2);
    }
}

/// #57 part 3: after each lane merge the loop body's `verifyCommand` runs
/// on the run checkout through the trait's own gate runner (production's);
/// a red gate requeues the item, which then finishes. The serial path has
/// no merge: the command runs once, before the last QA, in the stage folder.
#[tokio::test]
async fn post_merge_gates_run_the_body_verify_commands_issue57() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let mut stages = specs(&["Implement", "QA"]);
        stages[2].verify_command = Some("make check {{description}}".into());
        let (m, id, dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &stages,
            |k| k.red = AtomicUsize::new(1),
            None,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let fx = m.effects();
        let gates = fx.gates.lock().unwrap().clone();
        if parallel == 1 {
            assert!(gates.is_empty(), "{gates:?}");
            assert_eq!(fx.fx.log.lock().unwrap().verify_commands.len(), 1);
            continue;
        }
        assert!(gates.len() >= 2, "{gates:?}");
        let repo = dir.path().join("run").to_string_lossy().into_owned();
        for g in &gates {
            assert_eq!(g.cwd.as_deref(), Some(repo.as_str()));
            assert_eq!(g.command, format!("make check {}", config().description));
            assert_eq!(g.node_key, gates[0].node_key);
        }
        assert!(
            o.history
                .iter()
                .any(|h| h.starts_with("requeued_serially:")),
            "the red gate requeues: {:?}",
            o.history
        );
    }
}

async fn checkpoint_partial(pool: &PgPool, id: &str) -> Value {
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state::text FROM pipeline_checkpoints WHERE pipeline_id = $1::uuid ORDER BY seq DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap();
    state.map_or(Value::Null, |s| {
        serde_json::from_str::<Value>(&s).unwrap()["partial"].clone()
    })
}

/// #57 part 5 (`savePartial`): an attempt's saved progress survives its
/// interruption on the run checkpoint (serial) or the lane's saved walk,
/// is handed back to the same attempt on resume, and is gone once the
/// attempt completes.
#[tokio::test]
async fn partial_output_survives_an_interruption_and_is_handed_back_issue57() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (m, id, _dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &specs(&["Implement", "QA"]),
            |k| k.partial = Some("half of A"),
            None,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        let saved = if parallel == 1 {
            checkpoint_partial(&pool, &id).await
        } else {
            o.lanes["A"]["walk"]["partial"].clone()
        };
        assert_eq!(saved["text"], "half of A", "parallel {parallel}: {saved}");
        assert_eq!(saved["itemId"], o.ids["A"]);
        let first = m.effects().runs_of("Implement", "A");

        m.resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let again = m.effects().runs_of("Implement", "A");
        assert_eq!(again.len(), 2, "parallel {parallel}");
        assert_eq!(again[1].attempt_id, first[0].attempt_id, "same attempt");
        assert_eq!(
            again[1].partial.as_ref().map(|p| p.text.as_str()),
            Some("half of A"),
            "parallel {parallel}"
        );
        assert!(again[1].input.contains("half of A"), "parallel {parallel}");
        assert!(checkpoint_partial(&pool, &id).await.is_null());
        assert!(
            o.lanes["A"]["walk"]["partial"].is_null(),
            "parallel {parallel}"
        );
    }
}

async fn record_action(pool: &PgPool, pipeline: &str, tool: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO tool_actions (id, user_id, session_id, agent_id, tool_id, tool_name, argument_hash, status, pipeline_id)
         VALUES (gen_random_uuid(), $1, $2, 'worker', $3, $3 || '__run', 'h', 'completed', $4) RETURNING id::text",
    )
    .bind(USER)
    .bind(SESSION)
    .bind(tool)
    .bind(pipeline)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn review_of(pool: &PgPool, action: &str) -> Option<String> {
    sqlx::query_scalar("SELECT review_id FROM tool_actions WHERE id = $1::uuid")
        .bind(action)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// #57 part 7 (`actionRecovery.reviewPipeline`): a resume over recorded
/// tool actions asks once. Refused, no stage restarts and the run keeps its
/// status; approved, the actions are acknowledged and the run finishes.
/// Plan bookkeeping is acknowledged without asking.
#[tokio::test]
async fn resume_reviews_the_replay_of_recorded_actions_issue57() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (m, id, _dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &specs(&["Implement", "QA"]),
            |k| k.partial = Some("progress"),
            None,
        )
        .await;
        assert_eq!(outcome(&pool, &id).await.status, "paused");
        let shell = record_action(&pool, &id, "shell").await;
        let plan = record_action(&pool, &id, "plan").await;
        let before = m.effects().runs.lock().unwrap().len();

        m.effects().approve_replay.store(false, Ordering::SeqCst);
        let refused = m
            .resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("Recovery review was not approved"),
            "{refused}"
        );
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}");
        assert_eq!(
            o.summary,
            "Resume review was not approved; no stage was restarted."
        );
        assert_eq!(
            m.effects().runs.lock().unwrap().len(),
            before,
            "no stage restarted"
        );
        let replays = m.effects().replays.lock().unwrap().clone();
        assert_eq!(replays.len(), 1);
        assert!(
            replays[0].contains(&format!("record {shell}")),
            "{}",
            replays[0]
        );
        assert!(
            !replays[0].contains(&plan),
            "plan bookkeeping is not asked about"
        );
        assert_eq!(
            review_of(&pool, &plan).await.as_deref(),
            Some("local-plan-bookkeeping")
        );
        assert_eq!(review_of(&pool, &shell).await, None);

        m.effects().approve_replay.store(true, Ordering::SeqCst);
        m.resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert!(
            review_of(&pool, &shell)
                .await
                .is_some_and(|r| r.starts_with("pipeline-resume:")),
            "parallel {parallel}"
        );
        assert_eq!(m.effects().replays.lock().unwrap().len(), 2);
    }
}

/// #57 part 6 (`watchResume`): a resume that starts no stage within the
/// window fails the run with Node's message; no stage ran.
#[tokio::test]
async fn the_resume_watchdog_fails_a_resume_that_starts_no_stage_issue57() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (m, id, _dir) = kwalk(
            &pool,
            two_items(),
            parallel,
            &specs(&["Implement", "QA"]),
            |k| k.partial = Some("progress"),
            Some(Duration::from_millis(400)),
        )
        .await;
        assert_eq!(outcome(&pool, &id).await.status, "paused");
        let before = m.effects().runs.lock().unwrap().len();
        m.effects().hang.store(true, Ordering::SeqCst);
        let resuming = {
            let (m, id) = (Arc::clone(&m), id.clone());
            tokio::spawn(async move {
                m.resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
                    .await
            })
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let o = loop {
            let o = outcome(&pool, &id).await;
            if o.status == "failed" || Instant::now() > deadline {
                break o;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        resuming.abort();
        assert_eq!(o.status, "failed", "parallel {parallel}: {}", o.summary);
        assert_eq!(o.summary, RESUME_WATCHDOG);
        assert_eq!(
            m.effects().runs.lock().unwrap().len(),
            before,
            "no stage started"
        );
        assert!(m.effects().events_named("stage_started").len() <= before);
    }
}
