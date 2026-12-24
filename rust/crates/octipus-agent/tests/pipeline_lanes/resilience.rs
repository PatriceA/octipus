//! Stage resilience and delivery on the serial and lane paths (KI-C W1d):
//! the lane fixture's effects with a scripted override for chosen stages.

use std::sync::atomic::{AtomicBool, Ordering};

use octipus_agent::pipeline_walk::FailureKind;

use super::*;

type Script = Box<dyn Fn(&StageRun, usize) -> Option<StageResult> + Send + Sync>;

/// [`Fx`] with a script that may answer a stage instead (`Stage:title`, the
/// n-th call of it), and a network probe.
pub(super) struct Rx {
    pub(super) fx: Fx,
    script: Script,
    pub(super) calls: Mutex<Vec<StageRun>>,
    pub(super) online: Arc<AtomicBool>,
}

impl Rx {
    pub(super) fn calls_of(&self, key: &str) -> Vec<StageRun> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|r| key_of(r) == key)
            .cloned()
            .collect()
    }
}

fn key_of(run: &StageRun) -> String {
    format!(
        "{}:{}",
        run.name,
        run.item.as_ref().map_or("", |i| i.1.as_str())
    )
}

impl PipelineEffects for Rx {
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
        self.fx.verify_command(run).await
    }
    async fn evidence_hooks_configured(&self) -> bool {
        self.fx.evidence_hooks_configured().await
    }
    async fn run_evidence_hooks(&self, request: EvidenceRequest) -> EvidenceRun {
        self.fx.run_evidence_hooks(request).await
    }
    async fn run_stage(&self, run: StageRun) -> StageResult {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(run.clone());
            calls.iter().filter(|r| key_of(r) == key_of(&run)).count()
        };
        if let Some(r) = (self.script)(&run, n) {
            return r;
        }
        self.fx.run_stage(run).await
    }
    async fn ask(&self, pipeline_id: &str, ask: Ask) -> Answer {
        self.fx.ask(pipeline_id, ask).await
    }
    async fn post_merge_gates(
        &self,
        pipeline_id: &str,
        cwd: &str,
        gates: Vec<VerifyRun>,
    ) -> Result<(), String> {
        self.fx.post_merge_gates(pipeline_id, cwd, gates).await
    }
    fn lanes(&self) -> Option<GitLanes> {
        self.fx.lanes()
    }
    /// A distinct head per stage completion, for the plan view (#20).
    async fn workspace_head(&self, _cwd: Option<&str>) -> Option<String> {
        Some(format!("c{}", self.calls.lock().unwrap().len()))
    }
    async fn network_probe(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }
    /// A stage's model is its `system_prompt`, which these stages do not
    /// otherwise use; empty resolves nothing.
    async fn stage_model(&self, run: &StageRun) -> serde_json::Map<String, Value> {
        let mut out = serde_json::Map::new();
        if !run.spec.system_prompt.is_empty() {
            out.insert("model".into(), json!(run.spec.system_prompt));
            out.insert(
                "modelName".into(),
                json!(format!("Model {}", run.spec.system_prompt)),
            );
        }
        out
    }
}

pub(super) async fn rwalk(
    pool: &PgPool,
    items: Vec<Item>,
    meta: Value,
    body: &[&str],
    online: Arc<AtomicBool>,
    script: Script,
) -> (Arc<PipelineManager<Rx>>, String, tempfile::TempDir) {
    rwalk_specs(pool, items, meta, &specs(body), online, script).await
}

pub(super) async fn rwalk_specs(
    pool: &PgPool,
    items: Vec<Item>,
    meta: Value,
    specs: &[StageSpec],
    online: Arc<AtomicBool>,
    script: Script,
) -> (Arc<PipelineManager<Rx>>, String, tempfile::TempDir) {
    let (dir, git) = repo();
    let rx = Rx {
        fx: Fx::new(pool, git, items, meta),
        script,
        calls: Mutex::default(),
        online,
    };
    let manager = Arc::new(PipelineManager::new(pool.clone(), rx));
    let (id, _) = manager
        .create_and_run(&config(), specs, |_| {})
        .await
        .unwrap();
    (manager, id, dir)
}

