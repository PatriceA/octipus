//! Parallel plan-item lanes (`docs/plans/parallel-pipeline-requirements.md`
//! R1–R8) through the real walker, on a throwaway Postgres (Docker, labelled
//! `octipus-rust-test=1`, removed on drop) and real git worktrees in a temp
//! directory. Stage workers are scripted; no model runs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_push_string,
    clippy::unnecessary_wraps,
    clippy::struct_excessive_bools
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
/// Known issue #57: production pipeline effects, serial and lane paths.
#[path = "pipeline_lanes/issue57.rs"]
mod issue57;
/// KI-C W1d: stage resilience and result delivery, serial and lane paths.
#[path = "pipeline_lanes/resilience.rs"]
mod resilience;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Pg, repo_root};
use octipus_agent::pipeline::Stage;
use octipus_agent::pipeline_evidence::{EvidenceHookResult, EvidenceRun};
use octipus_agent::pipeline_lanes::{self, GitLanes, Parallel};
use octipus_agent::pipeline_stops::StageCounters;
use octipus_agent::pipeline_walk::{
    Answer, Ask, AutonomyEnvironment, EvidenceRequest, FailureKind, HumanField, Notice,
    PipelineEffects, PipelineManager, RunConfig, StageResult, StageRun, StageSpec, VerifyRun,
    load_item_lanes, open_decisions, recovery_records, resolve_recovery,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const USER: &str = "00000000-0000-4000-8000-0000000000b7";
const SESSION: &str = "00000000-0000-4000-8000-0000000000d7";
const OTHER_SESSION: &str = "00000000-0000-4000-8000-0000000000d8";
const WORKSPACE: &str = "00000000-0000-4000-8000-0000000000e7";
const QA_PASS: &str = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"ok\", \"whatIDidNotCheck\": [\"load\"], \"confidence\": \"high\"}\n```";
const QA_FAIL: &str =
    "```json\n{\"passed\": false, \"issues\": [\"broken\"], \"feedback\": \"no\"}\n```";

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A run checkout on `main` with `shared.txt`, and a lane root next to it.
fn repo() -> (tempfile::TempDir, GitLanes) {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("run");
    std::fs::create_dir(&repo).unwrap();
    sh(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
    sh(&repo, &["add", "-A"]);
    sh(&repo, &["commit", "-q", "-m", "base"]);
    let git = GitLanes {
        repo,
        root: dir.path().join("lanes"),
    };
    (dir, git)
}

fn stage(name: &str, stage_type: Option<&str>, looped: bool) -> StageSpec {
    StageSpec {
        stage: Stage {
            name: name.into(),
            stage_type: stage_type.map(str::to_owned),
            max_retries: Some(2),
            retry_target_stage: None,
            loop_over_plan: looped,
        },
        role: "general".into(),
        prompt_template: format!("{name}: {{{{previousOutput}}}}"),
        produces_plan: name == "Plan",
        ..StageSpec::default()
    }
}

fn specs(body: &[&str]) -> Vec<StageSpec> {
    let mut out = vec![stage("Plan", None, false)];
    for name in body {
        out.push(match *name {
            "QA" => stage("QA", Some("qa_validation"), true),
            "Decide" => stage("Decide", Some("human_input"), true),
            n => stage(n, None, true),
        });
    }
    out
}

/// What one plan item does in its lane.
#[derive(Clone, Default)]
struct Item {
    title: &'static str,
    /// `dependsOn` / `touches` / `parallel` written to the `plan_items`
    /// columns; `None` = column defaults. `dependsOn` names titles.
    lane: Option<Value>,
    /// Implement writes (or appends to) this file in its worktree.
    file: Option<&'static str>,
    append: bool,
    implement_ms: u64,
    /// Already done when the plan is made, with this many tokens spent.
    done_tokens: Option<i64>,
    /// The first Implement spawn is refused by the concurrency cap.
    at_capacity: bool,
    /// The answer to a sign-off before a `requiresApproval` stage.
    approval: Option<&'static str>,
    /// The user skips the item while Implement runs.
    skip_self: bool,
    /// QA always rejects it.
    qa_fail: bool,
    /// The first post-merge gate after its merge is red (and slow).
    gate_red: bool,
    /// Its first post-merge gate holds until this item waits for the merge lane.
    gate_wait: Option<&'static str>,
    /// That gate then asks the run to pause and passes.
    gate_pause: bool,
    /// That gate then fails and the rollback cannot rewrite its file
    /// (its directory is made read-only).
    rollback_fails: bool,
    /// Implement replies this instead (a structured stop, item 3c-5c).
    implement_reply: Option<&'static str>,
    /// Not in the plan the Plan stage makes; a queued edit adds it.
    queued: bool,
    /// Implement queues a plan edit adding this item (touching its title).
    queue_add: Option<&'static str>,
    /// Implement holds until `laneHistory` has this `event:title` entry.
    await_history: Option<&'static str>,
    /// Implement holds until this item's lane is merging (its post-merge
    /// gates run), so this lane cannot overtake it to the merge lane.
    await_merging: Option<&'static str>,
    /// The first Implement asks for a user decision on this item.
    decide: bool,
    /// Every Implement asks for a decision on this item (left unanswered: #3).
    undecided: bool,
    /// The first Implement defers this item to 2099 (#7).
    defer_once: bool,
    /// The first Implement waits on this item (`waitingOnItems`, #43).
    wait_on: Option<&'static str>,
    /// Requeued to run alone after a conflict before the run (#45); `clean`
    /// also leaves a lane branch that merges cleanly.
    requeued: bool,
    clean: bool,
    /// Implement sets `parallel: auto` on its own item (#45).
    auto_self: bool,
    /// The first Implement queues an edit making its own item depend on
    /// this one (#46).
    depend_on_later: Option<&'static str>,
    /// The first Implement splits the item into these (queued) items, as
    /// `plan__add_items` with `splitOf` does (#48).
    split_into: &'static [&'static str],
    /// The first Address stage asks the run to pause and rewrites the
    /// item's detail while it stops (#50).
    pause_and_rescope: bool,
    /// The first Implement (or `meta.limitStage`) hits a usage limit.
    quota_once: bool,
    /// The user asks the run to pause while that Implement runs.
    pause_on_quota: bool,
}

#[derive(Default)]
struct Log {
    verify_commands: Vec<String>,
    hook_scopes: Vec<String>,
    qa_verified: Vec<bool>,
    events: Vec<String>,
    active: HashSet<String>,
    peak: usize,
    /// Files each item saw in its worktree during Testing.
    seen: HashMap<String, Vec<String>>,
    asks: HashMap<String, usize>,
    /// Plan sign-off asks so far; the first `planExpires` (meta) expire.
    plan_asks: usize,
    /// Token-pool acknowledgements asked at the item boundary.
    budget_asks: usize,
    implement_inputs: HashMap<String, Vec<String>>,
    capacity_refused: HashSet<String>,
    /// `Stage:title` for every stage that ran.
    runs: Vec<String>,
    step_asks: HashMap<String, usize>,
    /// Items whose usage limit was hit.
    limited: HashSet<String>,
    /// Complete approval-boundary payloads, including repeated lane questions.
    human_questions: Vec<Value>,
    /// Stage workers holding an agent slot now / at most.
    slots: usize,
    slot_peak: usize,
    refusals: usize,
    heavy_now: usize,
    heavy_peak: usize,
    heavy_uses: usize,
    red_gates: usize,
    held_gates: usize,
    /// Outside-load refusals already given per item (`busyRefusals`).
    busy_refused: HashMap<String, u64>,
    /// The Implement node row (status, input, output) as the decision rerun saw it.
    rerun_node: Option<(String, Option<String>, Option<String>)>,
    /// Notifications delivered: `kind`, `title`, `body`.
    notices: Vec<(String, String, String)>,
    /// Session contexts the environment autonomy was resolved for.
    autonomy_contexts: Vec<Value>,
    /// `Stage:title`, the stage's token cap and its companion reservation
    /// while it ran.
    stage_caps: Vec<(String, Option<i32>, Option<i32>)>,
    /// `Ask::Decision` prompts shown.
    decision_asks: usize,
    /// The open decisions when an asking item's Implement ran again.
    open_on_rerun: Vec<Value>,
    /// QA escalations shown.
    escalations: usize,
    /// The feedback each QA escalation carried (#39).
    escalation_feedback: Vec<String>,
}

struct Fx {
    pool: PgPool,
    git: GitLanes,
    items: Vec<Item>,
    meta: Value,
    log: Mutex<Log>,
    /// The item whose decision waits for the test.
    hold: Option<&'static str>,
    /// The item whose first decision expires unanswered.
    expire: Option<&'static str>,
    release: tokio::sync::Notify,
}

impl Fx {
    fn new(pool: &PgPool, git: GitLanes, items: Vec<Item>, meta: Value) -> Self {
        Self {
            pool: pool.clone(),
            git,
            items,
            meta,
            log: Mutex::default(),
            hold: None,
            expire: None,
            release: tokio::sync::Notify::new(),
        }
    }

    fn item(&self, title: &str) -> &Item {
        self.items.iter().find(|i| i.title == title).unwrap()
    }

    async fn plan(&self, pipeline: &str) {
        let mut ids = HashMap::new();
        for (n, i) in self.items.iter().filter(|i| !i.queued).enumerate() {
            let done = i.done_tokens.is_some();
            let id: String = sqlx::query_scalar(
                "INSERT INTO plan_items (pipeline_id, ordinal, title, status, completed_at)
                 VALUES ($1::uuid, $2, $3, $4::plan_item_status, CASE WHEN $5 THEN now() END) RETURNING id::text",
            )
            .bind(pipeline)
            .bind(i32::try_from(n).unwrap())
            .bind(i.title)
            .bind(if done { "done" } else { "pending" })
            .bind(done)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            ids.insert(i.title, id);
        }
        for i in self.items.iter().filter(|i| !i.queued) {
            if let Some(criteria) = self.meta["criteria"].get(i.title) {
                // `{T}` names item T by the first 8 characters of its id (#46).
                let mut text = criteria.to_string();
                for (t, id) in &ids {
                    text = text.replace(&format!("{{{t}}}"), &id[..8]);
                }
                sqlx::query("UPDATE plan_items SET acceptance = $2::jsonb WHERE id = $1::uuid")
                    .bind(&ids[i.title])
                    .bind(text)
                    .execute(&self.pool)
                    .await
                    .unwrap();
            }
        }
        // `meta.scopeDecision` (#39): the owner's partial close, by titles.
        let d = &self.meta["scopeDecision"];
        if d.is_object() {
            let keep: Vec<String> = serde_json::from_value(d["keep"].clone()).unwrap();
            octipus_agent::pipeline_scope::apply_scope_decision(
                &self.pool,
                pipeline,
                &ids[d["item"].as_str().unwrap()],
                &keep,
                &ids[d["deferTo"].as_str().unwrap()],
                d["decision"].as_str().unwrap(),
            )
            .await
            .unwrap();
        }
        let mut tokens = serde_json::Map::new();
        for i in self.items.iter().filter(|i| !i.queued) {
            if let Some(mut lane) = i.lane.clone() {
                if let Some(deps) = lane.get_mut("dependsOn").and_then(Value::as_array_mut) {
                    for d in deps {
                        *d = json!(ids[d.as_str().unwrap()]);
                    }
                }
                sqlx::query(
                    "UPDATE plan_items SET depends_on = COALESCE($2::jsonb->'dependsOn', '[]'::jsonb),
                        touches = NULLIF($2::jsonb->'touches', 'null'::jsonb),
                        parallel = COALESCE($2::jsonb->>'parallel', 'auto') WHERE id = $1::uuid",
                )
                .bind(&ids[i.title])
                .bind(lane.to_string())
                .execute(&self.pool)
                .await
                .unwrap();
            }
            if let Some(t) = i.done_tokens {
                tokens.insert(ids[i.title].clone(), json!(t));
            }
            if i.requeued {
                sqlx::query("UPDATE plan_items SET lane = '{\"state\": \"queued\", \"serial\": true, \"mergeState\": \"conflict\"}' WHERE id = $1::uuid")
                    .bind(&ids[i.title])
                    .execute(&self.pool)
                    .await
                    .unwrap();
            }
            if i.clean {
                sh(
                    &self.git.repo,
                    &["branch", &GitLanes::branch(&ids[i.title]), "HEAD"],
                );
            }
        }
        let mut meta = self.meta.clone();
        meta["tokensByItem"] = Value::Object(tokens);
        // Decisions the user answered before (`meta.answered`: titles).
        if let Some(answered) = meta.as_object_mut().unwrap().remove("answered") {
            meta["userDecisions"] = answered
                .as_array()
                .unwrap()
                .iter()
                .map(|t| json!({ "itemId": ids[t.as_str().unwrap()], "response": "left" }))
                .collect();
        }
        // The user's lane count lives in the column, as Node's create_pipeline
        // and PATCH /api/pipelines/:id/settings write it.
        if let Some(n) = meta.as_object_mut().unwrap().remove("maxParallelItems") {
            set_max_parallel(&self.pool, pipeline, n.as_i64().unwrap()).await;
        }
        // A run from before the column: the count only in metadata.
        if let Some(n) = meta
            .as_object_mut()
            .unwrap()
            .remove("legacyMaxParallelItems")
        {
            meta["maxParallelItems"] = n;
        }
        // A stale pre-column lane map, keyed by the real item ids (other
        // keys stay as written).
        if let Some(Value::Object(stale)) = meta.as_object_mut().unwrap().remove("staleLanes") {
            let rekeyed: serde_json::Map<String, Value> = stale
                .into_iter()
                .map(|(k, v)| (ids.get(k.as_str()).cloned().unwrap_or(k), v))
                .collect();
            meta["lanes"] = Value::Object(rekeyed);
        }
        sqlx::query("UPDATE pipelines SET metadata = metadata || $2::jsonb WHERE id = $1::uuid")
            .bind(pipeline)
            .bind(meta.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
        if let Some(stage) = self.meta["approveStage"].as_str() {
            sqlx::query(
                "UPDATE pipeline_nodes SET requires_approval = true WHERE pipeline_id = $1::uuid AND name = $2",
            )
            .bind(pipeline)
            .bind(stage)
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }

    /// A stage worker as the agent manager runs it: the spawn takes a slot
    /// under `agentCap` (leaving `keep_free_slots` free) atomically. Outside
    /// load refuses each item's first `busyRefusals` spawns: a count, not a
    /// time window, so host load cannot change how many waits happen.
    async fn slot(&self, run: StageRun) -> StageResult {
        if let Some(cap) = self.meta["agentCap"].as_u64() {
            let mut l = self.log.lock().unwrap();
            let busy = run.item.as_ref().is_some_and(|(id, _)| {
                let given = l.busy_refused.entry(id.clone()).or_default();
                let busy = *given < self.meta["busyRefusals"].as_u64().unwrap_or(0);
                *given += u64::from(busy);
                busy
            });
            if busy || l.slots + 1 + run.keep_free_slots > usize::try_from(cap).unwrap() {
                l.refusals += 1;
                return StageResult::AtCapacity;
            }
            l.slots += 1;
            l.slot_peak = l.slot_peak.max(l.slots);
        } else {
            let mut l = self.log.lock().unwrap();
            l.slots += 1;
            l.slot_peak = l.slot_peak.max(l.slots);
        }
        let result = self.work(run).await;
        self.log.lock().unwrap().slots -= 1;
        result
    }
}

fn reply(text: String) -> StageResult {
    StageResult::Reply {
        output: text.clone(),
        raw: text,
        tokens: 0,
        counters: StageCounters::default(),
    }
}

impl Fx {
    /// KI-C W1b fixtures, on the first visit of `Stage:title`:
    /// `meta.failOnce` fails it with that message; `meta.uncertainOnce`
    /// records an uncertain action for the run and reports it.
    async fn scripted_once(&self, run: &StageRun, title: &str) -> Option<StageResult> {
        let key = format!("{}:{title}", run.name);
        let first = self
            .log
            .lock()
            .unwrap()
            .runs
            .iter()
            .filter(|r| **r == key)
            .count()
            == 1;
        if !first {
            return None;
        }
        if self.meta["waitForRecovery"][&key] == true {
            // Release the sibling only after the recovery gate is durable.
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let ready: bool = sqlx::query_scalar(
                        "SELECT COALESCE(metadata->'coordinatorRequest'->'recoveryRequired'->>0 <> '', false)
                         FROM pipelines WHERE id = $1::uuid",
                    )
                    .bind(&run.pipeline_id)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
                    if ready {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("sibling did not persist its recovery gate");
        }
        if self.meta["uncertainOnce"][&key] == true {
            // A shell command the stage worker could not confirm (#27).
            let rid: String = sqlx::query_scalar(
                "INSERT INTO tool_actions (id, user_id, session_id, agent_id, pipeline_id, node_key, attempt_id,
                    tool_id, tool_name, argument_hash, status)
                 VALUES (gen_random_uuid(), $1, $2, 'stage-agent', $3, $4, $5, 'shell', 'shell__run', 'h', 'uncertain')
                 RETURNING id::text",
            )
            .bind(USER)
            .bind(SESSION)
            .bind(&run.pipeline_id)
            .bind(&run.node_key)
            .bind(&run.attempt_id)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            return Some(StageResult::Reply {
                output: "ran a deploy".into(),
                raw: "ran a deploy".into(),
                tokens: 0,
                counters: StageCounters {
                    uncertain_action_ids: vec![rid],
                    ..StageCounters::default()
                },
            });
        }
        self.meta["failOnce"][&key]
            .as_str()
            .map(|m| StageResult::Failed {
                message: m.to_owned(),
                tokens: 0,
                kind: FailureKind::Other,
            })
    }

    async fn work(&self, run: StageRun) -> StageResult {
        if run.name == "Plan" {
            self.plan(&run.pipeline_id).await;
            // The owner records a run decision while the run goes (#17).
            if let Some(text) = self.meta["recordDecision"].as_str() {
                octipus_agent::pipeline_walk::record_run_decision(
                    &self.pool,
                    &run.pipeline_id,
                    text,
                    None,
                    USER,
                )
                .await
                .unwrap();
            }
            // The owner raises the pool while the run is running (#6).
            if let Some(b) = self.meta["raiseBudgetTo"].as_i64() {
                octipus_agent::pipeline_walk::set_token_budget(&self.pool, &run.pipeline_id, b)
                    .await
                    .unwrap();
            }
            // Another supervised session of the goal takes the rest of its budget.
            if let Some(cap) = self.meta["exhaustAfterPlan"].as_i64() {
                sqlx::query(
                    "INSERT INTO companion_actions (goal_id, request_key, session_id, kind, message, status, token_cap)
                     SELECT goal_id, gen_random_uuid(), $1::uuid, 'start_session', 'other', 'running', $2
                       FROM companion_session_links LIMIT 1",
                )
                .bind(OTHER_SESSION)
                .bind(i32::try_from(cap).unwrap())
                .execute(&self.pool)
                .await
                .unwrap();
            }
            return StageResult::Reply {
                output: "planned".into(),
                raw: "planned".into(),
                tokens: self.meta["planTokens"].as_i64().unwrap_or(0),
                counters: StageCounters::default(),
            };
        }
        let title = run.item.as_ref().unwrap().1.clone();
        let item = self.item(&title).clone();
        // A usage limit, the first time the stage `meta.limitStage` runs.
        let limit_stage = self.meta["limitStage"].as_str().unwrap_or("Implement");
        if item.quota_once
            && run.name == limit_stage
            && self.log.lock().unwrap().limited.insert(title.clone())
        {
            if item.pause_on_quota {
                assert!(
                    octipus_agent::pipeline_walk::request_pause(&self.pool, &run.pipeline_id)
                        .await
                        .unwrap()
                );
            }
            // `meta.waited`: the waits the run has behind it already.
            if let Some(waited) = self.meta["waited"].as_u64() {
                sqlx::query(
                    "UPDATE pipelines SET metadata = metadata || jsonb_build_object('quotaWaits', $2::bigint)
                      WHERE id = $1::uuid",
                )
                .bind(&run.pipeline_id)
                .bind(i64::try_from(waited).unwrap())
                .execute(&self.pool)
                .await
                .unwrap();
            }
            return StageResult::Failed {
                message: "You have reached your usage limit".into(),
                tokens: 0,
                kind: FailureKind::Quota,
            };
        }
        let cwd = run.cwd.clone().map(std::path::PathBuf::from);
        // The run itself spends the goal's budget in an item's stage.
        if let Some(tokens) = self.meta["spendIn"][format!("{}:{title}", run.name)].as_i64() {
            sqlx::query(
                "INSERT INTO cost_log (user_id, session_id, workspace_id, model_name, input_tokens, output_tokens, total_cost)
                 VALUES ($1::uuid, $2::uuid, $3::uuid, 'm', $4, 0, 0)",
            )
            .bind(USER)
            .bind(SESSION)
            .bind(WORKSPACE)
            .bind(i32::try_from(tokens).unwrap())
            .execute(&self.pool)
            .await
            .unwrap();
        }
        if self.meta["companion"] == true {
            let reserved: Option<i32> = sqlx::query_scalar(
                "SELECT tokens FROM companion_stage_reservations WHERE pipeline_id = $1::uuid",
            )
            .bind(&run.pipeline_id)
            .fetch_optional(&self.pool)
            .await
            .unwrap();
            self.log.lock().unwrap().stage_caps.push((
                format!("{}:{title}", run.name),
                run.max_tokens,
                reserved,
            ));
        }
        self.log
            .lock()
            .unwrap()
            .runs
            .push(format!("{}:{title}", run.name));
        if let Some(early) = self.scripted_once(&run, &title).await {
            return early;
        }
        if run.name == "Implement" && self.meta["denyIn"].get(&title) == Some(&json!(true)) {
            // A tool call the overnight profile refused during this stage.
            sqlx::query(
                "UPDATE pipelines SET metadata = jsonb_set(metadata, '{deniedRequests}',
                   COALESCE(metadata->'deniedRequests', '[]'::jsonb) || $2::jsonb) WHERE id = $1::uuid",
            )
            .bind(&run.pipeline_id)
            .bind(json!([{ "toolId": "shell", "action": "execute", "command": format!("deploy {title}"), "at": "t" }]).to_string())
            .execute(&self.pool)
            .await
            .unwrap();
        }
        match run.name.as_str() {
            "Implement" => {
                {
                    let mut l = self.log.lock().unwrap();
                    if item.at_capacity && l.capacity_refused.insert(title.clone()) {
                        l.events.push(format!("refused:{title}"));
                        return StageResult::AtCapacity;
                    }
                    l.events.push(format!("start:{title}"));
                    l.active.insert(title.clone());
                    l.peak = l.peak.max(l.active.len());
                    l.implement_inputs
                        .entry(title.clone())
                        .or_default()
                        .push(run.input.clone());
                }
                if let (Some(file), Some(cwd)) = (item.file, &cwd) {
                    let path = cwd.join(file);
                    let mut text = if item.append {
                        std::fs::read_to_string(&path).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    text.push_str(&format!("{title}\n"));
                    std::fs::write(path, text).unwrap();
                }
                // R4 probes choose a winner by observing its committed merge,
                // rather than by racing worker sleep durations. The losing
                // worktree already contains its edit against the old tip.
                if let Some(first) = self.meta["mergeFirst"].as_str()
                    && title != first
                {
                    tokio::time::timeout(Duration::from_secs(20), async {
                        loop {
                            let o = outcome(&self.pool, &run.pipeline_id).await;
                            if o.history.contains(&format!("merged:{first}")) {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("selected winner never merged");
                }
                if item.skip_self {
                    sqlx::query("UPDATE plan_items SET status = 'skipped' WHERE title = $1")
                        .bind(&title)
                        .execute(&self.pool)
                        .await
                        .unwrap();
                }
                let first_try = self.log.lock().unwrap().implement_inputs[&title].len() == 1;
                if first_try && !item.split_into.is_empty() {
                    let mut parts = Vec::new();
                    for part in item.split_into {
                        let touches = json!([part.to_lowercase()]).to_string();
                        let pid: String = sqlx::query_scalar(
                            "INSERT INTO plan_items (pipeline_id, ordinal, title, touches)
                             SELECT $1::uuid, COALESCE(MAX(ordinal), 0) + 1, $2, $3::jsonb FROM plan_items WHERE pipeline_id = $1::uuid
                             RETURNING id::text",
                        )
                        .bind(&run.pipeline_id)
                        .bind(*part)
                        .bind(touches)
                        .fetch_one(&self.pool)
                        .await
                        .unwrap();
                        parts.push(pid);
                    }
                    let own = run.item.as_ref().unwrap().0.clone();
                    let added = octipus_agent::pipeline_sched::add_dependencies(
                        &self.pool,
                        &run.pipeline_id,
                        &own,
                        &parts,
                    )
                    .await
                    .unwrap();
                    assert_eq!(added, parts);
                }
                if let (Some(later), true) = (item.depend_on_later, first_try) {
                    let edit = json!([{ "update": [{ "id": run.item.as_ref().unwrap().0, "dependsOn": [
                        sqlx::query_scalar::<_, String>("SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid AND title = $2")
                            .bind(&run.pipeline_id).bind(later).fetch_one(&self.pool).await.unwrap()
                    ] }], "evidence": "needs the later item first" }]);
                    sqlx::query(
                        "UPDATE pipelines SET metadata = jsonb_set(metadata, '{pendingItemEdits}',
                            COALESCE(metadata->'pendingItemEdits', '[]'::jsonb) || $2::jsonb) WHERE id = $1::uuid",
                    )
                    .bind(&run.pipeline_id)
                    .bind(edit.to_string())
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                if item.auto_self {
                    let edit = json!([{ "update": [{ "id": run.item.as_ref().unwrap().0, "parallel": "auto" }],
                        "evidence": "the conflict is resolved" }]);
                    sqlx::query(
                        "UPDATE pipelines SET metadata = jsonb_set(metadata, '{pendingItemEdits}',
                            COALESCE(metadata->'pendingItemEdits', '[]'::jsonb) || $2::jsonb) WHERE id = $1::uuid",
                    )
                    .bind(&run.pipeline_id)
                    .bind(edit.to_string())
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                if let Some(add) = item.queue_add {
                    let edit = json!([{ "add": [{ "title": add, "touches": [add.to_lowercase()] }],
                        "evidence": "queued while lanes run" }]);
                    sqlx::query(
                        "UPDATE pipelines SET metadata = jsonb_set(metadata, '{pendingItemEdits}',
                            COALESCE(metadata->'pendingItemEdits', '[]'::jsonb) || $2::jsonb) WHERE id = $1::uuid",
                    )
                    .bind(&run.pipeline_id)
                    .bind(edit.to_string())
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                if let Some(entry) = item.await_history {
                    tokio::time::timeout(Duration::from_secs(20), async {
                        while !outcome(&self.pool, &run.pipeline_id)
                            .await
                            .history
                            .iter()
                            .any(|h| h == entry)
                        {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{entry} never happened"));
                }
                if let Some(first) = item.await_merging {
                    let merging = format!(
                        "SELECT EXISTS (SELECT 1 FROM plan_items WHERE pipeline_id = $1::uuid
                          AND title = '{first}' AND lane->>'state' IN ('merging', 'gating'))"
                    );
                    tokio::time::timeout(Duration::from_mins(1), async {
                        while !sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(merging.as_str()))
                            .bind(&run.pipeline_id)
                            .fetch_one(&self.pool)
                            .await
                            .unwrap()
                        {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{first} never started merging"));
                }
                let first = self.log.lock().unwrap().implement_inputs[&title].len() == 1;
                let own_id = run.item.as_ref().unwrap().0.clone();
                if item.undecided {
                    return reply(format!(
                        "need a choice\n```handoff\n{{\"completedWork\": \"nothing\", \"blockedOnDecision\": {{\"itemId\": \"{own_id}\", \"question\": \"Which way for {title}?\", \"options\": [\"left\", \"right\"]}}}}\n```"
                    ));
                }
                if item.defer_once && first {
                    return reply("later\n```handoff\n{\"completedWork\": \"waiting\", \"deferredUntil\": \"2099-01-01T00:00:00Z\", \"deferredReason\": \"not yet\"}\n```".to_owned());
                }
                if let (Some(other), true) = (item.wait_on, first) {
                    let other_id: String = sqlx::query_scalar(
                        "SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid AND title = $2",
                    )
                    .bind(&run.pipeline_id)
                    .bind(other)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
                    return reply(format!(
                        "blocked\n```handoff\n{{\"completedWork\": \"half\", \"waitingOnItems\": [\"{other_id}\"]}}\n```"
                    ));
                }
                if item.decide {
                    let asked = self.log.lock().unwrap().implement_inputs[&title].len();
                    if asked == 1 {
                        let mut item_id = run.item.as_ref().unwrap().0.clone();
                        // `meta.decisionOn`: the decision is asked on this
                        // other item, blocking this one (#9).
                        if let Some(on) = self.meta["decisionOn"].as_str() {
                            item_id = sqlx::query_scalar(
                                "SELECT id::text FROM plan_items WHERE pipeline_id = $1::uuid AND title = $2",
                            )
                            .bind(&run.pipeline_id)
                            .bind(on)
                            .fetch_one(&self.pool)
                            .await
                            .unwrap();
                        }
                        // `meta.decisionNoOptions`: an open question (#11).
                        let options = if self.meta["decisionNoOptions"] == true {
                            String::new()
                        } else {
                            ", \"options\": [\"left\", \"right\"]".to_owned()
                        };
                        return reply(format!(
                            "need a choice\n```handoff\n{{\"completedWork\": \"nothing\", \"blockedOnDecision\": {{\"itemId\": \"{item_id}\", \"question\": \"Which way?\"{options}}}}}\n```"
                        ));
                    }
                    let open = open_decisions(&outcome(&self.pool, &run.pipeline_id).await.meta);
                    self.log.lock().unwrap().open_on_rerun = open;
                    let row: (String, Option<String>, Option<String>) = sqlx::query_as(
                        "SELECT status::text, input, output FROM pipeline_nodes
                          WHERE pipeline_id = $1::uuid AND name = 'Implement'",
                    )
                    .bind(&run.pipeline_id)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
                    self.log.lock().unwrap().rerun_node = Some(row);
                }
                tokio::time::sleep(Duration::from_millis(item.implement_ms.max(30))).await;
                if let Some(text) = item.implement_reply {
                    return reply(text.to_owned());
                }
                reply(format!("implemented {title}"))
            }
            "Testing" => {
                // The full suite: a heavy command, under the run's heavy gate.
                let gate = run
                    .heavy_gate
                    .clone()
                    .expect("a lane stage gets the heavy gate");
                let _permit = gate.acquire().await.unwrap();
                {
                    let mut l = self.log.lock().unwrap();
                    l.heavy_now += 1;
                    l.heavy_uses += 1;
                    l.heavy_peak = l.heavy_peak.max(l.heavy_now);
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
                self.log.lock().unwrap().heavy_now -= 1;
                let mut files: Vec<String> = std::fs::read_dir(cwd.unwrap())
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .filter(|f| f != ".git")
                    .collect();
                files.sort();
                self.log.lock().unwrap().seen.insert(title.clone(), files);
                reply(format!("tested {title}"))
            }
            "QA" if self.meta["criteriaPass"] == true => {
                self.log
                    .lock()
                    .unwrap()
                    .runs
                    .push(format!("QA-criteria:{title}"));
                let acceptance: Vec<String> = sqlx::query_scalar(
                    "SELECT jsonb_array_elements_text(COALESCE(acceptance, '[]'::jsonb)) FROM plan_items WHERE id = $1::uuid",
                )
                .bind(&run.item.as_ref().unwrap().0)
                .fetch_all(&self.pool)
                .await
                .unwrap();
                let criteria: Vec<Value> = acceptance
                    .iter()
                    .map(|c| json!({ "criterion": c, "met": true, "evidence": format!("checked: {c}") }))
                    .collect();
                reply(format!(
                    "```json\n{}\n```",
                    json!({ "passed": true, "issues": [], "feedback": "ok", "whatIDidNotCheck": ["load"],
                        "confidence": "high", "criteria": criteria })
                ))
            }
            "QA" => {
                let mut l = self.log.lock().unwrap();
                l.qa_verified.push(run.framework_verified);
                l.active.remove(&title);
                l.events.push(format!("qa:{title}"));
                if item.qa_fail {
                    if let Some(v) = self.meta.get("qaFail") {
                        return reply(format!("```json\n{v}\n```"));
                    }
                    return reply(QA_FAIL.into());
                }
                if self.meta["hooks"] == true {
                    // A declared producer belongs to the audit scope: the
                    // scripted verdict must name it, like a real auditor.
                    return reply(QA_PASS.replace("\"ok\"", "\"Implement: checked item files\""));
                }
                reply(QA_PASS.into())
            }
            "Address" => {
                let first = self
                    .log
                    .lock()
                    .unwrap()
                    .runs
                    .iter()
                    .filter(|r| **r == format!("Address:{title}"))
                    .count()
                    == 1;
                if item.pause_and_rescope && first {
                    octipus_agent::pipeline_walk::request_pause(&self.pool, &run.pipeline_id)
                        .await
                        .unwrap();
                    sqlx::query("UPDATE plan_items SET detail = 'rescoped' WHERE id = $1::uuid")
                        .bind(&run.item.as_ref().unwrap().0)
                        .execute(&self.pool)
                        .await
                        .unwrap();
                    // Lanes see the request at their next tick: stop in Address.
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
                reply(format!("Address {title}"))
            }
            other => reply(format!("{other} {title}")),
        }
    }
}

impl PipelineEffects for Fx {
    /// `meta.autonomy`: the environment granting autonomy (`"error"`:
    /// `executionEnvironmentFor` refuses); `meta.autonomyCalls` revokes it
    /// after that many resolutions.
    async fn pipeline_autonomy(
        &self,
        user_id: &str,
        _workspace_id: Option<&str>,
        context: &Value,
    ) -> Result<Option<AutonomyEnvironment>, String> {
        assert_eq!(user_id, USER);
        let calls = {
            let mut l = self.log.lock().unwrap();
            l.autonomy_contexts.push(context.clone());
            l.autonomy_contexts.len()
        };
        let env = &self.meta["autonomy"];
        if env == "error" {
            return Err("The default execution environment is disabled.".into());
        }
        if env.is_null()
            || self.meta["autonomyCalls"]
                .as_u64()
                .is_some_and(|n| calls as u64 > n)
        {
            return Ok(None);
        }
        Ok(Some(AutonomyEnvironment {
            id: env["id"].as_str().unwrap().into(),
            name: env["name"].as_str().unwrap().into(),
            revision: env["revision"].as_i64().unwrap(),
        }))
    }

    async fn notify(&self, notice: Notice) {
        self.log
            .lock()
            .unwrap()
            .notices
            .push((notice.kind.into(), notice.title, notice.body));
    }

    async fn verify_command(&self, run: VerifyRun) -> String {
        self.log.lock().unwrap().verify_commands.push(run.command);
        "VERIFY COMMAND: exit 0".into()
    }

    async fn evidence_hooks_configured(&self) -> bool {
        self.meta["hooks"].as_bool().unwrap_or(false)
    }

    async fn run_evidence_hooks(&self, request: EvidenceRequest) -> EvidenceRun {
        let visit = {
            let mut log = self.log.lock().unwrap();
            log.hook_scopes.push(request.check_scope);
            log.hook_scopes.len()
        };
        // The backstop must inspect the merged tree, containing both items.
        assert_eq!(
            std::fs::read_to_string(self.git.repo.join("a.txt")).unwrap(),
            "A\n"
        );
        assert_eq!(
            std::fs::read_to_string(self.git.repo.join("b.txt")).unwrap(),
            "B\n"
        );
        if self.meta["hookBlockedOnce"] == true && visit == 1 {
            return EvidenceRun {
                blocked: Some("scripted hook runner unavailable".into()),
                ..EvidenceRun::default()
            };
        }
        let passed = self.meta["hookFails"] != true;
        EvidenceRun {
            results: vec![EvidenceHookResult {
                name: "merged-tree".into(),
                command: "scripted merged-tree check".into(),
                passed,
                exit_code: Some(i64::from(!passed)),
                ..EvidenceHookResult::default()
            }],
            ..EvidenceRun::default()
        }
    }

    async fn run_stage(&self, run: StageRun) -> StageResult {
        // `meta.leftovers` (#44): Implement leaves a process in its worktree
        // and a container labelled with its lane behind.
        // `meta.needsDeps` (#42): Implement runs the dependency-consuming
        // command in its worktree, as a test command would.
        if self.meta["needsDeps"] == true
            && run.name == "Implement"
            && let (Some(cwd), Some((_, title))) = (&run.cwd, &run.item)
        {
            let ok = Command::new("sh")
                .args(["-c", "cat deps/lib.txt"])
                .current_dir(cwd)
                .output()
                .unwrap();
            DEPS.lock().unwrap().push((
                title.clone(),
                if ok.status.success() {
                    String::from_utf8_lossy(&ok.stdout).into_owned()
                } else {
                    String::from_utf8_lossy(&ok.stderr).into_owned()
                },
            ));
        }
        if self.meta["leftovers"] == true
            && run.name == "Implement"
            && let (Some(cwd), Some((item, _))) = (&run.cwd, &run.item)
        {
            let child = Command::new("sleep")
                .arg("300")
                .current_dir(cwd)
                .spawn()
                .unwrap();
            let cid = labelled_container(Some(item));
            LEFTOVERS.lock().unwrap().push((child, cid));
        }
        self.slot(run).await
    }

    async fn ask(&self, _pipeline_id: &str, ask: Ask) -> Answer {
        let title_in = |text: &str| {
            self.items
                .iter()
                .map(|i| i.title)
                .find(|t| text.contains(&format!("implemented {t}")))
                .unwrap()
        };
        let question = match ask {
            Ask::Human {
                node,
                title,
                question,
                options,
                fields,
            } => {
                self.log.lock().unwrap().human_questions.push(json!({
                    "node": node, "title": title, "question": question,
                    "options": options, "fields": fields,
                }));
                question
            }
            Ask::Step { summary, .. } => {
                let title = title_in(&summary);
                *self
                    .log
                    .lock()
                    .unwrap()
                    .step_asks
                    .entry(title.into())
                    .or_default() += 1;
                return Answer {
                    approved: true,
                    response: self.item(title).approval.map(str::to_owned),
                    reason: None,
                };
            }
            Ask::Plan { .. } => {
                let mut l = self.log.lock().unwrap();
                l.plan_asks += 1;
                if l.plan_asks as u64 <= self.meta["planExpires"].as_u64().unwrap_or(0) {
                    return Answer {
                        approved: false,
                        response: None,
                        reason: Some("Approval expired".into()),
                    };
                }
                return Answer {
                    approved: true,
                    response: None,
                    reason: None,
                };
            }
            // Node's lane fixture approves what it is not scripted for.
            Ask::Budget { .. } => {
                self.log.lock().unwrap().budget_asks += 1;
                return Answer {
                    approved: true,
                    response: Some("Approve".into()),
                    reason: None,
                };
            }
            Ask::Decision { options, .. } if self.items.iter().any(|i| i.decide) => {
                if self.meta["decisionNoOptions"] == true {
                    assert_eq!(options, None, "an open question offers no buttons");
                }
                let asked = {
                    let mut l = self.log.lock().unwrap();
                    l.decision_asks += 1;
                    l.decision_asks
                };
                // `meta.decisionHold`: nobody answers; only a withdrawal ends it.
                if self.meta["decisionHold"] == true {
                    std::future::pending::<()>().await;
                }
                // `meta.decisionExpires`: the first N decision prompts expire.
                if asked as u64 <= self.meta["decisionExpires"].as_u64().unwrap_or(0) {
                    return Answer {
                        approved: false,
                        response: None,
                        reason: Some("Approval expired".into()),
                    };
                }
                // `meta.decisionEditFirst`: the item is edited just before
                // the answer to the old prompt arrives (#9).
                if self.meta["decisionEditFirst"] == true {
                    sqlx::query(
                        "UPDATE plan_items SET detail = 'narrowed: no choice needed', updated_at = now() WHERE title = 'A'",
                    )
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                // `meta.decisionReplaceFirst`: a newer prompt on item A
                // replaces the one shown before its answer arrives (#9).
                if self.meta["decisionReplaceFirst"] == true {
                    sqlx::query(
                        "UPDATE pipelines SET metadata = jsonb_set(
                            CASE WHEN metadata->'pendingDecision' IS NULL THEN metadata
                                 ELSE jsonb_set(metadata, '{pendingDecision,question}', '\"a newer question\"') END,
                            ARRAY['openDecisions', (SELECT id::text FROM plan_items WHERE title = 'A'), 'question'],
                            '\"a newer question\"')",
                    )
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                // `meta.decisionSkipBlockedFirst`: the skip of the blocked
                // item A is applied just before the answer arrives (#9).
                if self.meta["decisionSkipBlockedFirst"] == true {
                    sqlx::query(
                        "UPDATE plan_items SET status = 'skipped', updated_at = now() WHERE title = 'A'",
                    )
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                if self.meta["decisionReplaceOpenOptions"] == true {
                    sqlx::query(
                        "UPDATE pipelines SET metadata = jsonb_set(metadata,
                            ARRAY['openDecisions', (SELECT id::text FROM plan_items WHERE title = 'A'), 'options'],
                            '[\"up\", \"down\"]')",
                    )
                    .execute(&self.pool)
                    .await
                    .unwrap();
                }
                // `meta.decisionText`: the typed answer (#11).
                let typed = self.meta["decisionText"].as_str().unwrap_or("left");
                return Answer {
                    approved: true,
                    response: Some(typed.into()),
                    reason: None,
                };
            }
            Ask::QaEscalation { verdict, .. } => {
                let mut l = self.log.lock().unwrap();
                l.escalations += 1;
                l.escalation_feedback.push(verdict.feedback);
                // `meta.qaRework`: answer the first N escalations with rework.
                if l.escalations as u64 <= self.meta["qaRework"].as_u64().unwrap_or(0) {
                    return Answer {
                        approved: true,
                        response: Some(octipus_agent::pipeline_walk::QA_REWORK.into()),
                        reason: None,
                    };
                }
                return Answer::default();
            }
            Ask::Decision { .. } | Ask::Profile { .. } => {
                return Answer::default();
            }
            // #57: the resume replay review is approved.
            Ask::Replay { .. } => {
                return Answer {
                    approved: true,
                    ..Answer::default()
                };
            }
        };
        let title = title_in(&question);
        let asked = {
            let mut l = self.log.lock().unwrap();
            let n = l.asks.entry(title.into()).or_default();
            *n += 1;
            *n
        };
        if self.hold == Some(title) {
            self.release.notified().await;
        }
        if self.expire == Some(title) && asked == 1 {
            return Answer {
                approved: false,
                response: None,
                reason: Some("Approval expired".into()),
            };
        }
        Answer {
            approved: true,
            response: Some(format!("go {title}")),
            reason: None,
        }
    }

    async fn post_merge_gates(
        &self,
        pipeline_id: &str,
        cwd: &str,
        _gates: Vec<VerifyRun>,
    ) -> Result<(), String> {
        let held = self.items.iter().find(|i| {
            i.gate_wait.is_some() && i.file.is_some_and(|f| Path::new(cwd).join(f).exists())
        });
        if let Some(i) = held
            && self.log.lock().unwrap().held_gates == 0
        {
            self.log.lock().unwrap().held_gates += 1;
            let other = i.gate_wait.unwrap();
            let queued = format!(
                "SELECT EXISTS (SELECT 1 FROM plan_items WHERE pipeline_id = $1::uuid
                  AND title = '{other}' AND lane->>'queueReason' = 'waiting for the merge lane')"
            );
            let deadline = Instant::now() + Duration::from_secs(20);
            while !sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(queued.as_str()))
                .bind(pipeline_id)
                .fetch_one(&self.pool)
                .await
                .unwrap()
            {
                if Instant::now() >= deadline {
                    let lanes: Vec<String> = sqlx::query_scalar(
                        "SELECT title || ' ' || coalesce(lane::text, 'null') FROM plan_items WHERE pipeline_id = $1::uuid",
                    )
                    .bind(pipeline_id)
                    .fetch_all(&self.pool)
                    .await
                    .unwrap();
                    panic!("{other} never queued for the merge: {lanes:#?}");
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if i.gate_pause {
                sqlx::query(
                    "UPDATE pipelines SET metadata = metadata || '{\"pauseRequested\": true}'::jsonb WHERE id = $1::uuid",
                )
                .bind(pipeline_id)
                .execute(&self.pool)
                .await
                .unwrap();
            }
            if i.rollback_fails {
                let dir = Path::new(cwd).join(i.file.unwrap());
                let dir = dir.parent().unwrap();
                std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o555))
                    .unwrap();
                return Err("cargo test: 1 failed".into());
            }
            return Ok(());
        }
        let red = self
            .items
            .iter()
            .find(|i| i.gate_red && i.file.is_some_and(|f| Path::new(cwd).join(f).exists()));
        if red.is_some() && self.log.lock().unwrap().red_gates == 0 {
            self.log.lock().unwrap().red_gates += 1;
            // While the unvalidated merge sits on the tip, a third lane opens.
            set_max_parallel(&self.pool, pipeline_id, 3).await;
            tokio::time::sleep(Duration::from_millis(2500)).await;
            return Err("cargo test: 1 failed".into());
        }
        Ok(())
    }

    fn lanes(&self) -> Option<GitLanes> {
        Some(self.git.clone())
    }

    /// `meta.head`: every QA attempt sees this one clean tree (#39).
    async fn workspace_head(&self, _cwd: Option<&str>) -> Option<String> {
        self.meta["head"].as_str().map(str::to_owned)
    }

    /// `meta.runRepository`: bind lanes the production way (#32), from the
    /// run's own `repoPath`, validated; otherwise the fixed test checkout.
    async fn lanes_for(&self, pipeline_id: &str) -> Result<Option<GitLanes>, String> {
        if self.meta["runRepository"] != true {
            return Ok(self.lanes());
        }
        let repo = pipeline_lanes::run_repository(&self.pool, pipeline_id)
            .await
            .map_err(|e| e.to_string())?;
        let home = self.git.root.parent().unwrap().join("home");
        Ok(repo
            .and_then(|repo| pipeline_lanes::validate_repository(&repo).ok())
            .map(|repo| pipeline_lanes::lanes_for(repo, &home, pipeline_id)))
    }

    /// `meta.lateLines[stage]`: the lines that stage changes (#50).
    async fn changed_lines(
        &self,
        stage: &str,
        _cwd: Option<&str>,
        _since: Option<&str>,
    ) -> Option<u64> {
        self.meta["lateLines"][stage].as_u64()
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
    for sql in [
        format!(
            "INSERT INTO users (id, username, email) VALUES ('{USER}', 'lanes', 'lanes@example.test')"
        ),
        format!(
            "INSERT INTO sessions (id, user_id, channel_type, channel_id) VALUES ('{SESSION}', '{USER}', 'webchat', 'lanes-1')"
        ),
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&pool)
            .await
            .unwrap();
    }
    (pg, pool)
}

fn config() -> RunConfig {
    RunConfig {
        root_agent_id: "orch-lanes".into(),
        session_id: SESSION.into(),
        user_id: USER.into(),
        workspace_id: None,
        title: "lanes".into(),
        type_: "lanes".into(),
        description: "parallel lanes".into(),
        params: Vec::new(),
        max_retries: None,
        attended: None,
        default_token_budget: 0,
        remote: false,
        space: false,
    }
}

async fn set_max_parallel(pool: &PgPool, pipeline: &str, n: i64) {
    sqlx::query("UPDATE pipelines SET max_parallel_items = $2 WHERE id = $1::uuid")
        .bind(pipeline)
        .bind(i32::try_from(n).unwrap())
        .execute(pool)
        .await
        .unwrap();
}

struct Outcome {
    status: String,
    summary: String,
    items: HashMap<String, String>,
    /// Title → plan item id.
    ids: HashMap<String, String>,
    /// Title → `plan_items.lane` (Node's `LaneState`, `Null` when none).
    lanes: HashMap<String, Value>,
    meta: Value,
    /// `laneHistory` as `event:title`.
    history: Vec<String>,
}

async fn outcome(pool: &PgPool, id: &str) -> Outcome {
    let (status, summary, meta): (String, Option<String>, String) = sqlx::query_as(
        "SELECT status::text, summary, metadata::text FROM pipelines WHERE id = $1::uuid",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap();
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT title, status::text, id::text, lane::text FROM plan_items WHERE pipeline_id = $1::uuid",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let meta: Value = serde_json::from_str(&meta).unwrap();
    let history = meta["laneHistory"]
        .as_array()
        .map(|h| {
            h.iter()
                .map(|e| {
                    format!(
                        "{}:{}",
                        e["event"].as_str().unwrap(),
                        e["item"].as_str().unwrap()
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Outcome {
        status,
        summary: summary.unwrap_or_default(),
        items: rows.iter().map(|r| (r.0.clone(), r.1.clone())).collect(),
        ids: rows.iter().map(|r| (r.0.clone(), r.2.clone())).collect(),
        lanes: rows
            .iter()
            .map(|r| {
                let lane =
                    r.3.as_deref()
                        .map_or(Value::Null, |l| serde_json::from_str(l).unwrap());
                (r.0.clone(), lane)
            })
            .collect(),
        meta,
        history,
    }
}

/// Most items in a lane at once, from the scheduler's own history.
fn lane_peak(history: &[String]) -> usize {
    let (mut now, mut peak) = (0usize, 0usize);
    for h in history {
        if h.starts_with("started:") {
            now += 1;
            peak = peak.max(now);
        } else if [
            "merged:",
            "requeued_serially:",
            "failed:",
            "blocked:",
            "halted:",
            "skipped:",
        ]
        .iter()
        .any(|p| h.starts_with(p))
        {
            now -= 1;
        }
    }
    peak
}

fn at(history: &[String], entry: &str) -> usize {
    history
        .iter()
        .position(|h| h == entry)
        .unwrap_or_else(|| panic!("{entry} not in {history:?}"))
}

async fn walk(
    pool: &PgPool,
    git: GitLanes,
    items: Vec<Item>,
    meta: Value,
    body: &[&str],
) -> (Arc<PipelineManager<Fx>>, String) {
    let fx = Fx::new(pool, git, items, meta);
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let (id, _) = manager
        .create_and_run(&config(), &specs(body), |_| {})
        .await
        .unwrap();
    (manager, id)
}

fn lane(touches: &[&str]) -> Option<Value> {
    Some(json!({ "touches": touches }))
}

fn item(title: &'static str, lane: Option<Value>) -> Item {
    Item {
        title,
        lane,
        ..Item::default()
    }
}

fn evidence_items() -> Vec<Item> {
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

fn evidence_specs() -> Vec<StageSpec> {
    let mut stages = specs(&["Implement", "QA"]);
    stages[1].produces_artifacts = true;
    stages[2].verify_command = Some("scripted project check".into());
    stages
}

/// In the serial path the same command runs once, just before the last QA.
/// Earlier items must not claim framework verification they never received.
#[tokio::test]
async fn serial_verify_command_runs_only_for_last_item() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let fx = Fx::new(
        &pool,
        git,
        vec![item("A", None), item("B", None)],
        json!({"maxParallelItems": 1}),
    );
    let mut stages = specs(&["Implement", "QA"]);
    stages[2].verify_command = Some("scripted project check".into());
    let manager = PipelineManager::new(pool.clone(), fx);
    let (id, _) = manager
        .create_and_run(&config(), &stages, |_| {})
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.verify_commands, ["scripted project check"]);
    assert_eq!(log.qa_verified, [false, true]);
    assert!(log.hook_scopes.is_empty());
}

/// A lane lacks its siblings' changes: neither a project-wide verify command
/// nor evidence hooks may run there. The final hook sees both merged files.
#[tokio::test]
async fn lane_evidence_runs_only_after_merge_and_verify_command_is_skipped() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let fx = Fx::new(
        &pool,
        git,
        evidence_items(),
        json!({"maxParallelItems": 2, "hooks": true}),
    );
    let manager = PipelineManager::new(pool.clone(), fx);
    let (id, _) = manager
        .create_and_run(&config(), &evidence_specs(), |_| {})
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    let log = manager.effects().log.lock().unwrap();
    assert!(log.verify_commands.is_empty(), "{:?}", log.verify_commands);
    assert_eq!(log.hook_scopes, ["run:final"]);
    assert_eq!(log.qa_verified, [false, false]);
    assert_eq!(log.implement_inputs["A"].len(), 1);
    assert_eq!(log.implement_inputs["B"].len(), 1);
}

/// A passing lane audit cannot override a failing merged-tree hook. No lane
/// is reimplemented after this final failure; the run remains unaccepted.
#[tokio::test]
async fn lane_evidence_final_failure_rejects_successful_lane_audits() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let fx = Fx::new(
        &pool,
        git,
        evidence_items(),
        json!({"maxParallelItems": 2, "hooks": true, "hookFails": true}),
    );
    let manager = PipelineManager::new(pool.clone(), fx);
    let (id, _) = manager
        .create_and_run(&config(), &evidence_specs(), |_| {})
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "failed", "{}", o.summary);
    assert!(
        o.summary
            .contains("failed when the run was about to complete")
    );
    assert!(o.items.values().all(|s| s == "done"));
    let rows: Vec<(bool, String)> = sqlx::query_as(
        "SELECT passed, detail->>'checkScope' FROM verification_evidence
         WHERE pipeline_id = $1::uuid AND kind = 'pre_verify'",
    )
    .bind(&id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, [(false, "run:final".into())]);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.hook_scopes, ["run:final"]);
    assert_eq!(log.implement_inputs["A"].len(), 1);
    assert_eq!(log.implement_inputs["B"].len(), 1);
}

/// A hook runner refusal at the backstop checkpoints after all lanes merged.
/// Repairing it and resuming must run only the hook, without replaying workers.
#[tokio::test]
async fn lane_evidence_final_block_resume_replays_no_stage() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let fx = Fx::new(
        &pool,
        git,
        evidence_items(),
        json!({"maxParallelItems": 2, "hooks": true, "hookBlockedOnce": true}),
    );
    let manager = PipelineManager::new(pool.clone(), fx);
    let stages = evidence_specs();
    let (id, _) = manager
        .create_and_run(&config(), &stages, |_| {})
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    assert!(o.meta["environmentBlock"]["itemId"].is_null());
    let before = manager.effects().log.lock().unwrap().runs.clone();
    manager
        .resume(&config(), &id, &stages, None, false)
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.hook_scopes, ["run:final", "run:final"]);
    assert_eq!(log.runs, before);
    assert!(log.verify_commands.is_empty());
}

/// Coordinator-owned criteria block only their lane, before its worker runs.
/// The sibling merges; after a visible-plan repair only the blocked lane runs.
#[tokio::test]
async fn lane_coordinator_criterion_blocks_before_worker_and_resumes_after_repair() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let (manager, id) = walk(
        &pool,
        git,
        evidence_items(),
        json!({"maxParallelItems": 2,
            "criteria": {"A": ["visible plan step g01 is done"]}}),
        &body,
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(o.items["A"], "pending");
    assert_eq!(o.items["B"], "done");
    let a = &o.lanes["A"];
    assert_eq!(a["state"], "blocked");
    assert_eq!(a["block"]["kind"], "paused");
    assert!(a["block"]["reason"].as_str().unwrap().contains("g01"));
    assert!(a["walk"].is_object());
    {
        let log = manager.effects().log.lock().unwrap();
        assert!(
            !log.runs.iter().any(|r| r.ends_with(":A")),
            "{:?}",
            log.runs
        );
        assert_eq!(log.implement_inputs["B"].len(), 1);
    }
    let plan = json!({"revision": 7, "previous": [], "current": {
        "id": "wp-1", "revision": 7, "kind": "execution", "title": "Visible",
        "goal": "Ship", "steps": [{"id": "g01", "title": "step", "status": "done", "evidence": ""}],
        "updatedAt": "2026-12-04T00:00:00.000Z", "feedback": [], "history": []
    }});
    sqlx::query(
        "UPDATE sessions SET metadata = COALESCE(metadata, '{}'::jsonb) ||
           jsonb_build_object('workPlan', $2::jsonb) WHERE id = $1::uuid",
    )
    .bind(SESSION)
    .bind(plan.to_string())
    .execute(&pool)
    .await
    .unwrap();
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.implement_inputs["A"].len(), 1);
    assert_eq!(log.implement_inputs["B"].len(), 1);
    assert!(log.implement_inputs["A"][0].contains("revision 7"));
    assert!(at(&o.history, "merged:B") < at(&o.history, "merged:A"));
}

/// R1: B depends on A, C touches what A touches: B never starts before A
/// merged and C never runs alongside A; B and C then run side by side.
#[tokio::test]
async fn r1_depends_on_and_touches_order_lanes() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        item("A", lane(&["src/a.rs"])),
        item(
            "B",
            Some(json!({ "touches": ["src/b.rs"], "dependsOn": ["A"] })),
        ),
        item("C", lane(&["src/a.rs"])),
    ];
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 3 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    assert!(at(h, "started:B") > at(h, "merged:A"), "{h:?}");
    assert!(at(h, "started:C") > at(h, "merged:A"), "{h:?}");
    assert!(at(h, "queued:B") < at(h, "merged:A"));
    assert!(at(h, "queued:C") < at(h, "merged:A"));
    let reasons: Vec<&str> = o.meta["laneHistory"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "queued")
        .filter_map(|e| e["reason"].as_str())
        .collect();
    assert!(
        reasons.iter().any(|r| r.contains("dependency")),
        "{reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r.contains("touches overlap")),
        "{reasons:?}"
    );
    assert_eq!(lane_peak(h), 2, "B and C run together after A: {h:?}");
    assert!(manager.effects().log.lock().unwrap().peak <= 2);
    assert!(o.items.values().all(|s| s == "done"));
}

/// #40: a ready exclusive item holds the next opening; a later parallel
/// item that does not overlap anything waits behind it instead of starving it.
#[tokio::test]
async fn exclusive_item_holds_the_next_opening_issue40() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            title: "A",
            lane: lane(&["src/a.rs"]),
            implement_ms: 150,
            ..Item::default()
        },
        item("X", lane(&["db-schema"])),
        item("C", lane(&["src/c.rs"])),
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 3 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    assert!(at(h, "started:X") > at(h, "merged:A"), "{h:?}");
    assert!(at(h, "started:C") > at(h, "merged:X"), "{h:?}");
    let reserved = o.meta["laneHistory"].as_array().unwrap().iter().any(|e| {
        e["event"] == "queued"
            && e["reason"]
                .as_str()
                .is_some_and(|r| r.contains("reserved for serial item \"X\""))
    });
    assert!(reserved, "{:?}", o.meta["laneHistory"]);
}

/// #40, the A–H order: B, C, D overlap each other; A (exclusive) comes
/// after them; E–H are independent behind A. A starts as soon as the lane
/// running when it began to wait finishes, before C or D; E–H start
/// together right after A merges. The wait is exposed (since, blocking).
#[tokio::test]
async fn oldest_exclusive_item_runs_next_then_the_rest_fan_out_issue40() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let shared = |t: &'static str| Item {
        implement_ms: 200,
        ..item(t, lane(&["shared/x"]))
    };
    let items = vec![
        shared("B"),
        shared("C"),
        shared("D"),
        item("A", lane(&["db-schema"])),
        item("E", lane(&["e"])),
        item("F", lane(&["f"])),
        item("G", lane(&["g"])),
        item("H", lane(&["h"])),
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 8 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    assert!(at(h, "started:A") > at(h, "merged:B"), "{h:?}");
    for t in ["C", "D"] {
        assert!(
            at(h, &format!("started:{t}")) > at(h, "merged:A"),
            "{t}: {h:?}"
        );
    }
    let next_merge = h
        .iter()
        .enumerate()
        .skip(at(h, "merged:A") + 1)
        .find(|(_, e)| e.starts_with("merged:"))
        .map_or(h.len(), |(n, _)| n);
    for t in ["E", "F", "G", "H"] {
        let s = at(h, &format!("started:{t}"));
        assert!(
            s > at(h, "merged:A") && s < next_merge,
            "{t} fans out after A: {h:?}"
        );
    }
    let wait = &o.lanes["A"]["exclusiveWait"];
    assert!(wait["since"].is_string(), "{wait}");
    assert!(wait["waitedSeconds"].as_i64().is_some(), "{wait}");
    let blocking: Vec<&str> = wait["blocking"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(blocking.contains(&"E") && blocking.contains(&"C"), "{wait}");
}

/// R2: five independent items with `maxParallelItems=3`: at most three at
/// once, the next starts when one finishes, starts in ordinal order. A
/// spawn refused by the concurrency cap waits and keeps its place.
#[tokio::test]
async fn r2_three_lanes_for_five_items_in_ordinal_order() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let names = ["one", "two", "three", "four", "five"];
    let items = names
        .iter()
        .enumerate()
        .map(|(n, t)| Item {
            title: t,
            lane: lane(&[&format!("src/{t}.rs")]),
            implement_ms: 60 + 40 * u64::try_from(n).unwrap(),
            at_capacity: *t == "two",
            ..Item::default()
        })
        .collect();
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 3 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let starts: Vec<&str> = o
        .history
        .iter()
        .filter_map(|h| h.strip_prefix("started:"))
        .collect();
    assert_eq!(starts, names);
    let h = &o.history;
    let first_merge = h.iter().position(|e| e.starts_with("merged:")).unwrap();
    assert!(at(h, "started:three") < first_merge);
    assert!(at(h, "started:four") > first_merge, "{h:?}");
    assert!(h.iter().any(|e| e == "queued:four"));
    assert!(!h.iter().any(|e| e.starts_with("failed:")));
    assert_eq!(lane_peak(h), 3, "{h:?}");
    let log = manager.effects().log.lock().unwrap();
    assert!(log.peak <= 3, "{:?}", log.events);
    assert!(log.events.contains(&"refused:two".to_owned()));
    assert!(o.items.values().all(|s| s == "done"));
    assert_eq!(o.meta["laneBudget"]["maxParallelItems"], 3);
}

/// A run that kept its lane count in `metadata.maxParallelItems` (before
/// `pipelines.max_parallel_items`) gets it copied into the column once; the
/// key is dropped and the column rules from then on.
#[tokio::test]
async fn legacy_metadata_lane_count_moves_to_the_column_once() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = ["one", "two", "three"]
        .iter()
        .map(|t| Item {
            implement_ms: 150,
            ..item(t, lane(&[&format!("src/{t}.rs")]))
        })
        .collect();
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "legacyMaxParallelItems": 2 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(lane_peak(&o.history), 2, "{:?}", o.history);
    assert!(o.meta.get("maxParallelItems").is_none(), "{}", o.meta);
    let column: i32 =
        sqlx::query_scalar("SELECT max_parallel_items FROM pipelines WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(column, 2);
    for t in ["one", "two", "three"] {
        let l = &o.lanes[t];
        assert_eq!(
            (l["state"].as_str(), l["mergeState"].as_str()),
            (Some("done"), Some("merged")),
            "{t}: {l}"
        );
        assert!(
            l.get("walk").is_none() && l["updatedAt"].is_string(),
            "{t}: {l}"
        );
    }
}

/// R3: two items editing different files in parallel each see only their
/// own change during Testing; worktrees are gone afterwards and an orphan
/// lane worktree is reaped.
#[tokio::test]
async fn r3_each_lane_sees_only_its_own_worktree() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let orphan = git.root.join("deadbeef");
    sh(
        &git.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "octipus-lane/deadbeef",
            orphan.to_str().unwrap(),
        ],
    );
    let items = vec![
        Item {
            file: Some("x.txt"),
            implement_ms: 80,
            ..item("X", lane(&["x.txt"]))
        },
        Item {
            file: Some("y.txt"),
            implement_ms: 80,
            ..item("Y", lane(&["y.txt"]))
        },
    ];
    let repo_dir = git.repo.clone();
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2 }),
        &["Implement", "Testing", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(lane_peak(&o.history), 2);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.seen["X"], ["shared.txt", "x.txt"]);
    // Both lanes' heavy Testing commands went through the one heavy gate.
    assert_eq!((log.heavy_uses, log.heavy_peak), (2, 1));
    assert_eq!(log.seen["Y"], ["shared.txt", "y.txt"]);
    assert!(repo_dir.join("x.txt").exists() && repo_dir.join("y.txt").exists());
    let worktrees = sh(&repo_dir, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
    assert!(!orphan.exists());
}

/// R4: two items wrongly declared independent both append to one file. The
/// second merge conflicts; that item is requeued serially with the conflict
/// as evidence, redone on the new tip and merged green. Which lane reaches the
/// merge queue first is not part of the contract, so the test reads the
/// winner from the history and checks the loser, whichever it is.
#[tokio::test]
async fn r4_conflicting_merge_is_requeued_serially_and_finishes_green() {
    check_conflict_requeue(None).await;
}

#[tokio::test]
async fn r4_a_wins_and_b_is_requeued_serially() {
    check_conflict_requeue(Some("A")).await;
}

#[tokio::test]
async fn r4_b_wins_and_a_is_requeued_serially() {
    check_conflict_requeue(Some("B")).await;
}

async fn check_conflict_requeue(merge_first: Option<&str>) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            file: Some("shared.txt"),
            append: true,
            ..item("A", lane(&["part-a"]))
        },
        Item {
            file: Some("shared.txt"),
            append: true,
            ..item("B", lane(&["part-b"]))
        },
    ];
    let repo_dir = git.repo.clone();
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2, "mergeFirst": merge_first }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    // The coordinator logs lane ends in the order it collects them, so a
    // loser's requeue may be logged before the winner's merge; the requeue,
    // not the first `merged:` event, names the loser.
    let loser = h
        .iter()
        .find_map(|e| e.strip_prefix("requeued_serially:"))
        .unwrap_or_else(|| panic!("no requeue in {h:?}"));
    assert!(matches!(loser, "A" | "B"), "unexpected loser: {h:?}");
    let winner = if loser == "A" { "B" } else { "A" };
    if let Some(expected) = merge_first {
        assert_eq!(winner, expected, "{h:?}");
    }
    // Both lanes ran side by side off the old tip, so the second merge must conflict.
    assert!(h.contains(&format!("merged:{winner}")), "{h:?}");
    let requeued = format!("requeued_serially:{loser}");
    assert!(
        at(h, &format!("started:{loser}")) < at(h, &requeued),
        "{h:?}"
    );
    assert!(
        at(h, &format!("started:{winner}")) < at(h, &requeued),
        "{h:?}"
    );
    assert!(
        at(h, &requeued) < at(h, &format!("merged:{loser}")),
        "{h:?}"
    );
    assert!(!h.contains(&format!("requeued_serially:{winner}")), "{h:?}");
    let requeue = o.meta["laneHistory"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "requeued_serially")
        .unwrap();
    assert!(
        requeue["reason"]
            .as_str()
            .unwrap()
            .contains("touches declaration was wrong")
    );
    let serial = |title: &str| o.lanes[title]["serial"] == true;
    assert!(serial(loser));
    assert!(!serial(winner));
    let lost = &o.lanes[loser];
    assert_eq!(lost["requeues"], 1);
    assert_eq!(lost["mergeState"], "merged", "the serial retry merged");
    assert_eq!(lost["state"], "done");
    assert!(o.items.values().all(|s| s == "done"));
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        format!("base\n{winner}\n{loser}\n")
    );
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.implement_inputs[winner].len(), 1);
    let inputs = &log.implement_inputs[loser];
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].starts_with("Previous attempt had issues:"));
    assert!(inputs[1].contains("merge conflict"));
}

