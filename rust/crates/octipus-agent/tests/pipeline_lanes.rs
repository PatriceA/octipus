//! Parallel plan-item lanes (`docs/plans/parallel-pipeline-requirements.md`
//! R1–R8) through the real walker, on a throwaway Postgres (Docker, labelled
//! `octipus-rust-test=1`, removed on drop) and real git worktrees in a temp
//! directory. Stage workers are scripted; no model runs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::format_push_string,
    clippy::unnecessary_wraps
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Pg, repo_root};
use octipus_agent::pipeline::Stage;
use octipus_agent::pipeline_lanes::GitLanes;
use octipus_agent::pipeline_walk::{
    Answer, Ask, NodeRow, PipelineEffects, PipelineManager, RunConfig, StageResult, StageRun,
    StageSpec, Verdict,
};
use serde_json::{Value, json};
use sqlx::PgPool;

const USER: &str = "00000000-0000-4000-8000-0000000000b7";
const SESSION: &str = "00000000-0000-4000-8000-0000000000d7";
const QA_PASS: &str = "```json\n{\"passed\": true, \"issues\": [], \"feedback\": \"ok\"}\n```";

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
    /// `itemLanes` entry; `None` = no lane data. `dependsOn` names titles.
    lane: Option<Value>,
    /// Implement writes (or appends to) this file in its worktree.
    file: Option<&'static str>,
    append: bool,
    implement_ms: u64,
    /// Already done when the plan is made, with this many tokens spent.
    done_tokens: Option<i64>,
    /// The first Implement spawn is refused by the concurrency cap.
    at_capacity: bool,
}

#[derive(Default)]
struct Log {
    events: Vec<String>,
    active: HashSet<String>,
    peak: usize,
    /// Files each item saw in its worktree during Testing.
    seen: HashMap<String, Vec<String>>,
    asks: HashMap<String, usize>,
    implement_inputs: HashMap<String, Vec<String>>,
    capacity_refused: HashSet<String>,
}

struct Fx {
    pool: PgPool,
    git: GitLanes,
    items: Vec<Item>,
    meta: Value,
    log: Mutex<Log>,
    /// The item whose decision waits for the test.
    hold: Option<&'static str>,
    release: tokio::sync::Notify,
}

impl Fx {
    fn item(&self, title: &str) -> &Item {
        self.items.iter().find(|i| i.title == title).unwrap()
    }