fn failed(kind: FailureKind, message: &str) -> StageResult {
    StageResult::Failed {
        message: message.into(),
        tokens: 0,
        kind,
    }
}

/// The first error of the one failing stage's attempt.
fn primary_error(o: &Outcome) -> String {
    let errors = o.meta["stageErrors"].as_object().unwrap();
    assert_eq!(errors.len(), 1, "{errors:?}");
    errors.values().next().unwrap()["primaryError"]
        .as_str()
        .unwrap()
        .to_owned()
}

const REFUSAL: &str =
    "This content was flagged for possible cybersecurity risk. Apply for Daybreak access.";

/// Known issue #12, serial and lane paths: a refusal is retried once on the
/// next provider and the stage completes there; the run never fails. When
/// every provider refuses, only the item pauses with the refusal quoted and
/// a sibling lane still completes.
#[tokio::test]
async fn provider_refusal_retries_on_the_next_provider_and_isolates_the_item_issue12() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let meta = json!({ "maxParallelItems": parallel });
        let script: Script = Box::new(|run, n| {
            (key_of(run) == "Implement:A" && n == 1).then(|| {
                failed(
                    FailureKind::Refusal {
                        provider: "cli/codex".into(),
                    },
                    REFUSAL,
                )
            })
        });
        let (m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            script,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let a = m.effects().calls_of("Implement:A");
        assert_eq!(a.len(), 2, "parallel {parallel}");
        assert!(a[0].excluded_providers.is_empty());
        assert_eq!(a[1].excluded_providers, ["cli/codex"]);
        assert_eq!(
            a[0].attempt_id, a[1].attempt_id,
            "same attempt, next provider"
        );
        assert_eq!(primary_error(&o), REFUSAL, "parallel {parallel}");

        // Every provider refuses A.
        let (_pg2, pool) = migrated().await;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let meta = json!({ "maxParallelItems": parallel });
        let script: Script = Box::new(|run, _| {
            (key_of(run) == "Implement:A").then(|| {
                failed(
                    FailureKind::Refusal {
                        provider: "cli/codex".into(),
                    },
                    REFUSAL,
                )
            })
        });
        let (m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            script,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_ne!(o.status, "failed", "parallel {parallel}: {}", o.summary);
        assert_eq!(m.effects().calls_of("Implement:A").len(), 2);
        assert_eq!(o.meta["providerRefusal"]["message"], REFUSAL);
        assert_ne!(o.items["A"], "done");
        if parallel == 1 {
            assert_eq!(o.status, "paused");
            assert!(o.summary.contains(REFUSAL), "{}", o.summary);
        } else {
            assert_eq!(o.items["B"], "done", "the sibling lane continues");
        }
    }
}

/// Known issue #26 (fake CLI provider whose login expired, backup
/// configured but quota-exhausted), serial and lane paths: the run pauses
/// with `auth_required` naming the primary and its remediation, the owner is
/// notified, no backup is spawned, and resuming after the login is restored
/// continues the same attempt on the same provider.
#[tokio::test]
async fn expired_cli_login_pauses_with_auth_required_and_resumes_the_attempt_issue26() {
    const LOGIN: &str = "Failed to authenticate: this login reached its time limit and cannot be renewed. Run claude auth login";
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let meta = json!({ "maxParallelItems": parallel,
            "stageProviders": { "backup": { "provider": "cli/gemini", "quota": "exhausted" } } });
        let script: Script = Box::new(|run, n| {
            (key_of(run) == "Implement:A" && n == 1).then(|| {
                let kind = octipus_agent::pipeline_walk::classify_failure(LOGIN, "cli/claude");
                failed(kind, LOGIN)
            })
        });
        let (m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            script,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "parallel {parallel}: {}", o.summary);
        assert!(o.summary.starts_with("auth_required"), "{}", o.summary);
        assert!(o.summary.contains("claude auth login"), "{}", o.summary);
        assert_eq!(o.meta["authRequired"]["reason"], "auth_required");
        assert_eq!(o.meta["authRequired"]["provider"], "cli/claude");
        assert_eq!(
            o.meta["stageErrors"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()["kind"],
            "auth_required"
        );
        let notices = m.effects().fx.log.lock().unwrap().notices.clone();
        assert!(
            notices
                .iter()
                .any(|(k, _, b)| k == "pipeline_auth_required" && b.contains("claude auth login")),
            "{notices:?}"
        );
        let first = m.effects().calls_of("Implement:A");
        assert_eq!(first.len(), 1, "no backup spawn");
        assert!(first[0].excluded_providers.is_empty());

        m.resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        assert!(o.meta.get("authRequired").is_none());
        let again = m.effects().calls_of("Implement:A");
        assert_eq!(again.len(), 2);
        assert_eq!(
            again[1].attempt_id, first[0].attempt_id,
            "parallel {parallel}: same attempt"
        );
        assert!(again[1].excluded_providers.is_empty(), "same provider");
    }
}