/// R5: item A waits on a user decision while B and C finish and merge;
/// the run never pauses, and answering A resumes only A.
#[tokio::test]
async fn r5_a_decision_blocks_only_its_lane() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let fx = Fx {
        hold: Some("A"),
        ..Fx::new(
            &pool,
            git,
            vec![
                item("A", lane(&["a"])),
                item("B", lane(&["b"])),
                item("C", lane(&["c"])),
            ],
            json!({ "maxParallelItems": 3 }),
        )
    };
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let m = manager.clone();
    let walker = tokio::spawn(async move {
        m.create_and_run(&config(), &specs(&["Implement", "Decide", "QA"]), |_| {})
            .await
            .unwrap()
    });
    let id = loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let row: Option<String> = sqlx::query_scalar("SELECT id::text FROM pipelines LIMIT 1")
            .fetch_optional(&pool)
            .await
            .unwrap();
        if let Some(id) = row {
            let o = outcome(&pool, &id).await;
            if o.items.get("B").is_some_and(|s| s == "done")
                && o.items.get("C").is_some_and(|s| s == "done")
            {
                assert_eq!(o.items["A"], "running");
                assert_eq!(o.status, "running");
                break id;
            }
        }
    };
    manager.effects().release.notify_one();
    walker.await.unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(at(&o.history, "merged:C") < at(&o.history, "merged:A"));
    assert!(at(&o.history, "merged:B") < at(&o.history, "merged:A"));
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(
        log.asks,
        HashMap::from([("A".into(), 1), ("B".into(), 1), ("C".into(), 1)])
    );
}