    async fn plan(&self, pipeline: &str) {
        let mut ids = HashMap::new();
        for (n, i) in self.items.iter().enumerate() {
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
        let mut lanes = serde_json::Map::new();
        let mut tokens = serde_json::Map::new();
        for i in &self.items {
            if let Some(mut lane) = i.lane.clone() {
                if let Some(deps) = lane.get_mut("dependsOn").and_then(Value::as_array_mut) {
                    for d in deps {
                        *d = json!(ids[d.as_str().unwrap()]);
                    }
                }
                lanes.insert(ids[i.title].clone(), lane);
            }
            if let Some(t) = i.done_tokens {
                tokens.insert(ids[i.title].clone(), json!(t));
            }
        }
        let mut meta = self.meta.clone();
        meta["itemLanes"] = Value::Object(lanes);
        meta["tokensByItem"] = Value::Object(tokens);
        sqlx::query("UPDATE pipelines SET metadata = metadata || $2::jsonb WHERE id = $1::uuid")
            .bind(pipeline)
            .bind(meta.to_string())
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

fn reply(text: String) -> StageResult {
    StageResult::Reply {
        output: text.clone(),
        raw: text,
        tokens: 0,
    }
}

impl PipelineEffects for Fx {
    async fn run_stage(&self, run: StageRun) -> StageResult {
        if run.name == "Plan" {
            self.plan(&run.pipeline_id).await;
            return StageResult::Reply {
                output: "planned".into(),
                raw: "planned".into(),
                tokens: self.meta["planTokens"].as_i64().unwrap_or(0),
            };
        }
        let title = run.item.as_ref().unwrap().1.clone();
        let item = self.item(&title).clone();
        let cwd = run.cwd.clone().map(std::path::PathBuf::from);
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
                tokio::time::sleep(Duration::from_millis(item.implement_ms.max(30))).await;
                reply(format!("implemented {title}"))
            }
            "Testing" => {
                let mut files: Vec<String> = std::fs::read_dir(cwd.unwrap())
                    .unwrap()
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .filter(|f| f != ".git")
                    .collect();
                files.sort();
                self.log.lock().unwrap().seen.insert(title.clone(), files);
                reply(format!("tested {title}"))
            }
            "QA" => {
                let mut l = self.log.lock().unwrap();
                l.active.remove(&title);
                l.events.push(format!("qa:{title}"));
                reply(QA_PASS.into())
            }
            other => reply(format!("{other} {title}")),
        }
    }

    async fn gate_verdict(&self, reply: &str, _acceptance: &[String]) -> Verdict {
        Verdict {
            passed: reply.contains("\"passed\": true"),
            feedback: "scripted".into(),
            ..Verdict::default()
        }
    }

    async fn ask(&self, _pipeline_id: &str, ask: Ask) -> Answer {
        let Ask::Human { question, .. } = ask else {
            return Answer::default();
        };
        let title = self
            .items
            .iter()
            .map(|i| i.title)
            .find(|t| question.contains(&format!("implemented {t}")))
            .unwrap();
        *self
            .log
            .lock()
            .unwrap()
            .asks
            .entry(title.into())
            .or_default() += 1;
        if self.hold == Some(title) {
            self.release.notified().await;
        }
        Answer {
            approved: true,
            response: Some(format!("go {title}")),
            reason: None,
        }
    }

    async fn handoff(
        &self,
        from: &NodeRow,
        to: &NodeRow,
        _d: &str,
        _r: &str,
        output: &str,
    ) -> Value {
        json!({ "timestamp": "2026-11-30T10:00:00.000Z", "from": from.name, "to": to.name, "completedWork": output })
    }

    fn format_handoffs(&self, chain: &[Value]) -> String {
        chain
            .iter()
            .map(|h| h["completedWork"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn lanes(&self) -> Option<GitLanes> {
        Some(self.git.clone())
    }
}

async fn migrated() -> (Pg, PgPool) {
    let pg = Pg::start();
    let pool = PgPool::connect(&pg.url).await.unwrap();
    let migrations = octipus_db::read_migrations(&repo_root().join("src/db/migrations")).unwrap();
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
    }
}

struct Outcome {
    status: String,
    summary: String,
    items: HashMap<String, String>,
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
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT title, status::text FROM plan_items WHERE pipeline_id = $1::uuid")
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
        items: rows.into_iter().collect(),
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
    let fx = Fx {
        pool: pool.clone(),
        git,
        items,
        meta,
        log: Mutex::default(),
        hold: None,
        release: tokio::sync::Notify::new(),
    };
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
    assert_eq!(log.seen["Y"], ["shared.txt", "y.txt"]);
    assert!(repo_dir.join("x.txt").exists() && repo_dir.join("y.txt").exists());
    let worktrees = sh(&repo_dir, &["worktree", "list"]);
    assert_eq!(worktrees.lines().count(), 1, "{worktrees}");
    assert!(!orphan.exists());
}

/// R4: two items wrongly declared independent both append to one file. The
/// second merge conflicts; that item is requeued serially with the conflict
/// as evidence, redone on the new tip and merged green.
#[tokio::test]
async fn r4_conflicting_merge_is_requeued_serially_and_finishes_green() {
    let (_pg, pool) = migrated().await;
    let (_dir, git) = repo();
    let items = vec![
        Item {
            file: Some("shared.txt"),
            append: true,
            implement_ms: 30,
            ..item("A", lane(&["part-a"]))
        },
        Item {
            file: Some("shared.txt"),
            append: true,
            implement_ms: 200,
            ..item("B", lane(&["part-b"]))
        },
    ];
    let repo_dir = git.repo.clone();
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
    let h = &o.history;
    assert!(at(h, "merged:A") < at(h, "requeued_serially:B"), "{h:?}");
    assert!(at(h, "requeued_serially:B") < at(h, "merged:B"));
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
    let b_id = o.meta["lanes"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(_, l)| l["title"] == "B")
        .map(|(k, _)| k.clone())
        .unwrap();
    assert_eq!(o.meta["itemLanes"][&b_id]["parallel"], "serial");
    assert!(o.items.values().all(|s| s == "done"));
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        "base\nA\nB\n"
    );
    let log = manager.effects().log.lock().unwrap();
    let inputs = &log.implement_inputs["B"];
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
        pool: pool.clone(),
        git,
        items: vec![
            item("A", lane(&["a"])),
            item("B", lane(&["b"])),
            item("C", lane(&["c"])),
        ],
        meta: json!({ "maxParallelItems": 3 }),
        log: Mutex::default(),
        hold: Some("A"),
        release: tokio::sync::Notify::new(),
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
        assert!(o.meta.get("laneHistory").is_none() && o.meta.get("lanes").is_none());
        let log = manager.effects().log.lock().unwrap();
        assert_eq!(log.peak, 1);
        assert_eq!(log.events, ["start:A", "qa:A", "start:B", "qa:B"]);
    }
}