/// Known issue #36, serial and lane paths. A primary that fails with
/// `EAI_AGAIN` three times and then answers completes on the primary: no
/// provider is excluded (no failover), the lane is never blocked and the
/// first error is kept. Past the retry window the stage waits as
/// `waiting_for_network` and resumes on its own once the probe passes.
#[tokio::test]
async fn dns_outage_retries_the_primary_then_waits_for_the_network_issue36() {
    const DNS: &str = "getaddrinfo EAI_AGAIN api.anthropic.com";
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let meta = json!({ "maxParallelItems": parallel, "networkBackoffMs": 5 });
        let script: Script = Box::new(|run, n| {
            (key_of(run) == "Implement:A" && n <= 3).then(|| {
                failed(
                    octipus_agent::pipeline_walk::classify_failure(DNS, "claude"),
                    DNS,
                )
            })
        });
        let (m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            script,
        )
        .await;
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let a = m.effects().calls_of("Implement:A");
        assert_eq!(a.len(), 4);
        assert!(a.iter().all(|r| r.excluded_providers.is_empty()));
        assert!(
            !o.history.iter().any(|h| h == "blocked:A"),
            "{:?}",
            o.history
        );
        assert_eq!(primary_error(&o), DNS, "parallel {parallel}");

        // The outage outlasts the window.
        let (_pg2, pool) = migrated().await;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let meta = json!({ "maxParallelItems": parallel, "networkBackoffMs": 5,
            "networkRetryWindowMs": 30, "networkProbeMs": 10 });
        let online = Arc::new(AtomicBool::new(false));
        let up = Arc::clone(&online);
        let script: Script = Box::new(move |run, _| {
            (key_of(run) == "Implement:A" && !up.load(Ordering::SeqCst))
                .then(|| failed(FailureKind::Network, DNS))
        });
        let seen = Arc::new(Mutex::new(None::<(Value, Option<String>)>));
        let watcher = {
            let (pool, online, seen) = (pool.clone(), Arc::clone(&online), Arc::clone(&seen));
            tokio::spawn(async move {
                for _ in 0..2000 {
                    let row: Option<(String, Option<String>)> = sqlx::query_as(
                        "SELECT p.metadata->'waitingForNetwork' #>> '{}', i.lane->>'state'
                           FROM pipelines p JOIN plan_items i ON i.pipeline_id = p.id AND i.title = 'A'
                          WHERE p.metadata ? 'waitingForNetwork'",
                    )
                    .fetch_optional(&pool)
                    .await
                    .unwrap();
                    if let Some((w, state)) = row {
                        *seen.lock().unwrap() = Some((serde_json::from_str(&w).unwrap(), state));
                        online.store(true, Ordering::SeqCst);
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };
        let (_m, id, _dir) = rwalk(&pool, items, meta, &["Implement", "QA"], online, script).await;
        watcher.await.unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "parallel {parallel}: {}", o.summary);
        let (waiting, state) = seen
            .lock()
            .unwrap()
            .clone()
            .expect("never waited for the network");
        assert_eq!(waiting["error"], DNS);
        if parallel == 2 {
            assert_eq!(state.as_deref(), Some("waiting_for_network"));
        }
        assert!(o.meta.get("waitingForNetwork").is_none());
        assert!(
            !o.history
                .iter()
                .any(|h| h == "blocked:A" || h == "failed:A")
        );
    }
}

/// `pipeline_event` messages in the run's session: (content, metadata).
pub(super) async fn events(pool: &PgPool, id: &str, event: &str) -> Vec<(String, Value)> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT content, metadata::text FROM messages WHERE session_id = $1::uuid AND role = 'system'
           AND metadata->>'pipelineId' = $2 AND metadata->>'pipelineEvent' = $3 ORDER BY created_at",
    )
    .bind(SESSION)
    .bind(id)
    .bind(event)
    .fetch_all(pool)
    .await
    .unwrap()
    .into_iter()
    .map(|(c, m)| (c, serde_json::from_str(&m).unwrap()))
    .collect()
}