/// Item 3c-5c, R5: a stage's own stop (an environment block after its one
/// correction, a deferral) blocks only its lane: the run is not paused by
/// it, the sibling lane merges, and the block is recorded on the run.
#[tokio::test]
async fn structured_stops_block_only_their_lane() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            implement_reply: Some(
                "no toolchain\n```handoff\n{\"completedWork\": \"nothing\", \"environmentBlocked\": \"cargo test: docker: command not found\"}\n```",
            ),
            ..item("A", lane(&["a"]))
        },
        Item {
            implement_reply: Some(
                "later\n```handoff\n{\"completedWork\": \"waiting\", \"deferredUntil\": \"2099-01-01T00:00:00Z\", \"deferredReason\": \"not yet\"}\n```",
            ),
            ..item("B", lane(&["b"]))
        },
        item("C", lane(&["c"])),
    ];
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 3 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.items["C"], "done");
    assert_eq!(
        (o.items["A"].as_str(), o.items["B"].as_str()),
        ("pending", "pending")
    );
    assert!(
        o.history.contains(&"blocked:A".to_owned()),
        "{:?}",
        o.history
    );
    assert!(
        o.history.contains(&"blocked:B".to_owned()),
        "{:?}",
        o.history
    );
    assert!(
        o.history.contains(&"merged:C".to_owned()),
        "{:?}",
        o.history
    );
    assert_ne!(o.status, "failed", "{}", o.summary);
    let a = item_id(&o, "A");
    assert_eq!(o.meta["environmentBlock"]["itemId"], json!(a));
    assert_eq!(
        o.meta["environmentCorrections"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );
    // #7: the deferral is B's own state; the run wakes at it.
    assert_eq!(o.lanes["B"]["block"]["kind"], "deferred");
    assert_eq!(o.lanes["B"]["block"]["until"], "2099-01-01T00:00:00.000Z");
    assert_eq!(o.meta["resumeAfter"], "2099-01-01T00:00:00.000Z");
    assert_eq!(o.meta["deferredItemId"], json!(item_id(&o, "B")));
    let log = manager.effects().log.lock().unwrap();
    let runs = |t: &str| {
        log.runs
            .iter()
            .filter(|r| *r == &format!("Implement:{t}"))
            .count()
    };
    // A: the report and its one correction; B: once; neither reached QA.
    assert_eq!((runs("A"), runs("B")), (2, 1));
    assert!(!log.runs.contains(&"QA:A".to_owned()) && !log.runs.contains(&"QA:B".to_owned()));
    assert!(log.implement_inputs["A"][1].contains("ENVIRONMENT REPORT NEEDS CORRECTION"));
}

/// Known issue #3, serial and lane paths: an unanswered decision holds only
/// its item and the item that depends on it; the independent item runs.
#[tokio::test]
async fn a_decision_holds_only_its_item_and_dependents_issue3() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                undecided: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
            item("C", Some(json!({ "touches": ["c"], "dependsOn": ["A"] }))),
        ];
        let meta = json!({ "maxParallelItems": parallel });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert_eq!(o.items["B"], "done", "parallel {parallel}");
        assert_eq!(
            (o.items["A"].as_str(), o.items["C"].as_str()),
            ("pending", "pending"),
            "parallel {parallel}"
        );
        assert_eq!(
            o.lanes["A"]["block"]["kind"], "decision",
            "parallel {parallel}"
        );
        assert!(
            o.summary.contains("Which way for A?") || o.summary.contains("decision"),
            "{}",
            o.summary
        );
        let log = manager.effects().log.lock().unwrap();
        assert!(
            !log.runs.contains(&"Implement:C".to_owned()),
            "{:?}",
            log.runs
        );
        assert!(log.runs.contains(&"QA:B".to_owned()), "{:?}", log.runs);
    }
}

/// The same database, but the answer to a query that locks rows takes 100 ms:
/// a lane that waits for one is then often still when the walker goes on.
async fn slow_locks(pg: &Pg) -> PgPool {
    let (user, host) = pg.url.split_once('@').unwrap();
    let (host, db) = host.split_once('/').unwrap();
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = proxy.local_addr().unwrap().port();
    let host = host.to_owned();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = proxy.accept().await {
            let mut server = tokio::net::TcpStream::connect(&host).await.unwrap();
            tokio::spawn(async move {
                let (mut ask, mut answer) = (vec![0; 1 << 16], vec![0; 1 << 16]);
                let mut locks = 0;
                loop {
                    tokio::select! {
                        n = client.read(&mut ask) => {
                            let Ok(n @ 1..) = n else { return };
                            if ask[..n].windows(10).any(|w| w == b"FOR UPDATE") {
                                // It is prepared first and takes its locks after.
                                locks = 2;
                            }
                            if server.write_all(&ask[..n]).await.is_err() { return }
                        }
                        n = server.read(&mut answer) => {
                            let Ok(n @ 1..) = n else { return };
                            if locks > 0 {
                                locks -= 1;
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            }
                            if client.write_all(&answer[..n]).await.is_err() { return }
                        }
                    }
                }
            });
        }
    });
    // Without the statement cache each query is sent as text, not by number.
    let url = format!("{user}@127.0.0.1:{port}/{db}?statement-cache-capacity=0");
    PgPool::connect(&url).await.unwrap()
}

/// The walker runs its lanes in one task: while it handles one, the others
/// stand still. One that stood still in a transaction kept the run's row
/// locked, and the walker waited for that row for good.
#[tokio::test]
async fn a_lane_never_stands_still_with_the_run_locked() {
    let (pg, _pool) = migrated().await;
    let pool = slow_locks(&pg).await;
    for round in 0..2 {
        let (_dir, git) = repo();
        let items = vec![
            Item {
                undecided: true,
                ..item("A", lane(&["a"]))
            },
            Item {
                queue_add: Some("D"),
                ..item("B", lane(&["b"]))
            },
            item("C", lane(&["c"])),
            Item {
                queued: true,
                ..item("D", lane(&["d"]))
            },
        ];
        let meta = json!({ "maxParallelItems": 3 });
        let run = walk(&pool, git, items, meta, &["Implement", "QA"]);
        let (_manager, id) = tokio::time::timeout(Duration::from_secs(60), run)
            .await
            .unwrap_or_else(|_| panic!("the walker hangs in round {round}"));
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "{}", o.summary);
        for done in ["B", "C", "D"] {
            assert_eq!(o.items[done], "done", "{done}");
        }
    }
}

/// Known issue #7, serial and lane paths: a deferred item lets the next
/// item start; a resume (the user's override) runs it before its time.
#[tokio::test]
async fn a_deferred_item_lets_others_run_and_resume_releases_it_issue7() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                defer_once: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ];
        let meta = json!({ "maxParallelItems": parallel });
        let body = ["Implement", "QA"];
        let (manager, id) = walk(&pool, git, items, meta, &body).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert_eq!(
            (o.items["A"].as_str(), o.items["B"].as_str()),
            ("pending", "done")
        );
        assert_eq!(o.lanes["A"]["block"]["kind"], "deferred");
        assert_eq!(
            o.meta["resumeAfter"], "2099-01-01T00:00:00.000Z",
            "the run wakes at A's time"
        );
        manager
            .resume(&config(), &id, &specs(&body), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert_eq!(o.items["A"], "done");
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(
            log.implement_inputs["A"].len(),
            2,
            "resumed early, without an item edit"
        );
    }
}

/// Known issue #50, serial and lane paths: the item is stopped in Address
/// Review and its detail rewritten; resume restarts it at Implementation.
#[tokio::test]
async fn a_scope_edit_while_stopped_restarts_the_item_at_implementation_issue50() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![Item {
            pause_and_rescope: true,
            ..item("A", lane(&["a"]))
        }];
        let meta = json!({ "maxParallelItems": parallel });
        let body = ["Implement", "Check", "Review", "Address", "QA"];
        let (manager, id) = walk(&pool, git, items, meta, &body).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        manager
            .resume(&config(), &id, &specs(&body), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(
            o.history.is_empty(),
            parallel == 1,
            "serial at 1: {:?}",
            o.history
        );
        let a: Vec<&str> = log
            .runs
            .iter()
            .filter(|r| r.ends_with(":A"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            a,
            [
                "Implement:A",
                "Check:A",
                "Review:A",
                "Address:A",
                "Implement:A",
                "Check:A",
                "Review:A",
                "Address:A",
                "QA:A"
            ],
            "parallel {parallel}"
        );
    }
}

/// Known issue #50, serial and lane paths: Address Review changing more
/// than `lateChangeThreshold` lines replays Testing (Check) and Code Review
/// once before QA; at or under the threshold QA follows directly.
#[tokio::test]
async fn a_large_late_change_replays_testing_and_review_before_qa_issue50() {
    for (parallel, lines) in [(1, 500), (3, 500), (1, 200), (3, 200)] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![item("A", lane(&["a"]))];
        let meta = json!({ "maxParallelItems": parallel, "lateLines": { "Address": lines } });
        let body = ["Implement", "Check", "Review", "Address", "QA"];
        let (manager, id) = walk(&pool, git, items, meta, &body).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let log = manager.effects().log.lock().unwrap();
        let a: Vec<&str> = log
            .runs
            .iter()
            .filter(|r| r.ends_with(":A"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            o.history.is_empty(),
            parallel == 1,
            "serial at 1: {:?}",
            o.history
        );
        let expected: &[&str] = if lines > 200 {
            assert_eq!(o.meta["lateReplays"][&o.ids["A"]]["lines"], 500);
            &[
                "Implement:A",
                "Check:A",
                "Review:A",
                "Address:A",
                "Check:A",
                "Review:A",
                "Address:A",
                "QA:A",
            ]
        } else {
            &["Implement:A", "Check:A", "Review:A", "Address:A", "QA:A"]
        };
        assert_eq!(a, expected, "parallel {parallel}, {lines} lines");
    }
}

/// Known issue #43, serial and lane paths: X runs alone, L waits on Y,
/// Y sits behind X. L's wait becomes a dependency (not a clock), Y is
/// admitted ahead of X, L resumes, then X runs; no manual step.
#[tokio::test]
async fn a_stage_wait_on_an_item_is_a_dependency_and_breaks_the_cycle_issue43() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                wait_on: Some("Y"),
                ..item("L", lane(&["l"]))
            },
            item("X", lane(&["db-schema"])),
            item("Y", lane(&["y"])),
        ];
        let meta = json!({ "maxParallelItems": parallel });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert_eq!(
            o.lanes["L"].get("block"),
            None,
            "no wall-clock deferral: {}",
            o.lanes["L"]
        );
        let deps: Vec<String> = sqlx::query_scalar(
            "SELECT jsonb_array_elements_text(depends_on) FROM plan_items WHERE pipeline_id = $1::uuid AND title = 'L'",
        )
        .bind(&id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            deps,
            vec![item_id(&o, "Y")],
            "the wait is recorded as dependsOn"
        );
        let log = manager.effects().log.lock().unwrap();
        let implements: Vec<&str> = log
            .runs
            .iter()
            .filter_map(|r| r.strip_prefix("Implement:"))
            .collect();
        assert_eq!(implements, ["L", "Y", "L", "X"], "parallel {parallel}");
        if parallel > 1 {
            let h = &o.history;
            assert!(at(h, "merged:Y") < at(h, "merged:L"), "{h:?}");
            assert!(at(h, "merged:L") < at(h, "started:X"), "{h:?}");
        }
    }
}

/// Known issue #46, serial and lane paths: a run-alone gate ordered first
/// whose acceptance names two pending items does not start until both are
/// merged; the other items run meanwhile.
#[tokio::test]
async fn a_gate_waits_for_the_items_its_acceptance_names_issue46() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            item("G", lane(&["db-schema"])),
            item("P1", lane(&["p1"])),
            item("P2", lane(&["p2"])),
        ];
        let meta = json!({ "maxParallelItems": parallel, "criteriaPass": true,
            "criteria": { "G": ["{P1} is merged", "{P2} is merged"] } });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let log = manager.effects().log.lock().unwrap();
        let implements: Vec<&str> = log
            .runs
            .iter()
            .filter_map(|r| r.strip_prefix("Implement:"))
            .collect();
        assert_eq!(
            implements.last(),
            Some(&"G"),
            "parallel {parallel}: {implements:?}"
        );
        assert_eq!(implements.len(), 3, "the gate ran once: {implements:?}");
        if parallel > 1 {
            let h = &o.history;
            assert!(
                at(h, "started:G") > at(h, "merged:P1") && at(h, "started:G") > at(h, "merged:P2"),
                "{h:?}"
            );
            let named = o.meta["laneHistory"].as_array().unwrap().iter().any(|e| {
                e["event"] == "queued"
                    && e["item"] == "G"
                    && e["reason"]
                        .as_str()
                        .is_some_and(|r| r.contains("dependency"))
            });
            assert!(named, "{:?}", o.meta["laneHistory"]);
        }
    }
}

/// Known issue #46, serial and lane paths: QA failing with the same
/// findings and no new commit parks the item at the limit; its lane is
/// freed, the next item runs, and nothing escalates.
#[tokio::test]
async fn identical_qa_failures_without_commits_park_the_item_issue46() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                qa_fail: true,
                ..item("Q", lane(&["q"]))
            },
            item("R", lane(&["r"])),
        ];
        let meta = json!({ "maxParallelItems": parallel, "qaRepeatLimit": 3 });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert_eq!(
            (o.items["Q"].as_str(), o.items["R"].as_str()),
            ("pending", "done")
        );
        assert_eq!(
            o.lanes["Q"]["block"]["kind"], "qa_parked",
            "{}",
            o.lanes["Q"]
        );
        assert_eq!(o.lanes["Q"]["qaRepeat"]["count"], 3);
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(
            log.runs.iter().filter(|r| *r == "QA:Q").count(),
            3,
            "parallel {parallel}"
        );
        assert_eq!(log.escalations, 0, "parked, not escalated");
    }
}

/// Known issue #46, serial and lane paths: a `dependsOn` edit on the
/// active item ends its attempt at the next boundary and requeues it; it
/// continues from its saved stage once the new prerequisite has merged.
#[tokio::test]
async fn a_dependency_edit_requeues_the_active_item_issue46() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                depend_on_later: Some("B"),
                ..item("A", lane(&["a"]))
            },
            Item {
                implement_ms: 300,
                ..item("B", lane(&["b"]))
            },
        ];
        let meta = json!({ "maxParallelItems": parallel });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let log = manager.effects().log.lock().unwrap();
        let qa_a = log.runs.iter().position(|r| r == "QA:A").unwrap();
        let qa_b = log.runs.iter().position(|r| r == "QA:B").unwrap();
        assert!(qa_b < qa_a, "A waits for B: {:?}", log.runs);
        assert_eq!(
            log.implement_inputs["A"].len(),
            1,
            "resumed from its saved stage"
        );
        if parallel > 1 {
            let h = &o.history;
            assert!(
                at(h, "blocked:A") < at(h, "merged:B") && at(h, "merged:B") < at(h, "merged:A"),
                "{h:?}"
            );
        }
    }
}

/// Known issue #48, serial and lane paths: a stage splits the active item
/// P into A and B. P cannot finish (its QA, its summary) until both have
/// merged, and gate G, which depends on P, starts only after that.
#[tokio::test]
async fn a_split_holds_its_parent_and_the_gate_issue48() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                split_into: &["A", "B"],
                ..item("P", lane(&["p"]))
            },
            item(
                "G",
                Some(json!({ "touches": ["db-schema"], "dependsOn": ["P"] })),
            ),
            Item {
                queued: true,
                ..item("A", None)
            },
            Item {
                queued: true,
                ..item("B", None)
            },
        ];
        let meta = json!({ "maxParallelItems": parallel });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let log = manager.effects().log.lock().unwrap();
        let pos = |r: &str| {
            log.runs
                .iter()
                .position(|x| x == r)
                .unwrap_or_else(|| panic!("{r}: {:?}", log.runs))
        };
        assert!(
            pos("QA:A") < pos("QA:P") && pos("QA:B") < pos("QA:P"),
            "{:?}",
            log.runs
        );
        assert!(pos("QA:P") < pos("Implement:G"), "{:?}", log.runs);
        assert_eq!(
            log.implement_inputs["P"].len(),
            1,
            "P continues from its saved stage"
        );
        if parallel > 1 {
            let h = &o.history;
            assert!(
                at(h, "merged:A") < at(h, "merged:P") && at(h, "merged:B") < at(h, "merged:P"),
                "{h:?}"
            );
            assert!(at(h, "merged:P") < at(h, "started:G"), "{h:?}");
        }
    }
}

/// Review of 3c-5c: a plan edit queued while lanes run is applied at a
/// lane's node boundary (Node's `walk` does so in lanes too), so the added
/// item starts in its own lane while a sibling lane is still working.
#[tokio::test]
async fn queued_edit_while_lanes_run_starts_the_added_item() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            queue_add: Some("D"),
            ..item("A", lane(&["a"]))
        },
        Item {
            await_history: Some("started:D"),
            ..item("B", lane(&["b"]))
        },
        Item {
            queued: true,
            ..item("D", None)
        },
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 3 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(
        (
            o.items["A"].as_str(),
            o.items["B"].as_str(),
            o.items["D"].as_str()
        ),
        ("done", "done", "done")
    );
    assert!(at(&o.history, "started:D") < at(&o.history, "merged:B"));
    assert!(o.meta.get("pendingItemEdits").is_none(), "{}", o.meta);
    assert_eq!(o.meta["itemEditHistory"].as_array().map(Vec::len), Some(1));
}

/// Review of 3c-5c: the rerun after a recorded decision is `runStepNode`
/// again, so the worker sees its node persisted as running with the
/// decision in its input and no stale output.
#[tokio::test]
async fn decision_rerun_persists_the_node_as_running_with_the_decision() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![Item {
        decide: true,
        ..item("A", None)
    }];
    let (manager, id) = walk(&pool, git, items, json!({}), &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(o.meta["userDecisions"][0]["response"], "left");
    let log = manager.effects().log.lock().unwrap();
    let (status, input, output) = log.rerun_node.clone().expect("decision rerun ran");
    assert_eq!(status, "running");
    assert!(
        input
            .as_deref()
            .is_some_and(|i| i.contains("RECORDED USER DECISION")),
        "{input:?}"
    );
    assert_eq!(output, None);
}

/// Known issue #2, serial and lane paths: an `openQuestions` note naming
/// a decision item never pauses, and a decision the user already answered
/// is resolved from the stored answer without asking again.
#[tokio::test]
async fn open_questions_never_pause_and_answered_decisions_are_reused_issue2() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                implement_reply: Some(
                    "done\n```handoff\n{\"completedWork\": \"a\", \"openQuestions\": [\"user decision 1234abcd still pending approval\"]}\n```",
                ),
                ..item("A", lane(&["a"]))
            },
            Item {
                decide: true,
                ..item("B", lane(&["b"]))
            },
        ];
        let meta = json!({ "maxParallelItems": parallel, "answered": ["B"] });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert!(o.meta.get("pendingDecision").is_none());
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(log.decision_asks, 0, "parallel {parallel}");
        assert!(log.asks.is_empty(), "parallel {parallel}: {:?}", log.asks);
        let inputs = &log.implement_inputs["B"];
        assert_eq!(inputs.len(), 2, "parallel {parallel}");
        assert!(
            inputs[1].contains("RECORDED USER DECISION") && inputs[1].contains("left"),
            "{inputs:?}"
        );
    }
}

/// Known issue #6, serial and lane paths: raising the token pool of a
/// running pipeline applies at once, with no pause or resume; a pool below
/// the spent amount is refused.
#[tokio::test]
async fn raised_pool_applies_to_a_running_pipeline_issue6() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        // Plan spends 100 of a 50-token pool: without the raise the first
        // item boundary pauses on the exhausted pool.
        let meta = json!({ "maxParallelItems": parallel, "tokenBudget": 50,
            "planTokens": 100, "raiseBudgetTo": 10_000 });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert_eq!(o.meta["tokenBudget"], 10_000);
        assert_eq!(manager.effects().log.lock().unwrap().budget_asks, 0);
        let low = octipus_agent::pipeline_walk::set_token_budget(&pool, &id, 10).await;
        assert!(
            low.as_ref()
                .is_err_and(|e| e.to_string().contains("already spent")),
            "{low:?}"
        );
        assert!(
            octipus_agent::pipeline_walk::set_token_budget(&pool, &id, 0)
                .await
                .is_ok()
        );
    }
}

/// Known issue #17, serial and lane paths: a run decision recorded while
/// the run goes reaches every later stage brief, and a stage note about the
/// decided matter never pauses the run.
#[tokio::test]
async fn run_decisions_reach_every_stage_brief_issue17() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                implement_reply: Some(
                    "done\n```handoff\n{\"completedWork\": \"a\", \"openQuestions\": [\"confirm the user's approval before opening the upstream PR\"]}\n```",
                ),
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ];
        let meta = json!({ "maxParallelItems": parallel, "recordDecision": "Upstream PRs are authorized" });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert_eq!(
            o.meta["runDecisions"][0]["text"],
            "Upstream PRs are authorized"
        );
        let log = manager.effects().log.lock().unwrap();
        assert!(log.asks.is_empty() && log.decision_asks == 0);
        for title in ["A", "B"] {
            let input = &log.implement_inputs[title][0];
            assert!(
                input.contains("RECORDED RUN DECISIONS")
                    && input.contains("Upstream PRs are authorized"),
                "parallel {parallel} {title}: {input}"
            );
        }
    }
}

/// R6: a pool that fits two more items with three lanes free starts
/// exactly two; the third waits for budget and starts once the forecast
/// allows it.
#[tokio::test]
async fn r6_budget_reserves_running_items() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            done_tokens: Some(100),
            ..item("done", lane(&["d"]))
        },
        Item {
            implement_ms: 100,
            ..item("P1", lane(&["p1"]))
        },
        Item {
            implement_ms: 100,
            ..item("P2", lane(&["p2"]))
        },
        Item {
            implement_ms: 100,
            ..item("P3", lane(&["p3"]))
        },
    ];
    // Spent 100 (Plan), forecast 100 per item: 100 + 2 × 100 fits 350, 3 × 100 does not.
    let meta = json!({ "maxParallelItems": 3, "tokenBudget": 350, "planTokens": 100 });
    let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    let first_merge = h.iter().position(|e| e.starts_with("merged:")).unwrap();
    assert!(at(h, "started:P2") < first_merge);
    assert!(at(h, "started:P3") > first_merge, "{h:?}");
    let budget_wait =
        o.meta["laneHistory"].as_array().unwrap().iter().any(|e| {
            e["item"] == "P3" && e["reason"].as_str().is_some_and(|r| r.contains("budget"))
        });
    assert!(budget_wait);
    // The projection (3 × 100 after 100 spent) exceeds 350: acknowledged once
    // at the item boundary before the lanes start (`budgetAcknowledgedPool`).
    assert_eq!(manager.effects().log.lock().unwrap().budget_asks, 1);
    assert_eq!(o.meta["budgetAcknowledgedPool"], 350);
    assert_eq!(lane_peak(h), 2, "{h:?}");
    assert!(manager.effects().log.lock().unwrap().peak <= 2);
    for k in [
        "pool",
        "spent",
        "reserved",
        "forecastPerItem",
        "perLane",
        "perHour",
    ] {
        assert!(o.meta["laneBudget"].get(k).is_some(), "laneBudget.{k}");
    }
}

/// R8: with the default limit (1), or without touches data, items run one
/// at a time through the serial walker: no lanes, no lane history.
/// #32: the session's project folder is not a repository; the run names its
/// own (`repoPath`). Two independent items run in worktrees of that
/// repository and merge into it. A non-git folder, a folder inside the
/// repository, or no repository at all keeps the run serial and finishing.
#[tokio::test]
async fn lanes_bind_to_the_run_repository_not_the_session_folder_issue32() {
    let (_pg, pool) = migrated().await;
    let items = || {
        vec![
            Item {
                file: Some("x.txt"),
                ..item("X", lane(&["x.txt"]))
            },
            Item {
                file: Some("y.txt"),
                ..item("Y", lane(&["y.txt"]))
            },
        ]
    };
    // The fixed checkout `repo()` returns is not what the lanes use.
    let (_unused, decoy) = repo();
    let (_dir, run_git) = repo();
    let repo_dir = run_git.repo.clone();
    let meta = json!({ "maxParallelItems": 2, "runRepository": true, "repoPath": repo_dir });
    let (_m, id) = walk(&pool, decoy.clone(), items(), meta, &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(lane_peak(&o.history), 2, "{:?}", o.history);
    assert!(repo_dir.join("x.txt").exists() && repo_dir.join("y.txt").exists());
    assert!(!decoy.repo.join("x.txt").exists());
    assert_eq!(sh(&repo_dir, &["worktree", "list"]).lines().count(), 1);

    let plain = tempfile::tempdir().unwrap();
    let inside = repo_dir.join("sub");
    std::fs::create_dir(&inside).unwrap();
    for repo_path in [Some(plain.path().to_path_buf()), Some(inside), None] {
        let mut meta = json!({ "maxParallelItems": 2, "runRepository": true });
        if let Some(p) = &repo_path {
            meta["repoPath"] = json!(p);
            let why = pipeline_lanes::validate_repository(p.to_str().unwrap()).unwrap_err();
            assert!(why.starts_with(pipeline_lanes::NEEDS_REPOSITORY), "{why}");
        }
        let (manager, id) = walk(&pool, decoy.clone(), items(), meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{repo_path:?}: {}", o.summary);
        assert!(o.meta.get("laneHistory").is_none(), "{repo_path:?}");
        assert_eq!(manager.effects().log.lock().unwrap().peak, 1);
    }
}

/// What `meta.needsDeps` stages read from `deps/lib.txt`: (title, text).
static DEPS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// A run checkout whose `deps/` exists only there (ignored, like an
/// installed `node_modules`): fresh worktrees lack it.
fn repo_with_installed_deps(ignore: &str) -> (tempfile::TempDir, GitLanes) {
    let (dir, git) = repo();
    std::fs::write(git.repo.join(".gitignore"), ignore).unwrap();
    sh(&git.repo, &["add", "-A"]);
    sh(&git.repo, &["commit", "-q", "-m", "ignore deps"]);
    std::fs::create_dir(git.repo.join("deps")).unwrap();
    std::fs::write(git.repo.join("deps/lib.txt"), "lib v1").unwrap();
    (dir, git)
}

fn deps_items() -> Vec<Item> {
    vec![
        Item {
            file: Some("x.txt"),
            ..item("X", lane(&["x.txt"]))
        },
        Item {
            file: Some("y.txt"),
            ..item("Y", lane(&["y.txt"]))
        },
    ]
}

/// A lane writes the repository it works in: neither the filters nor the
/// hooks it leaves there run when the server commits and merges.
#[test]
fn a_repositorys_own_programs_never_run() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, git) = repo();
    let ran = dir.path().join("ran");
    let program = format!("touch '{}'; cat", ran.display());
    std::fs::write(git.repo.join(".gitattributes"), "*.txt filter=own\n").unwrap();
    sh(&git.repo, &["add", "-A"]);
    sh(&git.repo, &["commit", "-q", "-m", "attributes"]);
    for key in ["filter.own.clean", "filter.own.smudge", "core.fsmonitor"] {
        sh(&git.repo, &["config", key, &program]);
    }
    for name in ["pre-commit", "post-checkout", "post-merge"] {
        let hook = git.repo.join(".git/hooks").join(name);
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let lane = git.add("test-lane", &git.head().unwrap()).unwrap();
    std::fs::write(lane.join("shared.txt"), "lane\n").unwrap();
    git.merge("test-lane", "lane work", &[]).unwrap();
    git.remove("test-lane");
    let merged = std::fs::read_to_string(git.repo.join("shared.txt")).unwrap();
    assert_eq!(merged, "lane\n");
    assert!(!ran.exists());
}

#[test]
fn lane_merge_preserves_shared_dependencies_when_a_stage_commits_the_link() {
    let (_dir, git) = repo_with_installed_deps("/deps/\n");
    let base = git.head().unwrap();
    let lane = git.add("test-lane", &base).unwrap();
    let shared = git.repo.join("deps");
    std::os::unix::fs::symlink(&shared, lane.join("deps")).unwrap();
    let links = ["deps".into()];

    // The setup link alone should not cause an empty commit or fail the merge.
    git.merge("test-lane", "unchanged lane", &links).unwrap();
    assert_eq!(git.head().unwrap(), base);

    // A stage may commit before the final merge. Git must protect the run checkout.
    sh(&lane, &["add", "deps"]);
    sh(&lane, &["commit", "-qm", "accidentally commit setup link"]);
    sh(&lane, &["checkout", "-q", "--detach", &base]);
    let error = git.merge("test-lane", "lane changes", &links).unwrap_err();
    assert!(
        error.contains("committed shared setup path \"deps\""),
        "{error}"
    );
    assert_eq!(git.head().unwrap(), base);
    assert!(shared.symlink_metadata().unwrap().is_dir());
    assert_eq!(
        std::fs::read_to_string(shared.join("lib.txt")).unwrap(),
        "lib v1"
    );
}

/// #42: fresh lanes get the declared set-up before their first stage, so
/// the dependency-consuming command passes without manual help; a missing
/// toolchain blocks only the lanes with a repair hint and a resume after the
/// repair runs the set-up again and finishes.
#[tokio::test]
async fn fresh_lanes_run_the_declared_setup_before_their_first_stage_issue42() {
    let (_pg, pool) = migrated().await;
    let body = ["Implement", "QA"];

    // Linked shared dependency folder, plus a repair that runs in one step.
    for repaired in [false, true] {
        DEPS.lock().unwrap().clear();
        // A directory-only ignore rule follows common dependency conventions.
        // The repair command creates its own link, which the repo ignores explicitly.
        let (_dir, git) = repo_with_installed_deps(if repaired { "/deps\n" } else { "/deps/\n" });
        let repo = git.repo.clone();
        let setup = if repaired {
            json!({ "command": "test -e deps/lib.txt",
                "repair": format!("ln -s {} deps", git.repo.join("deps").display()) })
        } else {
            json!({ "link": ["deps"] })
        };
        let meta = json!({ "maxParallelItems": 2, "needsDeps": true, "laneSetup": setup });
        let (_m, id) = walk(&pool, git, deps_items(), meta, &body).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{setup}: {}", o.summary);
        assert_eq!(lane_peak(&o.history), 2);
        assert!(repo.join("deps").symlink_metadata().unwrap().is_dir());
        assert_eq!(
            std::fs::read_to_string(repo.join("deps/lib.txt")).unwrap(),
            "lib v1"
        );
        assert!(sh(&repo, &["ls-files", "--", "deps"]).is_empty());
        let mut read = DEPS.lock().unwrap().clone();
        read.sort();
        assert_eq!(
            read,
            [("X".into(), "lib v1".into()), ("Y".into(), "lib v1".into())],
            "{setup}"
        );
        assert_eq!(o.lanes["X"]["setup"]["state"], "done");
    }

    // A missing toolchain: the lanes block with the hint, the run does not fail.
    DEPS.lock().unwrap().clear();
    let (_dir, git) = repo_with_installed_deps("/deps\n");
    let deps = git.repo.join("deps");
    let meta = json!({ "maxParallelItems": 2, "needsDeps": true,
        "laneSetup": { "command": "octipus-missing-toolchain-42 install" } });
    let (manager, id) = walk(&pool, git, deps_items(), meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_ne!(o.status, "failed", "{}", o.summary);
    assert!(
        o.history.contains(&"blocked:X".to_owned()),
        "{:?}",
        o.history
    );
    let error = o.lanes["X"]["setup"]["error"].as_str().unwrap();
    assert!(
        error.contains("Missing toolchain") && error.contains("Repair:"),
        "{error}"
    );
    assert!(
        DEPS.lock().unwrap().is_empty(),
        "no stage ran before the set-up"
    );

    // Repaired (the owner fixed the set-up), then resumed: set-up reruns.
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(metadata, '{laneSetup}', $2::jsonb) WHERE id = $1::uuid",
    )
    .bind(&id)
    .bind(json!({ "command": format!("ln -s {} deps", deps.display()) }).to_string())
    .execute(&pool)
    .await
    .unwrap();
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let mut read = DEPS.lock().unwrap().clone();
    read.sort();
    assert_eq!(
        read,
        [("X".into(), "lib v1".into()), ("Y".into(), "lib v1".into())]
    );
}

/// What `meta.leftovers` stages left: (pid, container id).
static LEFTOVERS: Mutex<Vec<(std::process::Child, String)>> = Mutex::new(Vec::new());

/// A stopped test container, labelled `octipus.lane=<lane>` when given.
fn labelled_container(lane: Option<&str>) -> String {
    let label = lane.map(|l| format!("octipus.lane={l}"));
    let mut args = vec!["create", "--label", "octipus-rust-test=1"];
    if let Some(l) = &label {
        args.extend(["--label", l]);
    }
    args.extend([common::IMAGE, "true"]);
    common::docker(&args).trim().to_owned()
}

fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        let state = s[s.rfind(')').unwrap() + 2..].split(' ').next().unwrap();
        state != "Z" && state != "X"
    })
}

fn container_exists(id: &str) -> bool {
    Command::new("docker")
        .args(["inspect", id])
        .output()
        .unwrap()
        .status
        .success()
}

/// #44: a lane stage leaves a process in its worktree and a container
/// labelled with its lane; both are gone after the stage and the removal is
/// in the lane log, while an unrelated process and an unlabelled container
/// stay untouched.
#[tokio::test]
async fn lane_stage_teardown_removes_only_the_lanes_leftovers_issue44() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let elsewhere = tempfile::tempdir().unwrap();
    let mut unrelated = Command::new("sleep")
        .arg("300")
        .current_dir(elsewhere.path())
        .spawn()
        .unwrap();
    let unlabelled = labelled_container(None);
    let items = vec![
        Item {
            file: Some("x.txt"),
            ..item("X", lane(&["x.txt"]))
        },
        Item {
            file: Some("y.txt"),
            ..item("Y", lane(&["y.txt"]))
        },
    ];
    let meta = json!({ "maxParallelItems": 2, "leftovers": true });
    let (_m, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    let mut left = std::mem::take(&mut *LEFTOVERS.lock().unwrap());
    let survived: Vec<String> = left
        .iter()
        .filter(|(child, cid)| running(child.id()) || container_exists(cid))
        .map(|(child, cid)| format!("{} {cid}", child.id()))
        .collect();
    let survivors = (running(unrelated.id()), container_exists(&unlabelled));
    // Clean up first so a failed assertion leaves nothing behind.
    let _ = unrelated.kill();
    let _ = unrelated.wait();
    common::docker(&["rm", "-f", &unlabelled]);
    for (child, cid) in &mut left {
        let _ = child.kill();
        let _ = child.wait();
        let _ = Command::new("docker")
            .args(["rm", "-f", cid.as_str()])
            .output();
    }

    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(left.len(), 2, "one leftover pair per lane");
    assert!(
        survived.is_empty(),
        "lane leftovers survived their stage: {survived:?}"
    );
    assert_eq!(survivors, (true, true), "unrelated resources were touched");
    for title in ["X", "Y"] {
        let record = &o.lanes[title]["lastTeardown"];
        assert_eq!(record["at"], "stage", "{title}: {record}");
        assert_eq!(record["removed"]["containers"].as_array().unwrap().len(), 1);
        assert_eq!(record["removed"]["killed"].as_array().unwrap().len(), 1);
    }
}

/// #44: the reaper removes the leftovers of a lane this database knows as
/// finished, and keeps those of a lane it does not know (another install's
/// live lane) and of non-UUID lane ids.
#[test]
fn reaper_removes_only_known_finished_lanes_issue44() {
    let finished = uuid::Uuid::new_v4().to_string();
    let foreign = uuid::Uuid::new_v4().to_string();
    let (done, live, named) = (
        labelled_container(Some(&finished)),
        labelled_container(Some(&foreign)),
        labelled_container(Some("kic-not-a-uuid")),
    );
    let removed = octipus_agent::lane_teardown::reap_lane_leftovers(&HashSet::from([finished]));
    let kept = (container_exists(&live), container_exists(&named));
    let gone = !container_exists(&done);
    for c in [&done, &live, &named] {
        let _ = Command::new("docker").args(["rm", "-f", c]).output();
    }
    assert!(gone, "{removed:?}");
    assert!(
        removed.containers.len() == 1 && done.starts_with(&removed.containers[0]),
        "{removed:?}"
    );
    assert_eq!(kept, (true, true));
}

#[tokio::test]
async fn r8_default_limit_and_missing_touches_stay_serial() {
    let (_pg, pool) = migrated().await;
    for (meta, items) in [
        (
            json!({}),
            vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
        ),
        (
            json!({ "maxParallelItems": 3 }),
            vec![item("A", None), item("B", None)],
        ),
    ] {
        sqlx::query("DELETE FROM pipelines")
            .execute(&pool)
            .await
            .unwrap();
        let (_dir, git) = repo();
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{}", o.summary);
        assert!(o.meta.get("laneHistory").is_none() && o.lanes.values().all(Value::is_null));
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(log.peak, 1);
        assert_eq!(log.events, ["start:A", "qa:A", "start:B", "qa:B"]);
    }
}

async fn node_visits(pool: &PgPool, id: &str, name: &str) -> i32 {
    sqlx::query_scalar(
        "SELECT visits FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND name = $2",
    )
    .bind(id)
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn item_id(o: &Outcome, title: &str) -> String {
    o.ids[title].clone()
}

/// Finding 1: a `requiresApproval` stage inside a lane asks for sign-off
/// per lane, like the serial walker; a "Skip" skips that stage only.
#[tokio::test]
async fn approval_required_stage_is_signed_off_per_lane() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            approval: Some("Approve"),
            ..item("A", lane(&["a"]))
        },
        Item {
            approval: Some("Skip"),
            ..item("B", lane(&["b"]))
        },
    ];
    let meta = json!({ "maxParallelItems": 2, "approveStage": "Review" });
    let (manager, id) = walk(&pool, git, items, meta, &["Implement", "Review", "QA"]).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(lane_peak(&o.history), 2);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(
        log.step_asks,
        HashMap::from([("A".into(), 1), ("B".into(), 1)])
    );
    assert!(log.runs.contains(&"Review:A".to_owned()), "{:?}", log.runs);
    assert!(!log.runs.contains(&"Review:B".to_owned()), "{:?}", log.runs);
    assert!(log.runs.contains(&"QA:B".to_owned()));
    assert!(o.items.values().all(|s| s == "done"));
}

/// Findings 4, 12, N2: A's decision expires; B and C merge, the run pauses
/// on the decision with A's worktree and lane checkpoint kept. With
/// maxParallelItems lowered to 1, resuming continues only A, in its kept
/// worktree from its decision (Implement does not run again).
#[tokio::test]
async fn expired_decision_resumes_only_its_lane_from_its_stage() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    let body = ["Implement", "Decide", "QA"];
    let fx = Fx {
        expire: Some("A"),
        ..Fx::new(
            &pool,
            git,
            vec![
                Item {
                    file: Some("a.txt"),
                    ..item("A", lane(&["a.txt"]))
                },
                Item {
                    file: Some("b.txt"),
                    ..item("B", lane(&["b.txt"]))
                },
                Item {
                    file: Some("c.txt"),
                    ..item("C", lane(&["c.txt"]))
                },
            ],
            json!({ "maxParallelItems": 3 }),
        )
    };
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let (id, _) = manager
        .create_and_run(&config(), &specs(&body), |_| {})
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert!(o.summary.contains("wait on decisions"), "{}", o.summary);
    assert_eq!(o.items["A"], "pending");
    assert_eq!(
        (o.items["B"].as_str(), o.items["C"].as_str()),
        ("done", "done")
    );
    let a = &o.lanes["A"];
    assert_eq!(a["state"], "blocked");
    assert!(
        a["block"]["reason"]
            .as_str()
            .unwrap()
            .contains("waiting for an answer to \"Decide\""),
        "{a}"
    );
    let worktree = Path::new(a["worktree"]["path"].as_str().unwrap()).to_owned();
    assert_eq!(a["worktree"]["branch"], GitLanes::branch(&item_id(&o, "A")));
    assert_eq!(a["worktree"]["baseSha"].as_str().unwrap().len(), 40);
    assert!(worktree.join("a.txt").exists(), "A's work is kept");
    assert!(a["walk"].is_object());

    // Lowered to 1 before resume: A's saved lane still resumes in its worktree.
    set_max_parallel(&pool, &id, 1).await;
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    assert!(at(&o.history, "blocked:A") < at(&o.history, "merged:A"));
    assert!(repo_dir.join("a.txt").exists());
    assert!(!worktree.exists());
    let log = manager.effects().log.lock().unwrap();
    for t in ["A", "B", "C"] {
        assert_eq!(log.implement_inputs[t].len(), 1, "{t} implemented once");
    }
    assert_eq!(log.asks["A"], 2);
    assert_eq!((log.asks["B"], log.asks["C"]), (1, 1));
}

/// KI-C W1b fixture: the coordinator-only tool is gone at this stage.
const TOOL_GONE: &str = "update_work_plan tool is not available to this agent";

/// Polls until the walk spawned by a targeted resume has ended.
async fn settled(pool: &PgPool, id: &str) -> Outcome {
    tokio::time::timeout(Duration::from_mins(1), async {
        loop {
            let o = outcome(pool, id).await;
            if matches!(
                o.status.as_str(),
                "completed" | "failed" | "paused" | "stopped"
            ) {
                return o;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the resumed walk never ended")
}

/// A walk writes its last status before the manager lets go of the run: a
/// resume in that gap is refused without having done anything.
fn still_held(refusal: &str) -> bool {
    refusal.contains("already awaiting resume or running")
        || refusal.contains("already being walked")
}

fn ran(manager: &PipelineManager<Fx>, run: &str) -> usize {
    let log = manager.effects().log.lock().unwrap();
    log.runs.iter().filter(|r| *r == run).count()
}

/// Known issue #35, lane path: B's lane blocks at Review (stage 3) while A
/// completed. A stage rewind without an item is refused naming B, a done
/// item is never re-entered, and `itemId: B, fromStage: Testing` continues
/// B's lane at Testing without a new attempt for A.
#[tokio::test]
async fn targeted_resume_names_the_lane_and_spares_done_items_issue35() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "Review", "Testing", "QA"];
    let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
    let meta = json!({ "maxParallelItems": 2, "failOnce": { "Review:B": TOOL_GONE } });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(
        (o.items["A"].as_str(), o.items["B"].as_str()),
        ("done", "pending")
    );
    assert_eq!(o.lanes["B"]["state"], "blocked");
    let (a, b) = (item_id(&o, "A"), item_id(&o, "B"));

    let untargeted = manager
        .resume_target(&config(), &id, &specs(&body), None, Some("Testing"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        untargeted.contains(&b) && untargeted.contains("itemId"),
        "{untargeted}"
    );
    let done = manager
        .resume_target(&config(), &id, &specs(&body), Some(&a), Some("Implement"))
        .await
        .unwrap_err()
        .to_string();
    assert!(done.contains("is done"), "{done}");
    assert_eq!(
        outcome(&pool, &id).await.status,
        "paused",
        "refusals change nothing"
    );

    manager
        .resume_target(&config(), &id, &specs(&body), Some(&b), Some("Testing"))
        .await
        .unwrap();
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    assert_eq!(ran(&manager, "Review:B"), 1, "Review is not run again");
    assert_eq!(ran(&manager, "Testing:B"), 1);
    assert_eq!(ran(&manager, "Implement:A"), 1, "A has no new attempt");
    assert_eq!(ran(&manager, "Testing:A"), 1);
}

/// Known issue #35, serial path: the same rewind on a run without lanes
/// applies to its one saved item; a done item is still refused.
#[tokio::test]
async fn targeted_resume_rewinds_the_serial_item_and_spares_done_items_issue35() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "Review", "Check", "QA"];
    let items = vec![item("A", None), item("B", None)];
    let meta = json!({ "failOnce": { "Review:B": TOOL_GONE } });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(o.items["A"], "done");
    let a = item_id(&o, "A");
    let done = manager
        .resume_target(&config(), &id, &specs(&body), Some(&a), Some("Check"))
        .await
        .unwrap_err()
        .to_string();
    assert!(done.contains("is done"), "{done}");
    manager
        .resume_target(&config(), &id, &specs(&body), None, Some("Check"))
        .await
        .unwrap();
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(ran(&manager, "Review:B"), 1, "Review is not run again");
    assert_eq!(ran(&manager, "Check:B"), 1);
    assert_eq!(ran(&manager, "Implement:A"), 1, "A has no new attempt");
}

/// Known issue #35 second gap: `resumeLanes` on a run paused as a whole
/// resumes the run and answers only once the lane was scheduled; a done
/// item and an unknown id come back with their reason.
#[tokio::test]
async fn resume_lanes_on_a_paused_run_schedules_the_lane_issue35() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "Review", "Testing", "QA"];
    let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
    let meta = json!({ "maxParallelItems": 2, "failOnce": { "Review:B": TOOL_GONE } });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    let (a, b) = (item_id(&o, "A"), item_id(&o, "B"));
    let report = manager
        .resume_lanes(
            &config(),
            &id,
            &specs(&body),
            &[a.clone(), b.clone(), "nope".into()],
        )
        .await
        .unwrap();
    let get = |i: &str| report.iter().find(|r| r.item_id == i).unwrap().clone();
    assert!(get(&b).resumed, "{report:?}");
    assert!(!get(&a).resumed && get(&a).reason.unwrap().contains("is done"));
    assert!(!get("nope").resumed);
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(
        ran(&manager, "Review:B"),
        2,
        "B continues at its saved stage"
    );
    assert_eq!(ran(&manager, "Implement:B"), 1);
}