/// Known issue #1, serial and lane paths: nobody waits on the walk (no
/// parent turn), yet the session receives the completed, failed or paused
/// result with its summary, and a decision prompt is announced there too.
#[tokio::test]
async fn results_reach_the_session_without_a_waiting_parent_issue1() {
    for parallel in [1, 2] {
        for case in ["completed", "failed", "decision"] {
            let (_pg, pool) = migrated().await;
            let mut a = item("A", lane(&["a"]));
            a.decide = case == "decision";
            let items = vec![a, item("B", lane(&["b"]))];
            let meta = json!({ "maxParallelItems": parallel });
            let script: Script = Box::new(move |run, _| {
                (case == "failed" && key_of(run) == "Implement:A")
                    .then(|| failed(FailureKind::Other, "cargo test: 3 failed"))
            });
            let (m, id, _dir) = rwalk(
                &pool,
                items,
                meta,
                &["Implement", "QA"],
                Arc::default(),
                script,
            )
            .await;
            let o = outcome(&pool, &id).await;
            let posted = events(&pool, &id, "pipeline_result").await;
            assert_eq!(posted.len(), 1, "parallel {parallel} {case}: {posted:?}");
            let (content, meta) = &posted[0];
            assert_eq!(
                meta["status"],
                json!(o.status),
                "parallel {parallel} {case}"
            );
            assert!(content.contains(&o.summary), "{content} / {}", o.summary);
            assert!(content.contains("items done"), "{content}");
            let notices = m.effects().fx.log.lock().unwrap().notices.clone();
            let kind = format!(
                "pipeline_{}",
                if o.status == "completed" || o.status == "failed" {
                    o.status.as_str()
                } else {
                    "paused"
                }
            );
            assert!(notices.iter().any(|(k, _, _)| *k == kind), "{notices:?}");
            match case {
                "failed" if parallel == 1 => assert_eq!(o.status, "failed"),
                "decision" => {
                    let asked = events(&pool, &id, "awaiting_decision").await;
                    assert_eq!(asked.len(), 1, "parallel {parallel}");
                    assert!(asked[0].0.contains("Which way?"), "{}", asked[0].0);
                }
                _ => {}
            }
        }
    }
}

fn worked(text: &str, tokens: i64, calls: u32) -> StageResult {
    StageResult::Reply {
        output: text.into(),
        raw: text.into(),
        tokens,
        counters: StageCounters {
            model_calls: Some(calls),
            ..StageCounters::default()
        },
    }
}