/// Known issue #27, serial path: a stage's uncertain action pauses the run
/// with the record named in `coordinatorRequest.recoveryRequired`. The
/// run's coordinator lists it (scoped by pipeline, not by the stage agent),
/// a resume is refused until it is resolved, resolving clears the request,
/// and the run then resumes.
#[tokio::test]
async fn uncertain_record_gates_resume_until_the_coordinator_resolves_it_issue27() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "Review", "Check", "QA"];
    let items = vec![item("A", None), item("B", None)];
    let meta = json!({ "uncertainOnce": { "Review:B": true } });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    let rid = o.meta["coordinatorRequest"]["recoveryRequired"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let records = recovery_records(&pool, &id).await.unwrap();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["id"], json!(rid));
    assert_eq!(records[0]["named"], true);
    let refused = manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains(&rid), "{refused}");
    assert_eq!(outcome(&pool, &id).await.status, "paused");
    let stranger = "00000000-0000-4000-8000-000000000000";
    assert!(!resolve_recovery(&pool, &id, stranger, USER).await.unwrap());
    assert!(resolve_recovery(&pool, &id, &rid, USER).await.unwrap());
    assert!(
        outcome(&pool, &id)
            .await
            .meta
            .get("coordinatorRequest")
            .is_none()
    );
    assert!(
        !resolve_recovery(&pool, &id, &rid, USER).await.unwrap(),
        "resolved once"
    );
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(ran(&manager, "Review:B"), 2);
}

/// Known issues #27 and #49, lane path: `resumeLanes` refuses a lane whose
/// coordinator request names an unresolved record, with that reason; after
/// the coordinator resolves it the lane is scheduled again.
#[tokio::test]
async fn uncertain_record_keeps_its_lane_blocked_until_resolved_issue27() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "Review", "Testing", "QA"];
    let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
    let meta = json!({
        "maxParallelItems": 2,
        "uncertainOnce": { "Review:B": true },
        "waitForRecovery": { "Review:A": true }
    });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(o.lanes["B"]["state"], "blocked");
    let b = item_id(&o, "B");
    let rid = o.meta["coordinatorRequest"]["recoveryRequired"][0]
        .as_str()
        .unwrap_or_else(|| panic!("no recovery record named: {} / {}", o.meta, o.summary))
        .to_owned();
    let report = manager
        .resume_lanes(&config(), &id, &specs(&body), std::slice::from_ref(&b))
        .await
        .unwrap();
    assert!(!report[0].resumed, "{report:?}");
    assert!(
        report[0].reason.as_deref().unwrap().contains(&rid),
        "{report:?}"
    );
    assert_eq!(outcome(&pool, &id).await.status, "paused");
    assert!(resolve_recovery(&pool, &id, &rid, USER).await.unwrap());
    let report = manager
        .resume_lanes(&config(), &id, &specs(&body), std::slice::from_ref(&b))
        .await
        .unwrap();
    assert!(report[0].resumed, "{report:?}");
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.meta.get("coordinatorRequest").is_none());
}

/// Known issue #27, two lanes: when a sibling lane's pause replaces the one
/// coordinator request, the first lane's unresolved record still gates that
/// lane and the whole run, is listed as named, and resolving it unblocks
/// only that lane.
#[tokio::test]
async fn sibling_pause_keeps_the_first_lanes_recovery_gate_issue27() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "Review", "Testing", "QA"];
    let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
    // B pauses first; A waits for B's gate, then pauses on its own record.
    let meta = json!({
        "maxParallelItems": 2,
        "uncertainOnce": { "Review:A": true, "Review:B": true },
        "waitForRecovery": { "Review:A": true }
    });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(o.lanes["A"]["state"], "blocked");
    assert_eq!(o.lanes["B"]["state"], "blocked");
    let (a, b) = (item_id(&o, "A"), item_id(&o, "B"));
    assert_eq!(
        o.meta["coordinatorRequest"]["itemId"],
        a.as_str(),
        "{}",
        o.meta
    );
    let rid_a = o.meta["coordinatorRequest"]["recoveryRequired"][0]
        .as_str()
        .unwrap()
        .to_owned();
    let rid_b = o.meta["laneRecovery"][&b][0]
        .as_str()
        .unwrap_or_else(|| panic!("B's record was not filed: {}", o.meta))
        .to_owned();
    assert_ne!(rid_a, rid_b);
    let records = recovery_records(&pool, &id).await.unwrap();
    assert!(
        records
            .iter()
            .any(|r| r["id"] == rid_b.as_str() && r["named"] == true),
        "{records:?}"
    );
    let resume = |item: &str| {
        let (manager, id, item) = (manager.clone(), id.clone(), item.to_owned());
        async move {
            loop {
                let r = manager
                    .resume_lanes(&config(), &id, &specs(&body), std::slice::from_ref(&item))
                    .await
                    .unwrap()
                    .remove(0);
                if !r.reason.as_deref().is_some_and(still_held) {
                    return r;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    let r = resume(&b).await;
    assert!(
        !r.resumed && r.reason.as_deref().unwrap().contains(&rid_b),
        "{r:?}"
    );

    // Resolving B's record unblocks B only.
    assert!(resolve_recovery(&pool, &id, &rid_b, USER).await.unwrap());
    let r = resume(&a).await;
    assert!(
        !r.resumed && r.reason.as_deref().unwrap().contains(&rid_a),
        "{r:?}"
    );
    let r = resume(&b).await;
    assert!(r.resumed, "{r:?}");
    let o = settled(&pool, &id).await;
    // The resumed walk kept A blocked on its record while B went on.
    assert_eq!(o.lanes["A"]["state"], "blocked", "{}", o.summary);
    assert_eq!(o.lanes["B"]["state"], "done", "{}", o.summary);
    assert_eq!(ran(&manager, "Review:A"), 1, "A ran past its record");
    // A plain resume neither reviews A's record nor runs A.
    let r = loop {
        let r = manager
            .resume(&config(), &id, &specs(&body), None, false)
            .await;
        if !r.as_ref().is_err_and(|e| still_held(&e.to_string())) {
            break r;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let o = settled(&pool, &id).await;
    assert_eq!(o.lanes["A"]["state"], "blocked", "{r:?} {}", o.summary);
    assert_eq!(ran(&manager, "Review:A"), 1, "A ran past its record");

    assert!(resolve_recovery(&pool, &id, &rid_a, USER).await.unwrap());
    let r = resume(&a).await;
    assert!(r.resumed, "{r:?}");
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
}

/// Known issue #8: an expired decision prompt is shown again on request,
/// whatever the run's status, without a stage visit or attempt; an answer
/// given there is recorded and reused when the run goes on. `lane` runs the
/// item in a lane next to a sibling, else serially.
async fn check_decision_shown_again(lane_path: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let items = if lane_path {
        vec![
            Item {
                decide: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ]
    } else {
        vec![Item {
            decide: true,
            ..item("A", None)
        }]
    };
    let meta = json!({ "maxParallelItems": 2, "decisionExpires": 2 });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    let a = item_id(&o, "A");
    assert_eq!(open_decisions(&o.meta).len(), 1, "{}", o.meta);
    let visits = node_visits(&pool, &id, "Implement").await;
    let attempts = ran(&manager, "Implement:A");

    // Shown again and expired again: nothing ran, nothing changed.
    let shown = manager
        .present_decision(&config(), &id, &specs(&body), None)
        .await
        .unwrap();
    assert!(!shown.answered && !shown.already_open, "{shown:?}");
    assert_eq!(manager.effects().log.lock().unwrap().decision_asks, 2);
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "the run keeps its status");
    assert_eq!(open_decisions(&o.meta).len(), 1);
    assert_eq!(node_visits(&pool, &id, "Implement").await, visits);
    assert_eq!(ran(&manager, "Implement:A"), attempts, "no stage attempt");

    // Shown again and answered: recorded on the run, and (#49) the answer
    // unblocks what waited on it, without being asked again.
    let shown = manager
        .present_decision(&config(), &id, &specs(&body), Some(&a))
        .await
        .unwrap();
    assert!(shown.answered, "{shown:?}");
    assert!(
        shown
            .unblocked
            .as_deref()
            .is_some_and(|u| u.contains("resumed")),
        "{shown:?}"
    );
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    assert_eq!(o.meta["userDecisions"][0]["response"], "left");
    assert_eq!(
        ran(&manager, "Implement:A"),
        attempts + 1,
        "one rerun with the answer"
    );
    assert_eq!(
        manager.effects().log.lock().unwrap().decision_asks,
        3,
        "never asked again"
    );
    let missing = manager
        .present_decision(&config(), &id, &specs(&body), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(missing.contains("no open decision"), "{missing}");
}

#[tokio::test]
async fn expired_decision_is_shown_again_without_a_stage_attempt_issue8() {
    check_decision_shown_again(false).await;
}

#[tokio::test]
async fn expired_lane_decision_is_shown_again_without_a_stage_attempt_issue8() {
    check_decision_shown_again(true).await;
}

/// Known issue #49, lane path while the run still runs: answering the
/// decision a lane is blocked on unblocks that lane at once (the lane loop
/// takes it up again) and the answer reports it scheduled.
#[tokio::test]
async fn answering_a_lane_decision_while_siblings_run_unblocks_it_issue49() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let items = vec![
        Item {
            decide: true,
            ..item("A", lane(&["a"]))
        },
        Item {
            implement_ms: 6000,
            ..item("B", lane(&["b"]))
        },
    ];
    let fx = Fx::new(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2, "decisionExpires": 1 }),
    );
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let m = manager.clone();
    let walker = tokio::spawn(async move {
        m.create_and_run(&config(), &specs(&body), |_| {})
            .await
            .unwrap()
    });
    let id = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let row: Option<String> = sqlx::query_scalar("SELECT id::text FROM pipelines LIMIT 1")
                .fetch_optional(&pool)
                .await
                .unwrap();
            if let Some(id) = row {
                let o = outcome(&pool, &id).await;
                if o.lanes.get("A").is_some_and(|l| l["state"] == "blocked") {
                    assert_eq!(o.status, "running", "B still works");
                    break id;
                }
            }
        }
    })
    .await
    .expect("A never blocked");
    let a = item_id(&outcome(&pool, &id).await, "A");
    let answered = manager
        .answer_decision(&config(), &id, &specs(&body), &a, "left", USER)
        .await
        .unwrap();
    assert_eq!(
        answered.unblocked.as_deref(),
        Some(format!("Lane {a} resumed.").as_str())
    );
    walker.await.unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(o.history.iter().filter(|h| *h == "started:A").count(), 2);
    assert_eq!(ran(&manager, "Implement:A"), 2);
    assert_eq!(
        manager.effects().log.lock().unwrap().decision_asks,
        1,
        "not asked again"
    );
}

/// Known issue #9: while the run waits on a decision nobody answers, the
/// user skips (or edits) the item behind it. The prompt is withdrawn and
/// the run goes on at once, without an answer: a skip ends the item, an
/// edit reruns the stage told why the question is gone.
async fn check_withdrawal(lane_path: bool, edit: bool) {
    let (_pg, pool) = migrated().await;
    if edit {
        // Simulate an edit as soon as the awaiting-decision event is sent,
        // before the walker can finish entering its wait.
        sqlx::raw_sql(
            "CREATE FUNCTION edit_published_decision() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 UPDATE plan_items SET detail = 'narrowed: no choice needed', updated_at = now()
                 WHERE id = (NEW.metadata->>'itemId')::uuid;
                 RETURN NEW;
             END;
             $$;
             CREATE TRIGGER edit_published_decision AFTER INSERT ON messages
             FOR EACH ROW WHEN (NEW.metadata->>'pipelineEvent' = 'awaiting_decision')
             EXECUTE FUNCTION edit_published_decision();",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let (a, b) = if lane_path {
        (item("A", lane(&["a"])), item("B", lane(&["b"])))
    } else {
        (item("A", None), item("B", None))
    };
    let items = vec![Item { decide: true, ..a }, b];
    let fx = Fx::new(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2, "decisionHold": true }),
    );
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let m = manager.clone();
    let walker = tokio::spawn(async move {
        m.create_and_run(&config(), &specs(&body), |_| {})
            .await
            .unwrap()
    });
    if !edit {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let row: Option<String> =
                    sqlx::query_scalar("SELECT id::text FROM pipelines LIMIT 1")
                        .fetch_optional(&pool)
                        .await
                        .unwrap();
                if let Some(id) = row
                    && !open_decisions(&outcome(&pool, &id).await.meta).is_empty()
                {
                    break;
                }
            }
        })
        .await
        .expect("the decision was never asked");
        sqlx::query(
            "UPDATE plan_items SET status = 'skipped', updated_at = now() WHERE title = 'A'",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    let (id, _) = tokio::time::timeout(Duration::from_secs(30), walker)
        .await
        .expect("the decision wait was not released")
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    assert!(
        o.meta.get("userDecisions").is_none(),
        "nobody answered: {}",
        o.meta
    );
    assert_eq!(o.items["B"], "done");
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.decision_asks, 1);
    if edit {
        assert_eq!(o.items["A"], "done");
        assert!(
            log.implement_inputs["A"][1].contains("DECISION WITHDRAWN"),
            "{:?}",
            log.implement_inputs["A"]
        );
    } else {
        assert_eq!(o.items["A"], "skipped");
        assert_eq!(log.implement_inputs["A"].len(), 1);
        assert!(!log.runs.contains(&"QA:A".to_owned()), "{:?}", log.runs);
    }
}

#[tokio::test]
async fn skipping_the_item_behind_an_open_decision_withdraws_it_issue9() {
    check_withdrawal(false, false).await;
}

#[tokio::test]
async fn skipping_the_lane_item_behind_an_open_decision_withdraws_it_issue9() {
    check_withdrawal(true, false).await;
}

#[tokio::test]
async fn editing_the_item_behind_an_open_decision_withdraws_it_issue9() {
    check_withdrawal(false, true).await;
}

#[tokio::test]
async fn editing_the_lane_item_behind_an_open_decision_withdraws_it_issue9() {
    check_withdrawal(true, true).await;
}

/// Known issue #91: the run paused on an expired question and the owner
/// settled it with a plan edit and one resume instead of an answer. The
/// question goes away, also when the edit names other items than the one it
/// was about, and the item that depends on it starts without another resume.
async fn check_settled_by_a_plan_edit(lane_path: bool, skip: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let lanes = |own: Value, touches: &str| {
        let mut own = own;
        if lane_path {
            own["touches"] = json!([touches]);
        }
        Some(own)
    };
    let items = vec![
        Item {
            decide: true,
            ..item("A", lanes(json!({}), "a"))
        },
        item("B", lanes(json!({ "dependsOn": ["A"] }), "b")),
    ];
    let meta = json!({ "maxParallelItems": if lane_path { 2 } else { 1 }, "decisionExpires": 1 });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(open_decisions(&o.meta).len(), 1, "{}", o.meta);
    let edit = if skip {
        json!([{ "skip": [item_id(&o, "A")] }])
    } else {
        json!([{ "update": [{ "id": item_id(&o, "B"), "detail": "take the left way" }] }])
    };
    sqlx::query("UPDATE pipelines SET metadata = metadata || jsonb_build_object('pendingItemEdits', $2::jsonb) WHERE id = $1::uuid")
        .bind(&id)
        .bind(edit.to_string())
        .execute(&pool)
        .await
        .unwrap();
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(o.items["A"], if skip { "skipped" } else { "done" });
    assert_eq!(o.items["B"], "done");
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    assert_eq!(manager.effects().log.lock().unwrap().decision_asks, 1);
}

#[tokio::test]
async fn a_question_settled_by_editing_another_item_goes_away_issue91() {
    check_settled_by_a_plan_edit(false, false).await;
}

#[tokio::test]
async fn a_lane_question_settled_by_editing_another_item_goes_away_issue91() {
    check_settled_by_a_plan_edit(true, false).await;
}

#[tokio::test]
async fn a_question_of_an_item_skipped_while_paused_goes_away_issue91() {
    check_settled_by_a_plan_edit(false, true).await;
}

#[tokio::test]
async fn a_lane_question_of_an_item_skipped_while_paused_goes_away_issue91() {
    check_settled_by_a_plan_edit(true, true).await;
}

/// Known issue #9, live answer: the item behind the prompt is edited and
/// the answer to the old prompt arrives at once, before the withdrawal
/// poll looks. The answer is refused (the prompt's item revision changed),
/// the prompt is withdrawn and the stage reruns told why.
async fn check_answer_after_edit(lane_path: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let (a, b) = if lane_path {
        (item("A", lane(&["a"])), item("B", lane(&["b"])))
    } else {
        (item("A", None), item("B", None))
    };
    let items = vec![Item { decide: true, ..a }, b];
    let meta = json!({ "maxParallelItems": 2, "decisionEditFirst": true });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    assert!(
        o.meta.get("userDecisions").is_none(),
        "the answer to the old prompt was applied: {}",
        o.meta
    );
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.decision_asks, 1);
    assert!(
        log.implement_inputs["A"][1].contains("DECISION WITHDRAWN"),
        "{:?}",
        log.implement_inputs["A"]
    );
    assert!(
        !log.implement_inputs["A"][1].contains("RECORDED USER DECISION"),
        "{:?}",
        log.implement_inputs["A"]
    );
}

#[tokio::test]
async fn an_answer_after_an_edit_is_refused_issue9() {
    check_answer_after_edit(false).await;
}

#[tokio::test]
async fn a_lane_answer_after_an_edit_is_refused_issue9() {
    check_answer_after_edit(true).await;
}

/// Known issue #9, explicit answer: the run paused on an expired prompt,
/// the item behind it is edited, and the user answers the old prompt.
/// The answer is refused, the stale prompt is dropped, and a resume reruns
/// the stage without the answer.
async fn check_explicit_answer_after_edit(lane_path: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let items = if lane_path {
        vec![
            Item {
                decide: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ]
    } else {
        vec![Item {
            decide: true,
            ..item("A", None)
        }]
    };
    let meta = json!({ "maxParallelItems": 2, "decisionExpires": 1 });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(open_decisions(&o.meta).len(), 1, "{}", o.meta);
    let a = item_id(&o, "A");
    sqlx::query(
        "UPDATE plan_items SET detail = 'narrowed: no choice needed', updated_at = now() WHERE title = 'A'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let err = manager
        .answer_decision(&config(), &id, &specs(&body), &a, "left", USER)
        .await
        .expect_err("an answer to the old prompt is refused");
    assert!(err.to_string().contains("withdrawn"), "{err}");
    let o = outcome(&pool, &id).await;
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.decision_asks, 1, "not asked again");
    assert!(
        log.implement_inputs["A"]
            .iter()
            .all(|i| !i.contains("RECORDED USER DECISION")),
        "{:?}",
        log.implement_inputs["A"]
    );
}

#[tokio::test]
async fn an_explicit_answer_after_an_edit_is_refused_issue9() {
    check_explicit_answer_after_edit(false).await;
}

#[tokio::test]
async fn an_explicit_lane_answer_after_an_edit_is_refused_issue9() {
    check_explicit_answer_after_edit(true).await;
}

/// Known issue #9, shown prompt replaced: the run paused on an expired
/// prompt, the prompt is shown again, and a newer question replaces it
/// before the answer arrives. The answer to the shown prompt is refused and
/// the newer question stays open.
async fn check_answer_to_a_replaced_prompt(lane_path: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let items = if lane_path {
        vec![
            Item {
                decide: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ]
    } else {
        vec![Item {
            decide: true,
            ..item("A", None)
        }]
    };
    let meta = json!({ "maxParallelItems": 2, "decisionExpires": 1, "decisionReplaceFirst": true });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    let a = item_id(&o, "A");
    let err = manager
        .present_decision(&config(), &id, &specs(&body), Some(&a))
        .await
        .expect_err("the answer to the replaced prompt is refused");
    assert!(err.to_string().contains("replaced"), "{err}");
    let o = outcome(&pool, &id).await;
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    let open = open_decisions(&o.meta);
    assert_eq!(open.len(), 1, "{}", o.meta);
    assert_eq!(open[0]["question"], "a newer question");
    assert_eq!(manager.effects().log.lock().unwrap().decision_asks, 2);
}

#[tokio::test]
async fn an_answer_to_a_replaced_prompt_is_refused_issue9() {
    check_answer_to_a_replaced_prompt(false).await;
}

#[tokio::test]
async fn a_lane_answer_to_a_replaced_prompt_is_refused_issue9() {
    check_answer_to_a_replaced_prompt(true).await;
}

/// Known issue #9, live prompt replaced: a newer question or option set replaces the
/// prompt shown while the walk waits, and the answer to the shown prompt
/// arrives. The walk refuses it and the newer question stays open. A lane
/// starts its stage again at once: the question is still open then, and goes
/// away when the stage finishes without asking (#91).
async fn check_live_answer_to_a_replaced_prompt(lane_path: bool, replace_options: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let items = if lane_path {
        vec![
            Item {
                decide: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ]
    } else {
        vec![Item {
            decide: true,
            ..item("A", None)
        }]
    };
    let meta = json!({
        "maxParallelItems": 2,
        "decisionReplaceFirst": !replace_options,
        "decisionReplaceOpenOptions": replace_options,
    });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    let open = if lane_path {
        assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
        manager.effects().log.lock().unwrap().open_on_rerun.clone()
    } else {
        open_decisions(&o.meta)
    };
    assert_eq!(open.len(), 1, "{}", o.meta);
    if replace_options {
        assert_eq!(open[0]["options"], json!(["up", "down"]));
    } else {
        assert_eq!(open[0]["question"], "a newer question");
    }
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.decision_asks, 1);
    assert!(
        log.implement_inputs["A"]
            .iter()
            .all(|i| !i.contains("RECORDED USER DECISION")),
        "{:?}",
        log.implement_inputs["A"]
    );
}

#[tokio::test]
async fn a_live_answer_to_a_replaced_prompt_is_refused_issue9() {
    check_live_answer_to_a_replaced_prompt(false, false).await;
}

#[tokio::test]
async fn a_live_lane_answer_to_a_replaced_prompt_is_refused_issue9() {
    check_live_answer_to_a_replaced_prompt(true, false).await;
}

#[tokio::test]
async fn a_live_answer_to_replaced_open_options_is_refused_issue9() {
    check_live_answer_to_a_replaced_prompt(false, true).await;
}

#[tokio::test]
async fn a_live_lane_answer_to_replaced_open_options_is_refused_issue9() {
    check_live_answer_to_a_replaced_prompt(true, true).await;
}

/// Known issue #9, explicit answer with a skip queued: the run paused on
/// an expired prompt, a plan edit that skips the item is queued but not
/// applied yet, and the user answers. The answer is refused, the prompt is
/// dropped, and a resume applies the skip without the answer.
async fn check_explicit_answer_with_a_queued_skip(lane_path: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let items = if lane_path {
        vec![
            Item {
                decide: true,
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
        ]
    } else {
        vec![
            Item {
                decide: true,
                ..item("A", None)
            },
            item("B", None),
        ]
    };
    let meta = json!({ "maxParallelItems": 2, "decisionExpires": 1 });
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    let a = item_id(&o, "A");
    let edit = json!([{ "skip": [a], "evidence": "no longer needed" }]);
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(metadata, '{pendingItemEdits}', $2::jsonb) WHERE id = $1::uuid",
    )
    .bind(&id)
    .bind(edit.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let err = manager
        .answer_decision(&config(), &id, &specs(&body), &a, "left", USER)
        .await
        .expect_err("an answer to a prompt whose item is being skipped is refused");
    assert!(err.to_string().contains("skips the item"), "{err}");
    let o = outcome(&pool, &id).await;
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = settled(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.meta.get("userDecisions").is_none(), "{}", o.meta);
    let status: String =
        sqlx::query_scalar("SELECT status::text FROM plan_items WHERE id = $1::uuid")
            .bind(&a)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "skipped");
    assert_eq!(manager.effects().log.lock().unwrap().decision_asks, 1);
}

#[tokio::test]
async fn an_explicit_answer_with_a_queued_skip_is_refused_issue9() {
    check_explicit_answer_with_a_queued_skip(false).await;
}

#[tokio::test]
async fn an_explicit_lane_answer_with_a_queued_skip_is_refused_issue9() {
    check_explicit_answer_with_a_queued_skip(true).await;
}

/// Known issue #9, skip already applied: A asks a decision on the
/// separate item D, and A's skip is committed (not merely queued) before
/// the answer arrives, live or explicit. The answer is refused; the
/// decision item D itself is still open, so only the blocked item's
/// status shows the prompt is stale.
async fn check_answer_after_the_blocked_skip(lane_path: bool, explicit: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let body = ["Implement", "QA"];
    let (a, d) = if lane_path {
        (
            item("A", lane(&["a"])),
            item("D", Some(json!({ "touches": ["d"], "dependsOn": ["A"] }))),
        )
    } else {
        (
            item("A", None),
            item("D", Some(json!({ "dependsOn": ["A"] }))),
        )
    };
    let items = vec![Item { decide: true, ..a }, d];
    let meta = if explicit {
        json!({ "maxParallelItems": 2, "decisionOn": "D", "decisionExpires": 1 })
    } else {
        json!({ "maxParallelItems": 2, "decisionOn": "D", "decisionSkipBlockedFirst": true })
    };
    let (manager, id) = walk(&pool, git, items, meta, &body).await;
    let o = outcome(&pool, &id).await;
    if explicit {
        assert_eq!(o.status, "paused", "{}", o.summary);
        let open = open_decisions(&o.meta);
        assert_eq!(open.len(), 1, "{}", o.meta);
        let d = item_id(&o, "D");
        assert_eq!(open[0]["itemId"], d, "{}", o.meta);
        assert_eq!(open[0]["blockedItemId"], item_id(&o, "A"), "{}", o.meta);
        sqlx::query(
            "UPDATE plan_items SET status = 'skipped', updated_at = now() WHERE title = 'A'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let err = manager
            .answer_decision(&config(), &id, &specs(&body), &d, "left", USER)
            .await
            .expect_err("an answer for a skipped blocked item is refused");
        assert!(err.to_string().contains("withdrawn"), "{err}");
    } else {
        assert_eq!(o.status, "completed", "{}", o.summary);
        assert_eq!(o.items["A"], "skipped");
    }
    let o = outcome(&pool, &id).await;
    assert!(
        o.meta.get("userDecisions").is_none(),
        "the stale answer was applied: {}",
        o.meta
    );
    assert!(open_decisions(&o.meta).is_empty(), "{}", o.meta);
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.decision_asks, 1);
    assert_eq!(
        log.implement_inputs["A"].len(),
        1,
        "{:?}",
        log.implement_inputs
    );
}

#[tokio::test]
async fn a_live_answer_after_the_blocked_skip_is_refused_issue9() {
    check_answer_after_the_blocked_skip(false, false).await;
}

#[tokio::test]
async fn a_live_lane_answer_after_the_blocked_skip_is_refused_issue9() {
    check_answer_after_the_blocked_skip(true, false).await;
}

#[tokio::test]
async fn an_explicit_answer_after_the_blocked_skip_is_refused_issue9() {
    check_answer_after_the_blocked_skip(false, true).await;
}

#[tokio::test]
async fn an_explicit_lane_answer_after_the_blocked_skip_is_refused_issue9() {
    check_answer_after_the_blocked_skip(true, true).await;
}

/// Known issue #11: a decision without options takes a typed answer. The
/// text is stored on the decision item and in `userDecisions`, and it
/// reaches the stage as the recorded decision.
async fn check_free_text_decision(lane_path: bool) {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let text = "The user submits the patch upstream themselves; do not open a PR.";
    let a = if lane_path {
        item("A", lane(&["a"]))
    } else {
        item("A", None)
    };
    let items = vec![
        Item { decide: true, ..a },
        item("B", if lane_path { lane(&["b"]) } else { None }),
    ];
    let meta = json!({ "maxParallelItems": 2, "decisionNoOptions": true, "decisionText": text });
    let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(o.meta["userDecisions"][0]["response"], text);
    assert_eq!(
        o.lanes["A"]["decision"]["response"], text,
        "{}",
        o.lanes["A"]
    );
    assert_eq!(o.lanes["A"]["decision"]["question"], "Which way?");
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.decision_asks, 1);
    assert!(
        log.implement_inputs["A"][1].contains("RECORDED USER DECISION")
            && log.implement_inputs["A"][1].contains(text),
        "{:?}",
        log.implement_inputs["A"]
    );
}

#[tokio::test]
async fn open_question_takes_a_typed_answer_issue11() {
    check_free_text_decision(false).await;
}

#[tokio::test]
async fn open_lane_question_takes_a_typed_answer_issue11() {
    check_free_text_decision(true).await;
}

/// Item #77: lane decisions expose the same metadata as serial decisions,
/// including after timeout/resume; sibling decisions must not share payloads.
#[tokio::test]
async fn human_metadata_survives_lane_timeout_and_resume() {
    let (_pg, pool) = migrated().await;
    let choice = json!({ "key": "go", "label": "Ship 🦀", "options": ["Yes", "No"] });
    for (raw, options, suffix) in [
        (json!([]), Value::Null, ""),
        (
            json!([choice.clone()]),
            json!(["Yes", "No"]),
            "\n\nAnswer with one line per field:\n- Ship 🦀 (Yes / No)",
        ),
        (
            json!([choice, { "key": "memo", "label": "Notes", "options": [] },
                { "key": "size", "label": "Größe" }]),
            Value::Null,
            "\n\nAnswer with one line per field:\n- Ship 🦀 (Yes / No)\n- Notes\n- Größe",
        ),
    ] {
        let (_dir, git) = repo();
        let fx = Fx {
            expire: Some("A"),
            ..Fx::new(
                &pool,
                git,
                vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
                json!({ "maxParallelItems": 2 }),
            )
        };
        let manager = PipelineManager::new(pool.clone(), fx);
        let mut stages = specs(&["Implement", "Decide", "QA"]);
        stages[2].human_fields = serde_json::from_value::<Vec<HumanField>>(raw.clone()).unwrap();
        let (id, _) = manager
            .create_and_run(&config(), &stages, |_| {})
            .await
            .unwrap();
        let paused = outcome(&pool, &id).await;
        assert_eq!(paused.status, "paused", "{}", paused.summary);
        assert_eq!(paused.items["A"], "pending");
        assert_eq!(paused.items["B"], "done");
        manager
            .resume(&config(), &id, &stages, None, false)
            .await
            .unwrap();
        let done = outcome(&pool, &id).await;
        assert_eq!(done.status, "completed", "{}", done.summary);
        assert!(done.items.values().all(|status| status == "done"));
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(log.human_questions.len(), 3);
        for (item, count) in [("A", 2), ("B", 1)] {
            let question = format!("Decide: implemented {item}");
            let expected = json!({
                "node": "Decide",
                "title": format!("Pipeline \"lanes\" — Decide{suffix}"),
                "question": question, "options": options, "fields": raw,
            });
            assert_eq!(
                log.human_questions
                    .iter()
                    .filter(|q| **q == expected)
                    .count(),
                count,
                "{item}: {:?}",
                log.human_questions
            );
            assert_eq!(log.implement_inputs[item].len(), 1);
        }
    }
}

/// Known issue #30 with lanes: the plan sign-off expires twice. Neither the
/// first run nor the first resume starts a lane; only the resume that gets
/// the sign-off runs the items, in lanes.
#[tokio::test]
async fn unapproved_plan_starts_no_lane_until_signed_off_on_resume() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    // The first body stage's `requiresApproval` gates the loop head (plan sign-off).
    let mut specs = specs(&["Implement", "QA"]);
    specs[1].requires_approval = true;
    let items = vec![item("A", lane(&["a.rs"])), item("B", lane(&["b.rs"]))];
    let meta = json!({ "maxParallelItems": 2, "planExpires": 2 });
    let manager = Arc::new(PipelineManager::new(
        pool.clone(),
        Fx::new(&pool, git, items, meta),
    ));
    let (id, _) = manager
        .create_and_run(&config(), &specs, |_| {})
        .await
        .unwrap();
    for resumes in 0..2 {
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "{}", o.summary);
        assert!(o.summary.contains("plan approval"), "{}", o.summary);
        assert!(o.history.is_empty(), "{:?}", o.history);
        assert!(o.items.values().all(|s| s == "pending"));
        {
            let log = manager.effects().log.lock().unwrap();
            assert_eq!(log.plan_asks, resumes + 1);
            assert!(log.implement_inputs.is_empty(), "a body ran unsigned");
        }
        manager
            .resume(&config(), &id, &specs, None, false)
            .await
            .unwrap();
    }
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    assert_eq!(lane_peak(&o.history), 2, "{:?}", o.history);
    assert_eq!(manager.effects().log.lock().unwrap().plan_asks, 3);
}

/// Findings 5, 6, 11: each item's first two spawns are refused (outside
/// load, at least 6 refusals whatever the host load), then the cap of 3 leaves room for two lane workers (one slot stays
/// free). Refusals wait in their lanes: the run never pauses, no step or
/// node visit is spent on them, and no more than two workers run at once.
/// Each refused lane retries on its own 500 ms `CAPACITY_BACKOFF` phase, so
/// the work runs well past one backoff: a second lane always retries while the
/// first still holds its slot, whatever the phase skew under host load.
#[tokio::test]
async fn capacity_waits_spend_nothing_and_keep_a_slot_free() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = ["one", "two", "three"]
        .iter()
        .map(|t| Item {
            implement_ms: 1500,
            ..item(t, lane(&[&format!("src/{t}.rs")]))
        })
        .collect();
    let meta = json!({ "maxParallelItems": 3, "agentCap": 3, "busyRefusals": 2 });
    let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    assert_eq!(node_visits(&pool, &id, "Implement").await, 3);
    assert_eq!(node_visits(&pool, &id, "QA").await, 3);
    let log = manager.effects().log.lock().unwrap();
    assert!(log.refusals >= 6, "{}", log.refusals);
    assert_eq!(log.slot_peak, 2, "one slot stays free");
}

/// Findings 2 and R4 rollback: R's post-merge gate is red. While R's
/// unvalidated merge sits on the tip a third lane (T) opens; T starts from
/// the last green commit, not from R's merge. The red merge is rolled back
/// and R is redone serially and merged green.
#[tokio::test]
async fn red_post_merge_gate_rolls_back_and_new_lanes_start_green() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    let items = vec![
        Item {
            file: Some("r.txt"),
            gate_red: true,
            ..item("R", lane(&["r.txt"]))
        },
        Item {
            file: Some("u.txt"),
            implement_ms: 4000,
            ..item("U", lane(&["u.txt"]))
        },
        Item {
            file: Some("t.txt"),
            ..item("T", lane(&["t.txt"]))
        },
    ];
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2 }),
        &["Implement", "Testing", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    assert!(at(h, "started:T") < at(h, "requeued_serially:R"), "{h:?}");
    let requeue = o.meta["laneHistory"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "requeued_serially")
        .unwrap();
    assert!(
        requeue["reason"]
            .as_str()
            .unwrap()
            .contains("post-merge gate failed")
    );
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.red_gates, 1);
    assert_eq!(
        log.seen["T"],
        ["shared.txt", "t.txt"],
        "T saw R's red merge"
    );
    for f in ["r.txt", "u.txt", "t.txt"] {
        assert!(repo_dir.join(f).exists(), "{f}");
    }
    let merges = sh(&repo_dir, &["rev-list", "--merges", "--count", "HEAD"]);
    assert_eq!(merges.trim(), "3", "the red merge was rolled back");
    assert!(o.items.values().all(|s| s == "done"));
}

/// Finding 9: the user skips A while it is in Implement. Its lane stops
/// at the next boundary: no QA, no merge, its worktree is removed and the
/// item stays skipped; B merges.
#[tokio::test]
async fn skip_during_work_stops_the_lane_without_merging() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    let items = vec![
        Item {
            file: Some("a.txt"),
            skip_self: true,
            ..item("A", lane(&["a.txt"]))
        },
        Item {
            file: Some("b.txt"),
            implement_ms: 200,
            ..item("B", lane(&["b.txt"]))
        },
    ];
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert_eq!(o.items["A"], "skipped");
    assert_eq!(o.items["B"], "done");
    assert!(
        o.history.contains(&"skipped:A".to_owned()),
        "{:?}",
        o.history
    );
    assert!(!o.history.contains(&"merged:A".to_owned()));
    assert!(!repo_dir.join("a.txt").exists());
    assert!(repo_dir.join("b.txt").exists());
    let worktrees = sh(&repo_dir, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
    let log = manager.effects().log.lock().unwrap();
    assert!(!log.runs.contains(&"QA:A".to_owned()), "{:?}", log.runs);
}

/// Findings 3 and 8: E's lane hits a database error and F's QA retries
/// run out with nobody continuing. Both fail their own item only; A and B
/// keep running and merge, and E's and F's worktrees are cleaned up.
#[tokio::test]
async fn lane_error_and_qa_abort_do_not_stop_sibling_lanes() {
    let (_pg, pool) = migrated().await;
    sqlx::raw_sql(
        "CREATE FUNCTION fail_e() RETURNS trigger AS $$ BEGIN
           IF NEW.title = 'E' AND NEW.lane->>'stage' = 'QA' THEN
             RAISE EXCEPTION 'injected lane error';
           END IF;
           RETURN NEW;
         END $$ LANGUAGE plpgsql;
         CREATE TRIGGER fail_e BEFORE UPDATE ON plan_items FOR EACH ROW EXECUTE FUNCTION fail_e();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    let slow = |t: &'static str, f: &'static str| Item {
        file: Some(f),
        implement_ms: 1500,
        ..item(t, lane(&[f]))
    };
    let items = vec![
        slow("A", "a.txt"),
        slow("B", "b.txt"),
        item("E", lane(&["e.txt"])),
        Item {
            qa_fail: true,
            ..item("F", lane(&["f.txt"]))
        },
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 4 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "failed", "{}", o.summary);
    assert!(o.summary.contains("E: lane error"), "{}", o.summary);
    assert!(o.summary.contains("F: QA failed"), "{}", o.summary);
    assert_eq!(
        (o.items["A"].as_str(), o.items["B"].as_str()),
        ("done", "done")
    );
    assert_eq!(
        (o.items["E"].as_str(), o.items["F"].as_str()),
        ("failed", "failed")
    );
    assert!(repo_dir.join("a.txt").exists() && repo_dir.join("b.txt").exists());
    let worktrees = sh(&repo_dir, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
}

/// Known issue #84, serial and lane paths: "rework with these findings"
/// sends the QA findings back to Implementation with exactly one more QA
/// attempt; a later Abort leaves the run `failed`.
/// #39: the owner closes A partially, deferring "broken" to B. A's
/// acceptance is rewritten, B carries the deferred criterion, a QA failure
/// whose verdict explicitly marks only the deferred criterion unmet
/// escalates at once instead of looping again, and the escalation names the
/// owner decision. A mixed finding (deferred and kept criterion) or one
/// without explicit criteria entries loops once first. Serial and lane paths.
#[tokio::test]
async fn owner_scope_decision_rewrites_acceptance_and_stops_repeat_loops_issue39() {
    let explicit = json!({ "passed": false, "feedback": "no",
        "issues": ["The broken path still fails"],
        "criteria": [{ "criterion": "works", "met": true, "evidence": "ran it" },
                     { "criterion": "broken", "met": false, "evidence": "ran it" }] });
    let mixed = json!({ "passed": false, "feedback": "no",
        "issues": ["broken and works both fail"],
        "criteria": [{ "criterion": "broken", "met": false, "evidence": "ran it" }] });
    for (parallel, verdict, loops) in [
        (1, explicit.clone(), 1),
        (2, explicit, 1),
        (1, mixed.clone(), 2),
        (2, mixed, 2),
        (1, Value::Null, 2),
        (2, Value::Null, 2),
    ] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                qa_fail: true,
                ..item("A", lane(&["a.txt"]))
            },
            item("B", lane(&["b.txt"])),
        ];
        let decision = "Close A partially; the broken path moves to B";
        let mut meta = json!({
            "maxParallelItems": parallel, "head": "3bbb4c1",
            "criteria": { "A": ["works", "broken"], "B": ["b works"] },
            "scopeDecision": { "item": "A", "keep": ["works"], "deferTo": "B", "decision": decision },
        });
        if !verdict.is_null() {
            meta["qaFail"] = verdict;
        }
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        let a: (String,) =
            sqlx::query_as("SELECT acceptance::text FROM plan_items WHERE id = $1::uuid")
                .bind(&o.ids["A"])
                .fetch_one(&pool)
                .await
                .unwrap();
        let b: (String,) =
            sqlx::query_as("SELECT acceptance::text FROM plan_items WHERE id = $1::uuid")
                .bind(&o.ids["B"])
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&a.0).unwrap(),
            json!(["works"])
        );
        assert_eq!(
            serde_json::from_str::<Value>(&b.0).unwrap(),
            json!(["b works", "broken"])
        );
        assert_eq!(
            o.meta["scopeDecisions"][&o.ids["A"]]["deferred"],
            json!(["broken"])
        );
        for (issues, named) in [
            (vec![], false),
            (vec![""], false),
            (vec!["works"], false),
            (vec!["BROKEN was reported"], true),
            (vec!["broken", "works"], true),
        ] {
            let issues: Vec<String> = issues.into_iter().map(str::to_owned).collect();
            let note: Option<String> = octipus_agent::pipeline_scope::conflicting_decision(
                &pool,
                &id,
                &o.ids["A"],
                &issues,
            )
            .await
            .unwrap();
            assert_eq!(note.is_some(), named, "{issues:?}");
        }
        let log = manager.effects().log.lock().unwrap();
        let qa_runs = log.runs.iter().filter(|r| *r == "QA:A").count();
        // Only an explicitly deferred-only failure skips the second loop.
        assert_eq!(qa_runs, loops, "parallel {parallel}: {:?}", log.runs);
        assert_eq!(
            log.implement_inputs["A"].len(),
            loops,
            "parallel {parallel}"
        );
        assert_eq!(log.escalations, 1, "parallel {parallel}");
        let feedback = &log.escalation_feedback[0];
        assert!(
            feedback.contains(decision) && feedback.contains("\"broken\""),
            "parallel {parallel}: {feedback}"
        );
        assert_eq!(o.items["A"], "failed", "parallel {parallel}");
    }
}

/// #39 without an owner decision: a failure on a criterion the item still
/// holds loops once; the second failure on the same unchanged tree and
/// criteria escalates instead of a third loop. Serial and lane paths.
#[tokio::test]
async fn repeat_failure_on_an_unchanged_tree_escalates_after_one_loop_issue39() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                qa_fail: true,
                ..item("A", lane(&["a.txt"]))
            },
            item("B", lane(&["b.txt"])),
        ];
        let meta = json!({
            "maxParallelItems": parallel, "head": "3bbb4c1",
            "criteria": { "A": ["works", "broken"], "B": ["b works"] },
        });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        let log = manager.effects().log.lock().unwrap();
        let qa_runs = log.runs.iter().filter(|r| *r == "QA:A").count();
        assert_eq!(qa_runs, 2, "parallel {parallel}: {:?}", log.runs);
        assert_eq!(log.implement_inputs["A"].len(), 2, "parallel {parallel}");
        assert_eq!(log.escalations, 1, "parallel {parallel}");
        assert_eq!(o.items["A"], "failed", "parallel {parallel}");
    }
}

#[tokio::test]
async fn qa_escalation_rework_grants_one_attempt_and_abort_fails_the_run_issue84() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![
            Item {
                qa_fail: true,
                ..item("A", lane(&["a.txt"]))
            },
            item("B", lane(&["b.txt"])),
        ];
        let meta = json!({ "maxParallelItems": parallel, "qaRework": 1 });
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "failed", "parallel {parallel}: {}", o.summary);
        assert_eq!(o.items["A"], "failed", "parallel {parallel}");
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(log.escalations, 2, "parallel {parallel}");
        let qa_runs = log.runs.iter().filter(|r| *r == "QA:A").count();
        let inputs = &log.implement_inputs["A"];
        // One more Implement and one more QA than the retry budget allows.
        assert_eq!(qa_runs, 4, "parallel {parallel}: {:?}", log.runs);
        assert_eq!(inputs.len(), 4, "parallel {parallel}");
        assert!(inputs[3].contains("broken"), "{}", inputs[3]);
    }
}

/// Real QA gate failures stay scoped to their lane; `PostgreSQL` evidence
/// retains each retry while a passing sibling merges independently.
#[tokio::test]
async fn qa_gate_evidence_is_isolated_across_failed_and_passing_lanes() {
    let (pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    let items = vec![
        Item {
            file: Some("failed.txt"),
            qa_fail: true,
            ..item("Rejected", lane(&["failed.txt"]))
        },
        Item {
            file: Some("passed.txt"),
            ..item("Accepted", lane(&["passed.txt"]))
        },
    ];
    let (manager, id) = walk(
        &pool,
        git,
        items,
        json!({"maxParallelItems": 2}),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "failed", "{}", o.summary);
    assert_eq!(o.items["Rejected"], "failed");
    assert_eq!(o.items["Accepted"], "done");
    assert!(!repo_dir.join("failed.txt").exists());
    assert!(repo_dir.join("passed.txt").exists());
    let rows: Vec<(String, bool, String)> = sqlx::query_as(
        "SELECT kind::text, passed, detail::text FROM verification_evidence
         WHERE pipeline_id = $1::uuid",
    )
    .bind(&id)
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut rejected = 0;
    let mut accepted = 0;
    let mut coverage = 0;
    for (kind, passed, detail) in rows {
        let detail: Value = serde_json::from_str(&detail).unwrap();
        let check_scope = detail["checkScope"].as_str().unwrap();
        if check_scope.starts_with(&format!("item:{}:node:", item_id(&o, "Rejected"))) {
            assert_eq!(kind, "qa_verdict");
            assert!(!passed);
            assert_eq!(detail["issues"], json!(["broken"]));
            rejected += 1;
        } else {
            assert!(check_scope.starts_with(&format!("item:{}:node:", item_id(&o, "Accepted"))));
            assert!(passed);
            match kind.as_str() {
                "qa_verdict" => accepted += 1,
                "audit_coverage" => coverage += 1,
                other => panic!("unexpected evidence {other}"),
            }
        }
    }
    assert_eq!((rejected, accepted, coverage), (3, 1, 1));
    assert_eq!(sh(&repo_dir, &["worktree", "list"]).lines().count(), 1);
    drop(manager);
    pool.close().await;
    common::docker(&["rm", "-f", "-v", &pg.name]);
}

/// N1, findings 8 and 12: B waits for the merge lane while A's post-merge
/// gates run; the user pauses. A (already merged) finishes green, B never
/// merges and keeps its worktree and checkpoint. Resume merges B without
/// running its body again.
#[tokio::test]
async fn pause_while_queued_for_merge_keeps_the_lane_for_resume() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    let items = vec![
        Item {
            file: Some("a.txt"),
            gate_wait: Some("B"),
            gate_pause: true,
            ..item("A", lane(&["a.txt"]))
        },
        Item {
            file: Some("b.txt"),
            await_merging: Some("A"),
            ..item("B", lane(&["b.txt"]))
        },
    ];
    let body = ["Implement", "QA"];
    let (manager, id) = walk(&pool, git, items, json!({ "maxParallelItems": 2 }), &body).await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    assert_eq!(
        (o.items["A"].as_str(), o.items["B"].as_str()),
        ("done", "pending")
    );
    assert!(
        !o.history.contains(&"merged:B".to_owned()),
        "{:?}",
        o.history
    );
    assert!(!repo_dir.join("b.txt").exists(), "B merged while paused");
    let b = &o.lanes["B"];
    assert!(b["walk"].is_object());
    let worktree = Path::new(b["worktree"]["path"].as_str().unwrap()).to_owned();
    assert!(worktree.join("b.txt").exists(), "B's work is kept");

    manager
        .resume(&config(), &id, &specs(&body), None, false)
        .await
        .unwrap();
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    assert!(o.items.values().all(|s| s == "done"));
    assert!(repo_dir.join("a.txt").exists() && repo_dir.join("b.txt").exists());
    assert!(!worktree.exists());
    let log = manager.effects().log.lock().unwrap();
    assert_eq!(log.implement_inputs["B"].len(), 1, "B implemented once");
    assert_eq!(
        log.runs.iter().filter(|r| *r == "QA:B").count(),
        1,
        "B's body ran once"
    );
}

/// Puts a path's original permissions back when dropped.
struct RestorePerms(PathBuf, std::fs::Permissions);

impl RestorePerms {
    fn new(path: PathBuf) -> Self {
        let perms = std::fs::metadata(&path).unwrap().permissions();
        Self(path, perms)
    }
}

impl Drop for RestorePerms {
    fn drop(&mut self) {
        if let Err(e) = std::fs::set_permissions(&self.0, self.1.clone()) {
            eprintln!("restoring permissions on {}: {e}", self.0.display());
        }
    }
}

/// N1: A's post-merge gate is red and rolling the run branch back fails
/// while B waits for the merge lane. The run fails and B never merges
/// onto the unvalidated tip.
#[tokio::test]
async fn failed_rollback_stops_queued_merges() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let repo_dir = git.repo.clone();
    std::fs::create_dir(repo_dir.join("ro")).unwrap();
    std::fs::write(repo_dir.join("ro/a.txt"), "base\n").unwrap();
    sh(&repo_dir, &["add", "-A"]);
    sh(&repo_dir, &["commit", "-q", "-m", "ro"]);
    // Restores `ro` on drop (before `_dir`), so a panic still leaves a deletable tree.
    let _ro = RestorePerms::new(repo_dir.join("ro"));
    let items = vec![
        Item {
            file: Some("ro/a.txt"),
            append: true,
            gate_wait: Some("B"),
            rollback_fails: true,
            ..item("A", lane(&["ro/a.txt"]))
        },
        Item {
            file: Some("b.txt"),
            await_merging: Some("A"),
            ..item("B", lane(&["b.txt"]))
        },
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "failed", "{}", o.summary);
    assert!(
        o.summary.contains("Rolling the run branch back"),
        "{}",
        o.summary
    );
    assert_ne!(o.items["B"], "done");
    assert!(
        !o.history.contains(&"merged:B".to_owned()),
        "{:?}",
        o.history
    );
    assert!(
        !repo_dir.join("b.txt").exists(),
        "B merged onto the unvalidated tip"
    );
}

/// Runs started before migration 0213 kept lane data in
/// `metadata.itemLanes`: it is copied into the `plan_items` columns once and
/// the key is dropped; a requeued lane's `serial` mark pins it serial.
#[tokio::test]
async fn legacy_item_lanes_metadata_moves_to_plan_item_columns() {
    let (_pg, pool) = migrated().await;
    let pipeline: String = sqlx::query_scalar(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status, metadata)
         VALUES ('r', $1::uuid, $2::uuid, 'legacy', 'lanes', 'running', '{}') RETURNING id::text",
    )
    .bind(SESSION)
    .bind(USER)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut ids = Vec::new();
    for (n, title) in ["A", "B", "C"].iter().enumerate() {
        let id: String = sqlx::query_scalar(
            "INSERT INTO plan_items (pipeline_id, ordinal, title) VALUES ($1::uuid, $2, $3) RETURNING id::text",
        )
        .bind(&pipeline)
        .bind(i32::try_from(n).unwrap())
        .bind(title)
        .fetch_one(&pool)
        .await
        .unwrap();
        ids.push(id);
    }
    let meta = json!({
        "keep": 1,
        "itemLanes": {
            &ids[0]: { "dependsOn": [], "touches": ["src/a.rs"], "parallel": "auto" },
            &ids[1]: { "dependsOn": [&ids[0]], "touches": null, "parallel": "serial" },
        },
    });
    sqlx::query("UPDATE plan_items SET lane = '{\"serial\": true}' WHERE id = $1::uuid")
        .bind(&ids[2])
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(&pipeline)
        .bind(meta.to_string())
        .execute(&pool)
        .await
        .unwrap();

    let lanes = load_item_lanes(&pool, &pipeline).await.unwrap();
    assert_eq!(lanes[&ids[0]].touches, Some(vec!["src/a.rs".to_owned()]));
    assert_eq!(lanes[&ids[0]].parallel, Parallel::Auto);
    assert_eq!(lanes[&ids[1]].depends_on, vec![ids[0].clone()]);
    assert_eq!(lanes[&ids[1]].touches, None);
    assert_eq!(lanes[&ids[1]].parallel, Parallel::Serial);
    assert_eq!(lanes[&ids[2]].parallel, Parallel::Serial, "requeued lane");

    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', title, depends_on::text, coalesce(touches::text, 'null'), parallel)
           FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(&pipeline)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            r#"A | [] | ["src/a.rs"] | auto"#.to_owned(),
            format!(r#"B | ["{}"] | null | serial"#, ids[0]),
            "C | [] | null | auto".to_owned(),
        ]
    );
    let left: String =
        sqlx::query_scalar("SELECT metadata::text FROM pipelines WHERE id = $1::uuid")
            .bind(&pipeline)
            .fetch_one(&pool)
            .await
            .unwrap();
    let left: Value = serde_json::from_str(&left).unwrap();
    assert!(left.get("itemLanes").is_none(), "{left}");
    assert_eq!(left["keep"], 1);
    // Second read: nothing left to copy, columns unchanged.
    assert_eq!(load_item_lanes(&pool, &pipeline).await.unwrap(), lanes);
}

/// Column changes must be visible on every reload. A retry's serial override
/// affects scheduling only; it must not overwrite the owner's parallel choice.
#[tokio::test]
async fn lane_columns_reload_and_retry_override_preserves_owner_choice() {
    let (_pg, pool) = migrated().await;
    let pipeline = lane_fixture_pipeline(&pool, "columns").await;
    let item = lane_fixture_item(&pool, &pipeline).await;
    let first = load_item_lanes(&pool, &pipeline).await.unwrap();
    assert!(first[&item].depends_on.is_empty());
    assert_eq!(first[&item].touches, None);
    assert_eq!(first[&item].parallel, Parallel::Auto);

    sqlx::query("UPDATE plan_items SET touches = '[]', parallel = 'serial' WHERE id = $1::uuid")
        .bind(&item)
        .execute(&pool)
        .await
        .unwrap();
    let second = load_item_lanes(&pool, &pipeline).await.unwrap();
    assert_eq!(
        second[&item].touches,
        Some(vec![]),
        "empty differs from NULL"
    );
    assert_eq!(second[&item].parallel, Parallel::Serial);

    sqlx::query("UPDATE plan_items SET parallel = 'auto' WHERE id = $1::uuid")
        .bind(&item)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE plan_items SET lane = '{\"state\": \"queued\", \"serial\": true}' WHERE id = $1::uuid")
        .bind(&item)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        load_item_lanes(&pool, &pipeline).await.unwrap()[&item].parallel,
        Parallel::Serial
    );
    let stored: String = sqlx::query_scalar("SELECT parallel FROM plan_items WHERE id = $1::uuid")
        .bind(&item)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, "auto");
    sqlx::query("UPDATE plan_items SET lane = NULL WHERE id = $1::uuid")
        .bind(&item)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        load_item_lanes(&pool, &pipeline).await.unwrap()[&item].parallel,
        Parallel::Auto,
        "clearing retry override must unpin lane"
    );
}