/// Known issue #15, serial and lane paths. A coding stage that returns at
/// once with an object and no model turn is re-dispatched once (never
/// completed); a second idle run pauses only its item; a later stage that
/// finds nothing to test sends the item back to Implement. The run never
/// fails.
#[tokio::test]
async fn idle_stage_is_redispatched_and_nothing_to_test_returns_to_implement_issue15() {
    let mut body = specs(&["Implement", "Check"]);
    body[1].produces_artifacts = true;
    for parallel in [1, 2] {
        for case in ["once", "always", "nothing"] {
            let (_pg, pool) = migrated().await;
            let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
            let meta = json!({ "maxParallelItems": parallel });
            let script: Script = Box::new(move |run, n| match (key_of(run).as_str(), case) {
                ("Implement:A", "once") if n == 1 => Some(worked("{\"status\":\"ok\"}", 0, 0)),
                ("Implement:A", "always") => Some(worked("{\"status\":\"ok\"}", 0, 0)),
                ("Implement:A", _) => Some(worked("implemented A", 120, 2)),
                ("Check:A", "nothing") if n == 1 => Some(reply(
                    "Nothing to test: implementation still absent at afe3c590; working tree clean."
                        .into(),
                )),
                _ => None,
            });
            let (m, id, _dir) =
                rwalk_specs(&pool, items, meta, &body, Arc::default(), script).await;
            let o = outcome(&pool, &id).await;
            let label = format!("parallel {parallel} {case}");
            assert_ne!(o.status, "failed", "{label}: {}", o.summary);
            let implement = m.effects().calls_of("Implement:A");
            match case {
                "once" => {
                    assert_eq!(o.status, "completed", "{label}: {}", o.summary);
                    assert_eq!(implement.len(), 2, "{label}");
                    assert!(implement[1].input.contains("WITHOUT A MODEL TURN"));
                    assert_eq!(implement[0].attempt_id, implement[1].attempt_id);
                }
                "always" => {
                    assert_eq!(implement.len(), 2, "{label}: re-dispatched once");
                    assert_ne!(o.items["A"], "done");
                    assert_eq!(o.meta["idleStage"]["output"], "{\"status\":\"ok\"}");
                    if parallel == 2 {
                        assert_eq!(o.items["B"], "done", "{label}: the sibling continues");
                    } else {
                        assert_eq!(o.status, "paused");
                    }
                }
                _ => {
                    assert_eq!(o.status, "completed", "{label}: {}", o.summary);
                    assert_eq!(implement.len(), 2, "{label}");
                    assert_eq!(m.effects().calls_of("Check:A").len(), 2, "{label}");
                    assert!(
                        implement[1].input.contains("found nothing to test"),
                        "{}",
                        implement[1].input
                    );
                    assert_eq!(o.meta["nothingToTest"][&o.ids["A"]], 1);
                }
            }
        }
    }
}

/// Known issue #37, serial and lane paths: a read-only stage flagged for a
/// write keeps its verdict; once the coordinator accepts that retained
/// verdict, resuming advances the item on it without running the stage
/// again. (The content-based snapshot itself is pinned by
/// `octipus-tools` `git_snapshot_counts_content_and_commits_not_ignored_output_issue34_issue37`.)
#[tokio::test]
async fn accepted_retained_verdict_advances_without_rerunning_the_stage_issue37() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
        let meta = json!({ "maxParallelItems": parallel });
        let script: Script = Box::new(|run, n| {
            (key_of(run) == "QA:A" && n == 1).then(|| StageResult::Failed {
                message: "changed 1 file(s) in a read-only stage (conformance/coverage.json)"
                    .into(),
                tokens: 0,
                kind: FailureKind::ReadOnly {
                    report: QA_PASS.into(),
                },
            })
        });
        let (m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            script,
        )
        .await;
        let o = outcome(&pool, &id).await;
        let label = format!("parallel {parallel}");
        assert_ne!(o.items["A"], "done", "{label}");
        assert!(o.meta["readOnlyViolation"]["report"].is_string(), "{label}");
        assert!(
            octipus_agent::pipeline_walk::accept_retained_verdict(&pool, &id, USER)
                .await
                .unwrap()
        );
        assert!(
            !octipus_agent::pipeline_walk::accept_retained_verdict(&pool, &id, USER)
                .await
                .unwrap(),
            "{label}: nothing left to accept"
        );
        m.resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{label}: {}", o.summary);
        assert_eq!(o.items["A"], "done", "{label}");
        assert_eq!(m.effects().calls_of("QA:A").len(), 1, "{label}: no rerun");
        assert_eq!(o.meta["lastRetainedVerdict"]["acceptedBy"], USER);
        assert!(o.meta.get("retainedVerdict").is_none());
    }
}