/// Known issue #45: an explicit `parallel: auto` (a queued edit, applied the
/// same way on the serial and lane paths) clears the run-alone flag a merge
/// conflict set, so the item is scheduled as a normal lane again.
#[tokio::test]
async fn explicit_auto_clears_the_conflict_requeue_flag_issue45() {
    let (_pg, pool) = migrated().await;
    let pipeline = lane_fixture_pipeline(&pool, "requeue").await;
    let item = lane_fixture_item(&pool, &pipeline).await;
    sqlx::query("UPDATE plan_items SET lane = '{\"state\": \"queued\", \"serial\": true}' WHERE id = $1::uuid")
        .bind(&item)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        load_item_lanes(&pool, &pipeline).await.unwrap()[&item].parallel,
        Parallel::Serial
    );
    let edit = json!([{ "update": [{ "id": item, "parallel": "auto" }], "evidence": "merge is clean now" }]);
    sqlx::query(
        "UPDATE pipelines SET metadata = jsonb_set(COALESCE(metadata, '{}'::jsonb), '{pendingItemEdits}', $2::jsonb) WHERE id = $1::uuid",
    )
    .bind(&pipeline)
    .bind(edit.to_string())
    .execute(&pool)
    .await
    .unwrap();
    octipus_agent::pipeline_stops::apply_item_edits(&pool, &pipeline)
        .await
        .unwrap();
    assert_eq!(
        load_item_lanes(&pool, &pipeline).await.unwrap()[&item].parallel,
        Parallel::Auto
    );
    let lane: String = sqlx::query_scalar("SELECT lane::text FROM plan_items WHERE id = $1::uuid")
        .bind(&item)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&lane).unwrap(),
        json!({ "state": "queued" })
    );
}

/// #45: `parallel: auto` set while a requeued item already runs alone
/// applies to that running lane: the next item starts beside it.
#[tokio::test]
async fn auto_override_applies_to_a_running_requeued_lane_issue45() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            requeued: true,
            auto_self: true,
            await_history: Some("started:T"),
            ..item("S", lane(&["s"]))
        },
        item("T", lane(&["t"])),
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 2 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    assert!(
        at(h, "started:T") < at(h, "merged:S"),
        "T runs beside S: {h:?}"
    );
    let first_reason = o.meta["laneHistory"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"] == "queued" && e["item"] == "T")
        .and_then(|e| e["reason"].as_str())
        .unwrap_or_default()
        .to_owned();
    assert!(
        first_reason.contains(&format!("serial item {}", item_id(&o, "S"))),
        "{first_reason}"
    );
}

/// #45: before a requeued lane runs alone, its branch is merged again
/// against the current run branch; a clean merge clears the flag and the
/// item runs beside another lane. A conflicting one shows its flag and remedy.
#[tokio::test]
async fn clean_merge_recheck_clears_the_requeue_flag_issue45() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            requeued: true,
            clean: true,
            implement_ms: 400,
            ..item("S", lane(&["s"]))
        },
        Item {
            implement_ms: 400,
            ..item("T", lane(&["t"]))
        },
        Item {
            requeued: true,
            ..item("U", lane(&["u"]))
        },
    ];
    let (_manager, id) = walk(
        &pool,
        git,
        items,
        json!({ "maxParallelItems": 3 }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let h = &o.history;
    assert!(h.contains(&"merge_recheck_clean:S".to_owned()), "{h:?}");
    assert!(lane_peak(h) >= 2, "S runs as a normal lane: {h:?}");
    assert!(
        at(h, "started:S") < at(h, "merged:T") && at(h, "started:T") < at(h, "merged:S"),
        "{h:?}"
    );
    // U has no branch to recheck: it keeps running alone and says why.
    let reasons: Vec<&str> = o.meta["laneHistory"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"] == "queued" && e["item"] == "U")
        .filter_map(|e| e["reason"].as_str())
        .collect();
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("plan_items.lane.serial") && r.contains("parallel: \"auto\"")),
        "{reasons:?}"
    );
}

async fn lane_fixture_pipeline(pool: &PgPool, title: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, title, type, status, metadata)
         VALUES ('r', $1::uuid, $2::uuid, $3, 'lanes', 'running', '{}') RETURNING id::text",
    )
    .bind(SESSION)
    .bind(USER)
    .bind(title)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn lane_fixture_item(pool: &PgPool, pipeline: &str) -> String {
    sqlx::query_scalar(
        "INSERT INTO plan_items (pipeline_id, ordinal, title) VALUES ($1::uuid, 0, 'A') RETURNING id::text",
    )
    .bind(pipeline)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Invalid legacy containers/entries cannot panic, modify another pipeline,
/// or erase unrelated metadata. Missing fields retain migration defaults.
#[tokio::test]
async fn legacy_lane_migration_handles_invalid_shapes_and_foreign_ids() {
    let (_pg, pool) = migrated().await;
    let pipeline = lane_fixture_pipeline(&pool, "legacy shapes").await;
    let item = lane_fixture_item(&pool, &pipeline).await;
    let foreign_pipeline = lane_fixture_pipeline(&pool, "untouched").await;
    let foreign = lane_fixture_item(&pool, &foreign_pipeline).await;
    let foreign_meta = json!({"keep": "foreign", "itemLanes": {&foreign: {"parallel": "serial"}}});
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(&foreign_pipeline)
        .bind(foreign_meta.to_string())
        .execute(&pool)
        .await
        .unwrap();
    for legacy in [
        json!(null),
        json!([]),
        json!("invalid"),
        json!(true),
        json!({&item: null}),
        json!({&item: []}),
        json!({&item: "invalid"}),
        json!({&item: {}, &foreign: {"parallel": "serial"},
            "00000000-0000-4000-8000-000000000099": {"touches": ["missing"]}}),
    ] {
        sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
            .bind(&pipeline)
            .bind(json!({"keep": 42, "itemLanes": legacy}).to_string())
            .execute(&pool)
            .await
            .unwrap();
        let lanes = load_item_lanes(&pool, &pipeline).await.unwrap();
        assert_eq!(lanes.len(), 1);
        assert!(lanes[&item].depends_on.is_empty());
        assert_eq!(lanes[&item].touches, None);
        assert_eq!(lanes[&item].parallel, Parallel::Auto);
        let remaining: String =
            sqlx::query_scalar("SELECT metadata::text FROM pipelines WHERE id = $1::uuid")
                .bind(&pipeline)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&remaining).unwrap(),
            json!({"keep": 42})
        );
        let foreign_row: (String, String) = sqlx::query_as(
            "SELECT p.parallel, pl.metadata::text FROM plan_items p JOIN pipelines pl ON pl.id = p.pipeline_id
             WHERE p.id = $1::uuid",
        )
        .bind(&foreign)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(foreign_row.0, "auto");
        assert_eq!(
            serde_json::from_str::<Value>(&foreign_row.1).unwrap(),
            foreign_meta
        );
    }
}

/// If clearing legacy metadata fails, copied columns must roll back too.
/// Retrying after recovery copies the same source exactly once.
#[tokio::test]
async fn legacy_lane_migration_rolls_back_columns_when_metadata_write_fails() {
    let (_pg, pool) = migrated().await;
    let pipeline = lane_fixture_pipeline(&pool, "rollback").await;
    let item = lane_fixture_item(&pool, &pipeline).await;
    let meta =
        json!({"keep": 1, "itemLanes": {&item: {"touches": ["src/a.rs"], "parallel": "serial"}}});
    sqlx::query("UPDATE pipelines SET metadata = $2::jsonb WHERE id = $1::uuid")
        .bind(&pipeline)
        .bind(meta.to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE FUNCTION reject_legacy_clear() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'qa legacy metadata write rejected'; END $$;
         CREATE TRIGGER reject_legacy_clear BEFORE UPDATE ON pipelines
         FOR EACH ROW EXECUTE FUNCTION reject_legacy_clear();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let error = load_item_lanes(&pool, &pipeline).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("qa legacy metadata write rejected"),
        "{error}"
    );
    let row: (String, Option<String>, String, String) = sqlx::query_as(
        "SELECT p.depends_on::text, p.touches::text, p.parallel, pl.metadata::text
         FROM plan_items p JOIN pipelines pl ON pl.id = p.pipeline_id WHERE p.id = $1::uuid",
    )
    .bind(&item)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.0, "[]");
    assert_eq!(row.1, None);
    assert_eq!(row.2, "auto");
    assert_eq!(serde_json::from_str::<Value>(&row.3).unwrap(), meta);
    sqlx::raw_sql("DROP TRIGGER reject_legacy_clear ON pipelines")
        .execute(&pool)
        .await
        .unwrap();
    let lanes = load_item_lanes(&pool, &pipeline).await.unwrap();
    assert_eq!(lanes[&item].touches, Some(vec!["src/a.rs".to_owned()]));
    assert_eq!(lanes[&item].parallel, Parallel::Serial);
    assert_eq!(load_item_lanes(&pool, &pipeline).await.unwrap(), lanes);
}

#[test]
fn lane_touch_limit_counts_input_entries_before_deduplication() {
    use octipus_agent::pipeline_lanes::normalize_touches;
    let at_limit = Value::Array(vec![json!("./src//a.rs/"); 200]);
    assert_eq!(
        normalize_touches(Some(&at_limit)),
        Ok(Some(vec!["src/a.rs".to_owned()]))
    );
    let over_limit = Value::Array(vec![json!("src/a.rs"); 201]);
    assert_eq!(
        normalize_touches(Some(&over_limit)),
        Err("touches has more than 200 entries".to_owned())
    );
    assert_eq!(normalize_touches(None), Ok(None));
    assert_eq!(normalize_touches(Some(&Value::Null)), Ok(None));
    assert_eq!(normalize_touches(Some(&json!([]))), Ok(Some(vec![])));
    assert_eq!(
        normalize_touches(Some(&json!(["./b", "a/../b", "c", "b"]))),
        Ok(Some(vec!["b".to_owned(), "c".to_owned()]))
    );
}

#[test]
fn lane_parallel_defaults_and_invalid_inputs_match_node_contract() {
    use octipus_agent::pipeline_lanes::normalize_parallel;
    assert_eq!(normalize_parallel(None), Ok(Parallel::Auto));
    assert_eq!(normalize_parallel(Some(&Value::Null)), Ok(Parallel::Auto));
    assert_eq!(normalize_parallel(Some(&json!("auto"))), Ok(Parallel::Auto));
    assert_eq!(
        normalize_parallel(Some(&json!("serial"))),
        Ok(Parallel::Serial)
    );
    for invalid in [
        json!("AUTO"),
        json!(" serial "),
        json!(""),
        json!(false),
        json!([]),
        json!({}),
    ] {
        assert!(normalize_parallel(Some(&invalid)).is_err(), "{invalid}");
    }
}

/// The entries of the shared overlap vector table: literals, named
/// resources, ancestors, every glob form (`*`, `?`, `**`, classes) and the
/// always-serial list's own neighbours.
const TOUCH_ENTRIES: &[&str] = &[
    "**",
    "CHANGELOG",
    "db-schema",
    "conformance-baseline",
    "src",
    "src/a.rs",
    "src/a.rsx",
    "src/ab",
    "src/a/b.rs",
    "src/*.ts",
    "src/*.md",
    "src/a.ts",
    "src/**",
    "src/**/x.rs",
    "src/*/b.rs",
    "src/?.rs",
    "src/[ab].rs",
    "src/b.rs",
    "src/[",
    "src/db/schema/pipelines.ts",
    "src/db/schema",
    "src/db",
    "src/db/migrations/0213_parallel_plan_items.sql",
    "eval/results/run.json",
    "eval",
    "conformance/baseline/01-health-baseline.json",
    "conformance/baseline",
    "baseline.json",
    "my-baseline-v2.json",
    "scripts/x-baseline.json",
    "scripts/sub/x-baseline.json",
    "docs/plans/rust-port-plan.md",
    "docs/plans",
    "docs",
    "docs/handoffs/9f6c081b.md",
    "rust/crates/octipus-agent/**",
    "rust/crates/octipus-agent/src/pipeline_lanes.rs",
    "rust/crates/*/src/lib.rs",
    "rust/crates/octipus-api",
    "a.b+c(d)$.txt",
    "a?b+c(d)$.txt",
];

fn touches_fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/touches-overlap.json")
}

/// Node's `touchesOverlap` / `touchesAlwaysSerial` answers for every ordered
/// pair of [`TOUCH_ENTRIES`], saved; the Rust port must give each one. A pair Node
/// throws on (an invalid glob) must overlap in Rust.
#[test]
fn touches_overlap_matches_node_vectors() {
    use octipus_agent::pipeline_lanes::{touches_always_serial, touches_overlap};
    let table: Value = serde_json::from_str(
        &std::fs::read_to_string(touches_fixture()).expect("fixtures/touches-overlap.json"),
    )
    .unwrap();
    assert_eq!(
        table["entries"],
        json!(TOUCH_ENTRIES),
        "entries changed: re-record"
    );
    let mut mismatches = Vec::new();
    for v in table["overlap"].as_array().unwrap() {
        let (a, b) = (v["a"].as_str().unwrap(), v["b"].as_str().unwrap());
        let want = v["overlap"].as_bool().unwrap_or(true);
        let got = touches_overlap(a, b);
        // Known issue #41: Rust proves two wildcard segments disjoint by their
        // literal prefixes/suffixes where Node overlaps every glob pair.
        if got != want && !(want && !got && wildcard_deviation(a, b)) {
            mismatches.push(format!("overlap({a}, {b}) Node {}", v["overlap"]));
        }
    }
    for v in table["alwaysSerial"].as_array().unwrap() {
        let entry = v["entry"].as_str().unwrap().to_owned();
        let want = v["serial"].as_bool().unwrap_or(true);
        let got = touches_always_serial(Some(std::slice::from_ref(&entry)));
        let deviation = want
            && !got
            && octipus_agent::pipeline_lanes::ALWAYS_SERIAL_TOUCHES
                .iter()
                .any(|s| wildcard_deviation(&entry, s));
        if got != want && !deviation {
            mismatches.push(format!("alwaysSerial({entry}) Node {}", v["serial"]));
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    let n = TOUCH_ENTRIES.len();
    let pairs = table["overlap"].as_array().unwrap();
    assert_eq!(pairs.len(), n * n);
    // Not degenerate: both answers occur, and both for glob pairs.
    let count = |want: bool| pairs.iter().filter(|v| v["overlap"] == want).count();
    assert!(count(true) > 100 && count(false) > 100);
}

/// The #41 deviation: both entries have a wildcard in the same segment.
fn wildcard_deviation(a: &str, b: &str) -> bool {
    let glob = |s: &str| s.contains(['*', '?', '[']);
    a.split('/')
        .zip(b.split('/'))
        .any(|(x, y)| glob(x) && glob(y) && x != "**" && y != "**")
}

/// Known issue #41: wildcard segments in one folder overlap only when their
/// literal prefixes and suffixes can match the same name.
#[test]
fn disjoint_wildcard_prefixes_and_suffixes_do_not_overlap_issue41() {
    use octipus_agent::pipeline_lanes::touches_overlap;
    assert!(!touches_overlap("x/tests/shell_*", "x/tests/tasks*"));
    assert!(touches_overlap("x/tests/shell_*", "x/tests/sh*"));
    assert!(touches_overlap("x/**", "x/tests/tasks*"));
    assert!(!touches_overlap("x/tests/*.rs", "x/tests/*.ts"));
    assert!(touches_overlap("x/tests/a*.rs", "x/tests/*b.rs"));
    assert!(
        touches_overlap("x/tests/[", "x/tests/a*"),
        "invalid glob overlaps"
    );
}

/// A failed git subprocess must release the shared lock, including the
/// ignored failures from removing an absent worktree and branch.
#[test]
fn failed_lane_git_commands_release_lock_and_allow_retry() {
    let (_dir, git) = repo();
    let base = git.head().unwrap();
    let item = "retry001";

    let error = git.add(item, "refs/heads/missing-base").unwrap_err();
    assert!(error.contains("git worktree add"), "{error}");
    assert!(!git.path(item).exists());
    assert_eq!(git.head().unwrap(), base);

    let path = git.add(item, &base).unwrap();
    assert_eq!(sh(&path, &["rev-parse", "HEAD"]).trim(), base);
    assert_eq!(
        std::fs::read_to_string(path.join("shared.txt")).unwrap(),
        "base\n"
    );

    git.remove(item);
    git.remove(item);
    assert!(!path.exists());
    assert_eq!(sh(&git.repo, &["worktree", "list"]).lines().count(), 1);
    assert!(sh(&git.repo, &["branch", "--list", &GitLanes::branch(item)]).is_empty());
    assert_eq!(git.head().unwrap(), base);
}

/// Known issue #92: the build output of a merged lane goes with its worktree.
#[test]
fn a_merged_lanes_build_output_is_deleted_issue92() {
    let (_dir, git) = repo();
    std::fs::write(git.repo.join(".gitignore"), "target/\n").unwrap();
    sh(&git.repo, &["add", "-A"]);
    sh(&git.repo, &["commit", "-q", "-m", "ignore"]);
    let lane = git.add("lane0092", &git.head().unwrap()).unwrap();
    std::fs::write(lane.join("shared.txt"), "lane\n").unwrap();
    std::fs::create_dir_all(lane.join("target/debug")).unwrap();
    std::fs::write(lane.join("target/debug/app"), "binary").unwrap();
    git.merge("lane0092", "lane work", &[]).unwrap();
    git.remove("lane0092");
    let merged = std::fs::read_to_string(git.repo.join("shared.txt")).unwrap();
    assert_eq!(merged, "lane\n");
    assert!(!lane.exists());
}

/// Concurrent lane worktree add and remove on one repository must not race
/// on `.git/worktrees/*/commondir` (the `skip_during_work_...` gate flake).
#[test]
fn concurrent_worktree_add_and_remove_do_not_race() {
    let (_dir, git) = repo();
    let base = git.head().unwrap();
    std::thread::scope(|s| {
        for t in 0..8 {
            let (git, base) = (&git, &base);
            s.spawn(move || {
                for i in 0..25 {
                    let item = format!("item{t}x{i:02}");
                    git.add(&item, base).unwrap();
                    git.remove(&item);
                }
            });
        }
    });
    let worktrees = sh(&git.repo, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
}

/// The overnight summary (`runGraphInner`'s `finally`): denials recorded
/// while the run walked, lanes included, are posted once to the session and
/// notified once, on the serial and the lane path alike; a run without the
/// overnight profile posts nothing.
#[tokio::test]
async fn overnight_summary_reports_new_denials_on_serial_and_lane_paths() {
    let (_pg, pool) = migrated().await;
    let overnight = json!({ "repoPath": "/repo", "overnight": true });
    for (label, extra, profile, expect) in [
        ("serial", json!({}), overnight.clone(), true),
        (
            "lanes",
            json!({ "maxParallelItems": 2 }),
            overnight.clone(),
            true,
        ),
        (
            "daytime",
            json!({ "maxParallelItems": 2 }),
            json!({ "repoPath": "/repo" }),
            false,
        ),
    ] {
        sqlx::query("DELETE FROM pipelines")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM messages")
            .execute(&pool)
            .await
            .unwrap();
        let (_dir, git) = repo();
        let mut meta = extra;
        meta["denyIn"] = json!({ "A": true, "B": true });
        meta["permissionProfile"] =
            json!({ "profile": profile, "repoPath": "/repo", "approvedBy": USER });
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let (manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{label}: {}", o.summary);
        if label == "lanes" {
            assert!(o.meta.get("laneHistory").is_some(), "{label} ran in lanes");
        }
        // Only the overnight summary: every run also reports its result (#1).
        let notices: Vec<_> = manager
            .effects()
            .log
            .lock()
            .unwrap()
            .notices
            .iter()
            .filter(|n| n.0 == "pipeline_summary")
            .cloned()
            .collect();
        let posted: Vec<(String, Value)> = sqlx::query_as::<_, (String, String)>(
            "SELECT content, metadata::text FROM messages WHERE role = 'system' AND metadata->>'pipelineEvent' = 'overnight_summary'",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(c, m)| (c, serde_json::from_str(&m).unwrap()))
        .collect();
        if !expect {
            assert!(
                notices.is_empty() && posted.is_empty(),
                "{label}: {notices:?}"
            );
            continue;
        }
        assert_eq!(notices.len(), 1, "{label}: {notices:?}");
        let (kind, title, body) = &notices[0];
        assert_eq!(
            (kind.as_str(), title.as_str()),
            ("pipeline_summary", "Overnight pipeline summary")
        );
        assert!(
            body.starts_with("This execution recorded 2 new denied requests. Pipeline status: completed. Historical total: 2.\n"),
            "{label}: {body}"
        );
        assert!(
            body.contains("- t — shell.execute: deploy A")
                && body.contains("- t — shell.execute: deploy B")
        );
        assert_eq!(posted.len(), 1, "{label}");
        assert_eq!(&posted[0].0, body);
        assert_eq!(
            posted[0].1,
            json!({ "pipelineId": id, "pipelineEvent": "overnight_summary", "newDenialCount": 2, "totalDenialCount": 2 })
        );
    }
}

/// The approvals a walk signed off automatically: the node rows' approver,
/// the chat messages and the run log entries.
async fn auto_approvals(pool: &PgPool, id: &str) -> (Vec<Option<String>>, Vec<String>, Vec<Value>) {
    let approvers: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT approved_by::text FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND approved_at IS NOT NULL ORDER BY name",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let messages: Vec<String> = sqlx::query_scalar(
        "SELECT content FROM messages WHERE metadata->>'pipelineId' = $1 AND metadata->>'pipelineEvent' = 'auto_approved' ORDER BY content",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT json_build_object('subject', subject, 'subjectId', subject_id, 'event', event, 'payload', payload)::text
           FROM run_events WHERE run_id = $1::uuid AND subject IN ('pipeline', 'pipeline_node') ORDER BY seq",
    )
    .bind(SESSION)
    .fetch_all(pool)
    .await
    .unwrap();
    (
        approvers,
        messages,
        events
            .iter()
            .map(|e| serde_json::from_str(e).unwrap())
            .collect(),
    )
}

async fn reset(pool: &PgPool) {
    for table in [
        "pipelines",
        "messages",
        "run_events",
        "companion_actions",
        "companion_goals",
        "cost_log",
        "agents",
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// `approvesUnattended` / `autoApproveNode` on both walker paths: an
/// environment with pipeline autonomy or the owner's run profile with
/// `autoApproveGates` signs the plan and every stage gate off without
/// asking, records who granted it (node approver, chat, run log), and is
/// re-resolved at every gate: a revoked environment or a profile approved by
/// someone else asks again.
#[tokio::test]
async fn environment_and_profile_auto_approval_on_serial_and_lane_paths() {
    let (_pg, pool) = migrated().await;
    sqlx::query("UPDATE sessions SET context = $1::jsonb WHERE id = $2::uuid")
        .bind(json!({ "executionEnvironmentId": "env-1", "projectPath": "/repo" }).to_string())
        .bind(SESSION)
        .execute(&pool)
        .await
        .unwrap();
    // Review asks for sign-off from the start, on the serial path too (its
    // walker reads the node rows once, before `Fx::plan` could set them).
    sqlx::raw_sql(
        "CREATE FUNCTION gate_review() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN IF NEW.name = 'Review' THEN NEW.requires_approval := true; END IF; RETURN NEW; END $$;
         CREATE TRIGGER gate_review BEFORE INSERT ON pipeline_nodes FOR EACH ROW EXECUTE FUNCTION gate_review();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let env = json!({ "id": "env-1", "name": "Workstation", "revision": 3 });
    let own = json!({ "profile": { "autoApproveGates": true }, "approvedBy": USER });
    let foreign = json!({ "profile": { "autoApproveGates": true },
                          "approvedBy": "00000000-0000-4000-8000-0000000000ff" });
    for (label, extra, grant) in [
        (
            "serial env",
            json!({ "autonomy": env }),
            Some("environment"),
        ),
        (
            "lanes env",
            json!({ "autonomy": env, "maxParallelItems": 2 }),
            Some("environment"),
        ),
        (
            "serial profile",
            json!({ "permissionProfile": own }),
            Some("profile"),
        ),
        (
            "lanes profile",
            json!({ "permissionProfile": own, "maxParallelItems": 2 }),
            Some("profile"),
        ),
        (
            "foreign profile",
            json!({ "permissionProfile": foreign, "maxParallelItems": 2 }),
            None,
        ),
        // A shared-space run never consults the owner's environments.
        (
            "serial space env",
            json!({ "autonomy": env, "space": true }),
            None,
        ),
        (
            "lanes space env",
            json!({ "autonomy": env, "space": true, "maxParallelItems": 2 }),
            None,
        ),
        // Granted when the run starts, revoked before its first gate.
        (
            "revoked env",
            json!({ "autonomy": env, "autonomyCalls": 1, "maxParallelItems": 2 }),
            None,
        ),
    ] {
        reset(&pool).await;
        let (_dir, git) = repo();
        let mut meta = extra;
        // The profile only holds for a walk started under it (Node's
        // `approvedRunGates`): its first plan approval goes unanswered and
        // the resume runs under the profile `Fx::plan` stored.
        let profiled = meta.get("permissionProfile").is_some();
        if profiled {
            meta["planExpires"] = json!(1);
        }
        let mut specs = specs(&["Implement", "Review", "QA"]);
        specs[1].requires_approval = true;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let space = meta.get("space").is_some();
        let cfg = RunConfig { space, ..config() };
        let manager = Arc::new(PipelineManager::new(
            pool.clone(),
            Fx::new(&pool, git, items, meta.clone()),
        ));
        let (id, _) = manager.create_and_run(&cfg, &specs, |_| {}).await.unwrap();
        if profiled {
            assert_eq!(outcome(&pool, &id).await.status, "paused", "{label}");
            manager
                .resume(&cfg, &id, &specs, None, false)
                .await
                .unwrap();
        }
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{label}: {}", o.summary);
        assert!(o.items.values().all(|s| s == "done"), "{label}");
        if label.starts_with("lanes") {
            assert_eq!(lane_peak(&o.history), 2, "{label}: {:?}", o.history);
        }
        let (approvers, messages, events) = auto_approvals(&pool, &id).await;
        let log = manager.effects().log.lock().unwrap();
        let unanswered = usize::from(profiled);
        if space {
            assert!(log.autonomy_contexts.is_empty(), "{label}");
        }
        let Some(grant) = grant else {
            assert_eq!(log.plan_asks, 1 + unanswered, "{label}");
            assert_eq!(
                log.step_asks,
                HashMap::from([("A".into(), 1), ("B".into(), 1)]),
                "{label}"
            );
            assert!(messages.is_empty(), "{label}: {messages:?}");
            continue;
        };
        assert_eq!(log.plan_asks, unanswered, "{label}");
        assert!(log.step_asks.is_empty(), "{label}: {:?}", log.step_asks);
        // Plan sign-off plus one Review gate per item, each by the owner.
        assert_eq!(messages.len(), 3, "{label}: {messages:?}");
        assert!(
            approvers.len() >= 2 && approvers.iter().all(|a| a.as_deref() == Some(USER)),
            "{label}: {approvers:?}"
        );
        let gate_events: Vec<&Value> = events
            .iter()
            .filter(|e| e["subject"] == "pipeline_node")
            .collect();
        assert_eq!(gate_events.len(), 3, "{label}: {events:?}");
        for e in &gate_events {
            assert_eq!(e["payload"]["decision"], "auto_approved");
            assert_eq!(e["payload"]["kind"], "gate_approval");
            assert_eq!(e["payload"]["pipelineId"], json!(id));
        }
        if grant == "environment" {
            let source = "environment Workstation (env-1, revision 3)";
            assert!(messages.contains(&format!("Approved the plan (2 items) automatically under the owner’s saved {source} policy. Tool execution still checks the current environment and explicit denials.")), "{label}: {messages:?}");
            assert!(messages.contains(&format!("Approved \"Review\" automatically under the owner’s saved {source} policy. Tool execution still checks the current environment and explicit denials.")), "{label}: {messages:?}");
            assert!(
                gate_events
                    .iter()
                    .all(|e| e["payload"]["environmentId"] == "env-1"
                        && e["payload"]["environmentRevision"] == 3
                        && e["payload"]["approvedBy"] == USER)
            );
            let run_event: Vec<&Value> = events
                .iter()
                .filter(|e| e["subject"] == "pipeline")
                .collect();
            assert_eq!(run_event.len(), 1, "{label}: {events:?}");
            assert_eq!(
                run_event[0]["payload"],
                json!({ "source": "execution-environment", "environmentId": "env-1", "revision": 3, "approvedBy": USER })
            );
            // Resolved from the session's current context at every gate.
            assert!(log.autonomy_contexts.len() >= 4, "{label}");
            assert!(
                log.autonomy_contexts
                    .iter()
                    .all(|c| c["executionEnvironmentId"] == "env-1")
            );
        } else {
            assert!(messages.contains(&format!("Approved \"Review\" under the permission profile approved by {USER}. Commands remain limited to that profile.")), "{label}: {messages:?}");
            assert!(
                gate_events
                    .iter()
                    .all(|e| e["payload"].get("environmentId").is_none())
            );
        }
    }
}

/// `executionEnvironmentFor` refusing (a removed or disabled environment)
/// fails the walk before any stage runs, as Node's throw does.
#[tokio::test]
async fn environment_refusal_stops_the_walk_before_any_stage() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let fx = Fx::new(
        &pool,
        git,
        vec![item("A", lane(&["a"]))],
        json!({ "autonomy": "error" }),
    );
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    let err = manager
        .create_and_run(&config(), &specs(&["Implement", "QA"]), |_| {})
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("default execution environment is disabled"),
        "{err}"
    );
    assert!(manager.effects().log.lock().unwrap().runs.is_empty());
}

async fn supervise(pool: &PgPool, budget: Option<i32>) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workspaces (id, user_id, kind, name, slug, files_dir) VALUES ('{WORKSPACE}', '{USER}', 'personal', 'W', 'w', '/w')
           ON CONFLICT DO NOTHING;
         UPDATE sessions SET workspace_id = '{WORKSPACE}' WHERE id = '{SESSION}';
         INSERT INTO sessions (id, user_id, workspace_id, channel_type, channel_id)
           VALUES ('{OTHER_SESSION}', '{USER}', '{WORKSPACE}', 'api', 'other') ON CONFLICT DO NOTHING;"
    )))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "WITH g AS (INSERT INTO companion_goals (user_id, workspace_id, request_key, title, request, outcome,
                      acceptance_criteria, state, token_budget)
                    VALUES ($1::uuid, $2::uuid, gen_random_uuid(), 't', 'r', 'o', '[\"c\"]', 'active', $4) RETURNING id)
         INSERT INTO companion_session_links (goal_id, session_id, purpose, ownership) SELECT id, $3::uuid, 'work', 'owner' FROM g",
    )
    .bind(USER)
    .bind(WORKSPACE)
    .bind(SESSION)
    .bind(budget)
    .execute(pool)
    .await
    .unwrap();
}