/// Known issue #17 (combined), serial and lane paths: a standing run
/// decision, a stage note about the decided matter and a coordinator item
/// edit made while the run is paused. The run never asks, the resumed brief
/// carries the decision and the edit's evidence, and a decision scoped to
/// another stage stays out of it.
#[tokio::test]
async fn standing_approval_note_and_item_edit_before_resume_issue17() {
    const EVIDENCE: &str = "Detail now tracks upstream PR #596, opened under the standing approval";
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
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
        let script: Script = Box::new(|run, n| {
            (key_of(run) == "QA:A" && n == 1).then(|| {
                failed(
                    FailureKind::Auth {
                        provider: "cli/claude".into(),
                        remediation: "claude auth login".into(),
                    },
                    "Failed to authenticate",
                )
            })
        });
        let (m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            script,
        )
        .await;
        let label = format!("parallel {parallel}");
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "paused", "{label}: {}", o.summary);
        octipus_agent::pipeline_walk::record_run_decision(
            &pool,
            &id,
            "Never deploy",
            Some("stage:Check"),
            USER,
        )
        .await
        .unwrap();
        let edit = json!([{ "update": [{ "id": o.ids["A"], "detail": "track upstream PR #596" }],
            "evidence": EVIDENCE }]);
        sqlx::query("UPDATE pipelines SET metadata = metadata || jsonb_build_object('pendingItemEdits', $2::jsonb) WHERE id = $1::uuid")
            .bind(&id)
            .bind(edit.to_string())
            .execute(&pool)
            .await
            .unwrap();
        m.resume(&config(), &id, &specs(&["Implement", "QA"]), None, false)
            .await
            .unwrap();
        let o = outcome(&pool, &id).await;
        assert_eq!(o.status, "completed", "{label}: {}", o.summary);
        let log = m.effects().fx.log.lock().unwrap();
        assert!(log.asks.is_empty() && log.decision_asks == 0, "{label}");
        drop(log);
        let qa = m.effects().calls_of("QA:A");
        let brief = &qa.last().unwrap().input;
        assert!(
            brief.contains("Upstream PRs are authorized"),
            "{label}: {brief}"
        );
        assert!(
            brief.contains("COORDINATOR EDITS OF THIS ITEM") && brief.contains(EVIDENCE),
            "{label}: {brief}"
        );
        assert!(
            !brief.contains("Never deploy"),
            "{label}: scoped to another stage"
        );
        assert!(
            o.meta.get("pendingDecision").is_none_or(Value::is_null),
            "{label}"
        );
    }
}

/// Known issue #20, serial and lane paths: a stage adds an item and another
/// splits its item (skips it and adds its replacement). The live plan view
/// lists every item with its state, commit and tokens and the right totals,
/// with no coordinator call.
#[tokio::test]
async fn plan_view_follows_added_and_split_items_issue20() {
    for parallel in [1, 2] {
        let (_pg, pool) = migrated().await;
        let items = vec![
            Item {
                queue_add: Some("D"),
                ..item("A", lane(&["a"]))
            },
            item("B", lane(&["b"])),
            Item {
                queue_add: Some("C2"),
                skip_self: true,
                ..item("C", lane(&["c"]))
            },
            Item {
                queued: true,
                ..item("D", lane(&["d"]))
            },
            Item {
                queued: true,
                ..item("C2", lane(&["c2"]))
            },
        ];
        let meta = json!({ "maxParallelItems": parallel });
        let (_m, id, _dir) = rwalk(
            &pool,
            items,
            meta,
            &["Implement", "QA"],
            Arc::default(),
            Box::new(|_, _| None),
        )
        .await;
        let o = outcome(&pool, &id).await;
        let label = format!("parallel {parallel}");
        assert_eq!(o.status, "completed", "{label}: {}", o.summary);
        let view = octipus_agent::work_plan::load_plan_view(&pool, &id)
            .await
            .unwrap();
        let listed: Vec<(&str, &str)> = view["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| (i["title"].as_str().unwrap(), i["status"].as_str().unwrap()))
            .collect();
        let mut sorted = listed.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            [
                ("A", "done"),
                ("B", "done"),
                ("C", "skipped"),
                ("C2", "done"),
                ("D", "done")
            ],
            "{label}"
        );
        assert_eq!(view["totals"]["total"], 5);
        assert_eq!(view["totals"]["done"], 4);
        assert_eq!(view["totals"]["skipped"], 1);
        for i in view["items"].as_array().unwrap() {
            if i["status"] == "done" {
                assert!(
                    i["commit"].as_str().is_some_and(|c| c.starts_with('c')),
                    "{label}: {i}"
                );
            }
        }
    }
}