/// `reserveCompanionStage` on both walker paths: a run whose session a goal
/// owns with an explicit budget runs each stage on what is left of it (less
/// other supervised sessions' running caps, never more than the stage's own
/// `maxTokens`), releases the slice when the stage ends, and pauses at the
/// stage with its checkpoint kept when under 1000 tokens are left. A goal
/// without a budget, or no owning goal, leaves the stage's own cap alone.
#[tokio::test]
async fn companion_stage_budgets_on_serial_and_lane_paths() {
    let (_pg, pool) = migrated().await;
    for lanes in [false, true] {
        let label = if lanes { "lanes" } else { "serial" };
        let par = if lanes { json!(2) } else { json!(1) };
        // An explicit budget: every stage gets what is left, capped by its own maxTokens.
        reset(&pool).await;
        supervise(&pool, Some(50_000)).await;
        let (_dir, git) = repo();
        let mut budgeted = specs(&["Implement", "QA"]);
        budgeted[2].max_tokens = Some(2_000);
        let fx = Fx::new(
            &pool,
            git,
            vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
            json!({ "companion": true, "maxParallelItems": par }),
        );
        let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
        let mut cfg = config();
        cfg.workspace_id = Some(WORKSPACE.into());
        let (id, _) = manager
            .create_and_run(&cfg, &budgeted, |_| {})
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{label}: {}", o.summary);
        let caps = manager.effects().log.lock().unwrap().stage_caps.clone();
        assert_eq!(caps.len(), 4, "{label}: {caps:?}");
        for (stage, max, reserved) in &caps {
            let want = if stage.starts_with("QA") {
                2_000
            } else {
                50_000
            };
            assert_eq!(*max, Some(want), "{label}: {stage}");
            // One reservation row per pipeline (Node's
            // releaseCompanionStage(pipeline.id)): concurrent lane stages
            // overwrite or release each other's row, so only the serial
            // walk's snapshot is exact.
            if !lanes {
                assert_eq!(*reserved, Some(want), "{label}: {stage}");
            }
        }
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM companion_stage_reservations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "{label}: reservations released");

        // Spend while the goal owned the session counts: cost log rows (net
        // of cached input) and agents without one; usage before the link
        // and another goal's do not.
        reset(&pool).await;
        supervise(&pool, Some(60_000)).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "INSERT INTO cost_log (user_id, session_id, workspace_id, model_name, input_tokens, output_tokens, cached_input_tokens, total_cost, created_at) VALUES
               ('{USER}', '{SESSION}', '{WORKSPACE}', 'm', 9000, 1500, 500, 0, now()),
               ('{USER}', '{SESSION}', '{WORKSPACE}', 'm', 7000, 0, 0, 0, now() - interval '1 day');
             INSERT INTO agents (id, session_id, user_id, workspace_id, role, status, total_tokens, billable_tokens)
               VALUES ('spent-agent', '{SESSION}', '{USER}', '{WORKSPACE}', 'general', 'completed', 9000, 5000);"
        )))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE companion_session_links SET created_at = now() - interval '1 hour'")
            .execute(&pool)
            .await
            .unwrap();
        let (_dir, git) = repo();
        let fx = Fx::new(
            &pool,
            git,
            vec![item("A", lane(&["a"]))],
            json!({ "companion": true, "maxParallelItems": par }),
        );
        let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
        let (id, _) = manager
            .create_and_run(&cfg, &specs(&["Implement", "QA"]), |_| {})
            .await
            .unwrap();
        assert_eq!(outcome(&pool, &id).await.status, "completed", "{label}");
        let caps = manager.effects().log.lock().unwrap().stage_caps.clone();
        assert_eq!(
            caps[0],
            ("Implement:A".to_owned(), Some(45_000), Some(45_000)),
            "{label}"
        );

        // Exhausted after planning: the first item stage pauses the run.
        reset(&pool).await;
        supervise(&pool, Some(10_500)).await;
        let (_dir, git) = repo();
        let fx = Fx::new(
            &pool,
            git,
            vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
            json!({ "companion": true, "maxParallelItems": par, "exhaustAfterPlan": 10_000 }),
        );
        let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
        let (id, _) = manager
            .create_and_run(&cfg, &specs(&["Implement", "QA"]), |_| {})
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "{label}: {}", o.summary);
        assert_eq!(
            o.summary,
            "Explicit supervised goal token budget is reserved or exhausted; checkpoint preserved.",
            "{label}"
        );
        assert!(
            manager.effects().log.lock().unwrap().stage_caps.is_empty(),
            "{label}: no item stage ran"
        );
        let pending: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pipeline_nodes WHERE pipeline_id = $1::uuid AND name = 'Implement' AND status = 'pending'",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pending, 1, "{label}: Implement waits");

        // Spent by A's Implement: the next node boundary pauses the whole
        // run (in a lane too), before A's QA, and logs it.
        reset(&pool).await;
        supervise(&pool, Some(20_000)).await;
        sqlx::query("UPDATE companion_session_links SET created_at = now() - interval '1 hour'")
            .execute(&pool)
            .await
            .unwrap();
        let (_dir, git) = repo();
        let fx = Fx::new(
            &pool,
            git,
            vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
            json!({ "companion": true, "maxParallelItems": par, "spendIn": { "Implement:A": 19_500 } }),
        );
        let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
        let (id, _) = manager
            .create_and_run(&cfg, &specs(&["Implement", "QA"]), |_| {})
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        // ponytail: with lanes, B's start can race A's spend; whichever pause
        // lands first names the run. A's own exhaustion is pinned by the
        // stage log and the budget_exhausted event below. Make the summary
        // deterministic in the walker if a client starts keying on it.
        let exhausted = "Explicit supervised goal token budget exhausted. Checkpoint preserved; update the goal budget to continue.";
        let reserved =
            "Explicit supervised goal token budget is reserved or exhausted; checkpoint preserved.";
        assert_eq!(o.status, "paused", "{label}: {}", o.summary);
        assert!(
            o.summary == exhausted || (lanes && o.summary == reserved),
            "{label}: {}",
            o.summary
        );
        let ran: Vec<String> = manager
            .effects()
            .log
            .lock()
            .unwrap()
            .stage_caps
            .iter()
            .map(|c| c.0.clone())
            .collect();
        assert!(
            ran.contains(&"Implement:A".to_owned()) && !ran.contains(&"QA:A".to_owned()),
            "{label}: {ran:?}"
        );
        let logged: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM run_events WHERE subject = 'pipeline' AND event = 'budget_exhausted' AND subject_id = $1",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(logged >= 1, "{label}");

        // No explicit budget: the stage keeps its own cap; nothing is reserved.
        reset(&pool).await;
        supervise(&pool, None).await;
        let (_dir, git) = repo();
        let fx = Fx::new(
            &pool,
            git,
            vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
            json!({ "companion": true, "maxParallelItems": par }),
        );
        let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
        let (id, _) = manager
            .create_and_run(&cfg, &budgeted, |_| {})
            .await
            .unwrap();
        assert_eq!(outcome(&pool, &id).await.status, "completed", "{label}");
        for (stage, max, reserved) in manager.effects().log.lock().unwrap().stage_caps.clone() {
            let want = stage.starts_with("QA").then_some(2_000);
            assert_eq!((max, reserved), (want, None), "{label}: {stage}");
        }
    }
}

// Node's scheduling.ts reserves against a real workspace lock. Keep these
// database cases separate from walker scheduling so exact budget boundaries
// and competing reservations cannot hide behind scripted stage effects.
async fn reservation_pipeline(pool: &PgPool) -> String {
    sqlx::query_scalar(
        "INSERT INTO pipelines (root_agent_id, session_id, user_id, workspace_id, title, type, status, metadata)
         VALUES ('reservation-test', $1::uuid, $2::uuid, $3::uuid, 'budget', 'lanes', 'running', '{}')
         RETURNING id::text",
    )
    .bind(SESSION)
    .bind(USER)
    .bind(WORKSPACE)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn companion_reservation_boundaries_and_replacement() {
    use octipus_agent::companion_stage::{self, StageReservation};
    let (_pg, pool) = migrated().await;
    supervise(&pool, Some(1000)).await;
    let id = reservation_pipeline(&pool).await;
    for (budget, requested, expected) in [
        (Some(999), None, StageReservation::Exhausted),
        (Some(1000), None, StageReservation::Cap(1000)),
        (Some(1001), Some(1000), StageReservation::Cap(1000)),
        (Some(1000), Some(999), StageReservation::Wait),
        (Some(1000), Some(0), StageReservation::Wait),
        (Some(1000), Some(-1), StageReservation::Wait),
        (Some(1000), Some(i64::MIN), StageReservation::Wait),
        (
            Some(1_000_000_000),
            Some(i64::MAX),
            StageReservation::Cap(1_000_000_000),
        ),
        (None, Some(1000), StageReservation::None),
    ] {
        companion_stage::release(&pool, &id).await.unwrap();
        sqlx::query("UPDATE companion_goals SET token_budget = $1")
            .bind(budget)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            companion_stage::reserve(&pool, &id, requested)
                .await
                .unwrap(),
            expected,
            "budget={budget:?}, requested={requested:?}"
        );
        let stored: Option<i32> = sqlx::query_scalar(
            "SELECT tokens FROM companion_stage_reservations WHERE pipeline_id = $1::uuid",
        )
        .bind(&id)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(
            stored.map(i64::from),
            match expected {
                StageReservation::Cap(cap) => Some(cap),
                _ => None,
            }
        );
        assert_eq!(
            companion_stage::exhausted(&pool, &id).await.unwrap(),
            budget.is_some_and(|budget| budget < 1000)
        );
    }
    // Invalid stored caps are rejected by the same DB contract Node uses.
    for invalid in [0_i32, -1, 1_000_000_001, i32::MAX] {
        let error = sqlx::query("UPDATE companion_goals SET token_budget = $1")
            .bind(invalid)
            .execute(&pool)
            .await
            .unwrap_err();
        assert_eq!(
            error.as_database_error().unwrap().code().as_deref(),
            Some("23514")
        );
        let budget: Option<i32> = sqlx::query_scalar("SELECT token_budget FROM companion_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            budget, None,
            "failed writes must not replace the previous cap"
        );
    }
    sqlx::query("UPDATE companion_goals SET token_budget = 5000")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        companion_stage::reserve(&pool, &id, Some(4000))
            .await
            .unwrap(),
        StageReservation::Cap(4000)
    );
    assert_eq!(
        companion_stage::reserve(&pool, &id, Some(3000))
            .await
            .unwrap(),
        StageReservation::Cap(3000),
        "replacement excludes its own previous reservation"
    );
    assert_eq!(
        companion_stage::reserve(&pool, &id, Some(999))
            .await
            .unwrap(),
        StageReservation::Wait
    );
    let held: i32 = sqlx::query_scalar(
        "SELECT tokens FROM companion_stage_reservations WHERE pipeline_id = $1::uuid",
    )
    .bind(&id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        held, 3000,
        "a refused replacement rolls back, matching Node"
    );
    companion_stage::release(&pool, &id).await.unwrap();
    companion_stage::release(&pool, &id).await.unwrap();
}

#[tokio::test]
async fn companion_reservation_concurrent_pipelines_share_budget() {
    use octipus_agent::companion_stage::{self, StageReservation};
    let (_pg, pool) = migrated().await;
    supervise(&pool, Some(10000)).await;
    let first = reservation_pipeline(&pool).await;
    let second = reservation_pipeline(&pool).await;
    let (a, b) = tokio::join!(
        companion_stage::reserve(&pool, &first, Some(7000)),
        companion_stage::reserve(&pool, &second, Some(7000)),
    );
    let mut caps = [a.unwrap(), b.unwrap()].map(|r| match r {
        StageReservation::Cap(cap) => cap,
        other => panic!("expected both reservations, got {other:?}"),
    });
    caps.sort_unstable();
    assert_eq!(
        caps,
        [3000, 7000],
        "workspace lock prevents over-reservation"
    );
    let total: i64 =
        sqlx::query_scalar("SELECT sum(tokens)::bigint FROM companion_stage_reservations")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(total, 10000);
    companion_stage::release(&pool, &first).await.unwrap();
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM companion_stage_reservations WHERE pipeline_id = $1::uuid",
    )
    .bind(&second)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining, 1, "release is pipeline-scoped");
    companion_stage::release(&pool, &second).await.unwrap();

    let started = Instant::now();
    for _ in 0..50 {
        assert_eq!(
            companion_stage::reserve(&pool, &first, Some(1000))
                .await
                .unwrap(),
            StageReservation::Cap(1000)
        );
        companion_stage::release(&pool, &first).await.unwrap();
    }
    eprintln!(
        "50 isolated reserve/release transactions: {:?} (observational)",
        started.elapsed()
    );
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM companion_stage_reservations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn companion_reservation_rechecks_live_ownership_and_scope() {
    use octipus_agent::companion_stage::{self, StageReservation};
    let (_pg, pool) = migrated().await;
    supervise(&pool, Some(10000)).await;
    let id = reservation_pipeline(&pool).await;
    let other = reservation_pipeline(&pool).await;
    for change in [
        "UPDATE companion_session_links SET active = false",
        "UPDATE companion_session_links SET ownership = 'observer'",
        "UPDATE companion_session_links SET session_id = '00000000-0000-4000-8000-0000000000d8'",
        "UPDATE companion_goals SET state = 'completed'",
        "UPDATE pipelines SET workspace_id = NULL",
    ] {
        sqlx::query("UPDATE companion_session_links SET active = true, ownership = 'owner', session_id = $1::uuid")
            .bind(SESSION).execute(&pool).await.unwrap();
        sqlx::query("UPDATE companion_goals SET state = 'active'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE pipelines SET workspace_id = $1::uuid")
            .bind(WORKSPACE)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            companion_stage::reserve(&pool, &id, Some(1000))
                .await
                .unwrap(),
            StageReservation::Cap(1000)
        );
        companion_stage::release(&pool, &id).await.unwrap();
        sqlx::raw_sql(change).execute(&pool).await.unwrap();
        assert_eq!(
            companion_stage::reserve(&pool, &id, Some(1000))
                .await
                .unwrap(),
            StageReservation::None,
            "{change}"
        );
        assert!(
            !companion_stage::exhausted(&pool, &id).await.unwrap(),
            "{change}"
        );
    }
    sqlx::query("UPDATE pipelines SET workspace_id = $1::uuid")
        .bind(WORKSPACE)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE companion_session_links SET pipeline_id = $1::uuid")
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        companion_stage::reserve(&pool, &other, Some(1000))
            .await
            .unwrap(),
        StageReservation::None,
        "pipeline-bound ownership cannot cross pipelines"
    );
    assert_eq!(
        companion_stage::reserve(&pool, &id, Some(1000))
            .await
            .unwrap(),
        StageReservation::Cap(1000)
    );
    companion_stage::release(&pool, &id).await.unwrap();
}

/// Legacy JSON numbers are floored and clamped once. Invalid JSON shapes
/// must leave the column intact and must still lose the legacy key.
#[tokio::test]
async fn qa_legacy_lane_count_boundaries_and_invalid_shapes() {
    let (_pg, pool) = migrated().await;
    for (legacy, expected) in [
        (json!(-100), 1),
        (json!(0), 1),
        (json!(1.99), 1),
        (json!(2.99), 2),
        (json!(32), 32),
        (json!(1e30), 32),
        (json!("3"), 1),
        (Value::Null, 1),
        (json!(false), 1),
        (json!([]), 1),
        (json!({ "value": 3 }), 1),
    ] {
        let (_dir, git) = repo();
        let (_manager, id) = walk(
            &pool,
            git,
            vec![item("A", lane(&["a.txt"]))],
            json!({ "legacyMaxParallelItems": legacy }),
            &["Implement", "QA"],
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "legacy={legacy}: {}", o.summary);
        let column: i32 =
            sqlx::query_scalar("SELECT max_parallel_items FROM pipelines WHERE id = $1::uuid")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(column, expected, "legacy={legacy}");
        assert!(o.meta.get("maxParallelItems").is_none(), "legacy={legacy}");
        assert_eq!(o.items["A"], "done", "legacy={legacy}");
    }
}

/// A stale metadata lane map cannot suppress real plan items or be
/// overwritten as lanes transition through running, gating and done.
#[tokio::test]
async fn qa_lane_column_ignores_stale_metadata_lane_map() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    // Keyed by the real item ids: A looks merged, B looks blocked mid-walk.
    let stale = json!({
        "A": { "state": "done", "mergeState": "merged", "serial": true },
        "B": { "state": "blocked", "walk": { "invalid": true }, "queueReason": "stale" },
        "orphan": { "state": "running", "walk": { "invalid": true } }
    });
    let (manager, id) = walk(
        &pool,
        git,
        vec![item("A", lane(&["a.txt"])), item("B", lane(&["b.txt"]))],
        json!({ "maxParallelItems": 2, "staleLanes": stale }),
        &["Implement", "QA"],
    )
    .await;
    let o = outcome(&pool, &id).await;
    assert_eq!(o.status, "completed", "{}", o.summary);
    let lanes = &o.meta["lanes"];
    assert_eq!(lanes[item_id(&o, "A")], stale["A"], "{lanes}");
    assert_eq!(lanes[item_id(&o, "B")], stale["B"], "{lanes}");
    assert_eq!(lanes["orphan"], stale["orphan"], "{lanes}");
    for title in ["A", "B"] {
        assert!(o.history.contains(&format!("started:{title}")));
        assert!(o.history.contains(&format!("merged:{title}")));
        let lane = &o.lanes[title];
        assert_eq!(lane["state"], "done");
        assert_eq!(lane["mergeState"], "merged");
        assert!(lane["updatedAt"].is_string());
        assert!(lane.get("walk").is_none());
        assert!(lane.get("queueReason").is_none());
        assert_eq!(
            manager.effects().log.lock().unwrap().implement_inputs[title].len(),
            1
        );
    }
}

/// Observational scheduling benchmark: deterministic inputs and checksum,
/// with no machine-speed threshold that could make CI flaky.
#[test]
fn qa_overlap_table_benchmark() {
    use octipus_agent::pipeline_lanes::touches_overlap;
    let table: Value =
        serde_json::from_str(&std::fs::read_to_string(touches_fixture()).unwrap()).unwrap();
    let pairs = table["overlap"].as_array().unwrap();
    // Node's answers, less the pairs #41 proves disjoint.
    let expected = pairs
        .iter()
        .filter(|v| {
            let (a, b) = (v["a"].as_str().unwrap(), v["b"].as_str().unwrap());
            v["overlap"].as_bool().unwrap_or(true) && !wildcard_deviation(a, b)
        })
        .count()
        + pairs
            .iter()
            .filter(|v| {
                let (a, b) = (v["a"].as_str().unwrap(), v["b"].as_str().unwrap());
                v["overlap"].as_bool().unwrap_or(true)
                    && wildcard_deviation(a, b)
                    && touches_overlap(a, b)
            })
            .count();
    let start = Instant::now();
    for _ in 0..5 {
        let actual = pairs
            .iter()
            .filter(|v| {
                touches_overlap(
                    std::hint::black_box(v["a"].as_str().unwrap()),
                    std::hint::black_box(v["b"].as_str().unwrap()),
                )
            })
            .count();
        assert_eq!(actual, expected);
    }
    eprintln!(
        "{} overlap checks: {:?} (observational)",
        pairs.len() * 5,
        start.elapsed()
    );
}

fn limited(title: &'static str) -> Item {
    Item {
        quota_once: true,
        ..item(title, lane(&[title]))
    }
}

/// Runs `items` through Implement and QA and returns where the run stopped.
async fn limit_run(items: Vec<Item>, meta: Value) -> (Pg, tempfile::TempDir, PgPool, Outcome) {
    let (pg, pool) = migrated().await;
    let (dir, git) = repo();
    let (_manager, id) = walk(&pool, git, items, meta, &["Implement", "QA"]).await;
    let o = outcome(&pool, &id).await;
    (pg, dir, pool, o)
}

/// Has the Review stage ask for sign-off (a looped stage other than the first
/// takes none from its spec).
async fn gate_review(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE FUNCTION gate_review() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN IF NEW.name = 'Review' THEN NEW.requires_approval := true; END IF; RETURN NEW; END $$;
         CREATE TRIGGER gate_review BEFORE INSERT ON pipeline_nodes FOR EACH ROW EXECUTE FUNCTION gate_review();",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// A usage limit alone: the run is armed to wake by itself, and the resume
/// finishes it without asking for the stage's sign-off a second time.
#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_wakes_the_run_and_keeps_the_stage_sign_off() {
    for parallel in [1, 3] {
        let (_pg, pool) = migrated().await;
        let (_dir, git) = repo();
        let items = vec![limited("A"), item("B", lane(&["B"]))];
        // The sign-off gate needs earlier output, so the limit hits Review.
        let meta = json!({ "maxParallelItems": parallel, "limitStage": "Review" });
        let fx = Fx::new(&pool, git, items, meta);
        let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
        gate_review(&pool).await;
        let stages = specs(&["Implement", "Review"]);
        let (id, _) = manager
            .create_and_run(&config(), &stages, |_| {})
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert!(
            o.summary.contains("It resumes by itself at"),
            "{}",
            o.summary
        );
        assert!(o.meta["resumeAfter"].is_string(), "{}", o.meta);
        assert_eq!(
            (&o.meta["quotaWait"], &o.meta["quotaWaits"]),
            (&json!(true), &json!(1))
        );
        let asked = manager.effects().log.lock().unwrap().step_asks.clone();
        let before = asked.get("A").copied().unwrap_or(0);
        assert_eq!(
            before, 1,
            "parallel {parallel}: signed off before the limit"
        );

        manager
            .resume(&config(), &id, &stages, None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let asked = manager.effects().log.lock().unwrap().step_asks.clone();
        assert_eq!(
            asked.get("A").copied().unwrap_or(0),
            before,
            "parallel {parallel}"
        );
        for key in ["resumeAfter", "quotaWait", "quotaWaits"] {
            assert!(o.meta.get(key).is_none(), "{key}: {}", o.meta);
        }
        assert_eq!(
            o.meta["quotaApproved"]
                .as_object()
                .map_or(0, serde_json::Map::len),
            0
        );
    }
}

/// Another item waits for a person: the run must not wake and ask them again,
/// whether its items run side by side or one at a time.
#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_beside_an_item_that_needs_a_person_waits_for_them() {
    for parallel in [1, 3] {
        let undecided = Item {
            undecided: true,
            ..item("B", lane(&["B"]))
        };
        let (_pg, _dir, _pool, o) = limit_run(
            vec![undecided, limited("A")],
            json!({ "maxParallelItems": parallel }),
        )
        .await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert!(
            o.meta.get("resumeAfter").is_none(),
            "parallel {parallel}: {}",
            o.meta
        );
        assert!(o.meta.get("quotaWait").is_none(), "{}", o.meta);
    }
}

/// A rewind of the limited item asks for the stage's sign-off again.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_after_a_usage_limit_is_signed_off_anew() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let meta = json!({ "maxParallelItems": 3, "limitStage": "Review" });
    let fx = Fx::new(&pool, git, vec![limited("A")], meta);
    let manager = Arc::new(PipelineManager::new(pool.clone(), fx));
    gate_review(&pool).await;
    let stages = specs(&["Implement", "Review"]);
    let (id, _) = manager
        .create_and_run(&config(), &stages, |_| {})
        .await
        .unwrap();
    let asks = || {
        let log = manager.effects().log.lock().unwrap();
        log.step_asks.get("A").copied().unwrap_or(0)
    };
    let before = asks();
    assert_eq!(before, 1, "the sign-off was given before the limit");
    let o = outcome(&pool, &id).await;
    manager
        .resume_target(&config(), &id, &stages, Some(&o.ids["A"]), Some("Review"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_mins(1), async {
        while outcome(&pool, &id).await.status != "completed" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the rewound run completes");
    assert_eq!(asks(), before + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_asked_during_the_limited_stage_outlasts_the_limit() {
    for parallel in [1, 3] {
        let held = Item {
            pause_on_quota: true,
            ..limited("A")
        };
        let (_pg, _dir, _pool, o) =
            limit_run(vec![held], json!({ "maxParallelItems": parallel })).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert!(
            o.meta.get("resumeAfter").is_none(),
            "parallel {parallel}: {}",
            o.meta
        );
        assert!(o.meta.get("quotaWait").is_none(), "{}", o.meta);
    }
}

/// A limit that never ends (an empty balance) stops being retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_is_not_retried_for_ever() {
    for parallel in [1, 3] {
        let (_pg, _dir, _pool, o) = limit_run(
            vec![limited("A")],
            json!({ "maxParallelItems": parallel, "waited": 200 }),
        )
        .await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert!(o.summary.contains("waited too often"), "{}", o.summary);
        assert!(o.meta.get("resumeAfter").is_none(), "{}", o.meta);
    }
}

/// A far deferral of one item does not postpone another item's limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_item_does_not_postpone_the_limit() {
    let deferred = Item {
        defer_once: true,
        ..item("B", lane(&["B"]))
    };
    let (_pg, _dir, _pool, o) = limit_run(
        vec![limited("A"), deferred],
        json!({ "maxParallelItems": 3 }),
    )
    .await;
    assert_eq!(o.status, "paused", "{}", o.summary);
    let due = o.meta["resumeAfter"].as_str().unwrap_or_default();
    assert!(!due.is_empty() && !due.starts_with("2099"), "{}", o.meta);
}