/// Known issue #19, serial and lane paths. Every stage's usage is recorded
/// by token class with its cost, per item and per run; the report adds the
/// coordinating session's own spend; a money cap pauses before more work
/// and an explicit "none" policy never pauses.
#[tokio::test]
async fn budget_reports_classes_cost_and_coordinator_spend_issue19() {
    use octipus_agent::pipeline_budget::{POOL_SCOPE, TokenClasses, budget_report};
    let used = TokenClasses {
        input: 100,
        cache_write: 10,
        cache_read: 1000,
        output: 20,
        cost: 0.25,
    };
    for parallel in [1, 2] {
        for case in ["report", "money", "none"] {
            let label = format!("parallel {parallel} {case}");
            let (_pg, pool) = migrated().await;
            let items = vec![item("A", lane(&["a"])), item("B", lane(&["b"]))];
            let meta = match case {
                "money" => {
                    // Serial work checks the cap after an item. A lane checks
                    // after each stage, so charge one full cap per stage there.
                    let cap = if parallel == 1 {
                        2.0 * used.cost
                    } else {
                        used.cost
                    };
                    json!({ "maxParallelItems": parallel, "budgetMode": "money", "costBudget": cap })
                }
                "none" => {
                    json!({ "maxParallelItems": parallel, "budgetMode": "none", "tokenBudget": 0 })
                }
                _ => json!({ "maxParallelItems": parallel }),
            };
            let script: Script = Box::new(move |run, _| {
                run.item.as_ref()?;
                let text = if run.name == "QA" {
                    QA_PASS.to_owned()
                } else {
                    format!("done {}", key_of(run))
                };
                Some(StageResult::Reply {
                    output: text.clone(),
                    raw: text,
                    tokens: used.billable(),
                    counters: StageCounters {
                        model_calls: Some(1),
                        usage: Some(used),
                        ..StageCounters::default()
                    },
                })
            });
            let (m, id, _dir) = rwalk(
                &pool,
                items,
                meta,
                &["Implement", "QA"],
                Arc::default(),
                script,
            )
            .await;
            let o = outcome(&pool, &id).await;
            if case == "money" {
                assert_eq!(o.status, "paused", "{label}: {}", o.summary);
                assert!(o.summary.contains("cost cap"), "{label}: {}", o.summary);
                let calls = m.effects().calls.lock().unwrap();
                let item_stages: Vec<_> = calls
                    .iter()
                    .filter(|run| run.item.is_some())
                    .map(|run| run.name.as_str())
                    .collect();
                if parallel == 1 {
                    assert_eq!(item_stages, ["Implement", "QA"], "{label}");
                } else {
                    // A sibling Implement may start before the first charge,
                    // but neither lane may start QA after its own charge.
                    assert!(
                        matches!(
                            item_stages.as_slice(),
                            ["Implement"] | ["Implement", "Implement"]
                        ),
                        "{label}: {item_stages:?} ran after the cap"
                    );
                }
                continue;
            }
            assert_eq!(o.status, "completed", "{label}: {}", o.summary);
            sqlx::query(
                "INSERT INTO cost_log (user_id, session_id, agent_id, model_name, input_tokens, output_tokens, total_cost, cache_creation_tokens, cached_input_tokens)
                 VALUES ($1::uuid, $2::uuid, 'coordinator', 'm', 5000, 300, 2.5, 0, 0),
                        ($1::uuid, $2::uuid, 'workers', 'm', 400, 80, 1.0, 40, 4000)",
            )
            .bind(USER)
            .bind(SESSION)
            .execute(&pool)
            .await
            .unwrap();
            // The session's log holds the stage workers' rows too (as in
            // production); the coordinator's share is the remainder.
            let r = budget_report(&pool, &id).await.unwrap();
            assert_eq!(r["scope"], POOL_SCOPE, "{label}");
            assert_eq!(r["mode"], if case == "none" { "none" } else { "tokens" });
            for key in ["A", "B"] {
                let i = &r["byItem"][o.ids[key].as_str()];
                assert_eq!(i["input"], 200, "{label}: {i}");
                assert_eq!(i["cacheRead"], 2000, "{label}: {i}");
                assert_eq!(i["billable"], 260, "{label}: {i}");
            }
            assert_eq!(r["run"]["output"], 80, "{label}");
            assert!((r["run"]["cost"].as_f64().unwrap() - 1.0).abs() < 1e-9);
            assert_eq!(r["coordinatorSession"]["input"], 5000, "{label}: {r}");
            assert!((r["coordinatorSession"]["cost"].as_f64().unwrap() - 2.5).abs() < 1e-6);
        }
    }
}

/// The first reviewer or QA stage on a builder's model posts one notice per
/// run, on both paths and for any number of items; other models post none.
#[tokio::test]
async fn a_review_on_the_builders_model_is_announced_once() {
    // Implement, Review and QA models, and the stage the notice names.
    let cases = [
        (["a", "a", "a"], Some("Review")),
        (["a", "b", "a"], Some("QA")),
        (["a", "b", "b"], None),
        (["", "", ""], None),
    ];
    for parallel in [1, 2] {
        for (models, named) in cases {
            let (_pg, pool) = migrated().await;
            let mut stages = specs(&["Implement", "Review", "QA"]);
            for (s, model) in stages[1..].iter_mut().zip(models) {
                s.system_prompt = model.into();
            }
            stages[1].produces_artifacts = true;
            stages[2].role = "review".into();
            let (_m, id, _dir) = rwalk_specs(
                &pool,
                vec![item("A", lane(&["a"])), item("B", lane(&["b"]))],
                json!({ "maxParallelItems": parallel }),
                &stages,
                Arc::default(),
                Box::new(|run, _| {
                    // The verdict must name the stage that wrote the work.
                    (run.name == "QA").then(|| {
                        reply(
                            json!({ "passed": true, "issues": [], "feedback": "Implement is ok",
                                    "whatIDidNotCheck": ["load"], "confidence": "high" })
                            .to_string(),
                        )
                    })
                }),
            )
            .await;
            let o = outcome(&pool, &id).await;
            assert_eq!(
                o.status, "completed",
                "parallel {parallel} {models:?}: {}",
                o.summary
            );
            let posted = events(&pool, &id, "qa_same_model").await;
            let Some(named) = named else {
                assert!(
                    posted.is_empty(),
                    "parallel {parallel} {models:?}: {posted:?}"
                );
                continue;
            };
            assert_eq!(
                posted.len(),
                1,
                "parallel {parallel} {models:?}: {posted:?}"
            );
            let text = &posted[0].0;
            assert!(text.starts_with(&format!("**{named}** ")), "{text}");
            assert!(text.contains("(Model a)"), "{text}");
        }
    }
}

/// Two lanes run the same stages. B completes Implement while A records the
/// model of Review; it must not write back the entries from before that.
#[tokio::test]
async fn parallel_lanes_keep_each_others_stage_models() {
    let (_pg, pool) = migrated().await;
    // Recording a stage's first model takes long enough to overlap.
    sqlx::raw_sql(
        "CREATE TABLE lost (entry text);
         CREATE FUNCTION slow_entry() RETURNS trigger LANGUAGE plpgsql AS $$
         DECLARE
           before jsonb := COALESCE(OLD.metadata->'stageProviders', '{}');
           after jsonb := COALESCE(NEW.metadata->'stageProviders', '{}');
         BEGIN
           IF before <> '{}' AND EXISTS (SELECT 1 FROM jsonb_object_keys(after) k WHERE NOT before ? k) THEN
             PERFORM pg_sleep(2);
           END IF;
           INSERT INTO lost SELECT k FROM jsonb_object_keys(before) k WHERE NOT after ? k;
           RETURN NEW;
         END $$;
         CREATE TRIGGER slow_entry BEFORE UPDATE ON pipelines
           FOR EACH ROW EXECUTE FUNCTION slow_entry();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut b = item("B", lane(&["b"]));
    b.implement_ms = 1000;
    let (_m, id, _dir) = rwalk_specs(
        &pool,
        vec![item("A", lane(&["a"])), b],
        json!({ "maxParallelItems": 2 }),
        &specs(&["Implement", "Review"]),
        Arc::default(),
        Box::new(|_, _| None),
    )
    .await;
    assert_eq!(outcome(&pool, &id).await.status, "completed");
    let lost: Vec<String> = sqlx::query_scalar("SELECT entry FROM lost")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(lost.is_empty(), "{lost:?}");
}
