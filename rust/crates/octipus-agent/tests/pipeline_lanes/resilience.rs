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
    fn evidence_hooks_configured(&self) -> bool {
        self.fx.evidence_hooks_configured()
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
    async fn post_merge_gates(&self, pipeline_id: &str, cwd: &str) -> Result<(), String> {
        self.fx.post_merge_gates(pipeline_id, cwd).await
    }
    fn lanes(&self) -> Option<GitLanes> {
        self.fx.lanes()
    }
    async fn network_probe(&self) -> bool {
        self.online.load(Ordering::SeqCst)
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
    let (dir, git) = repo();
    let rx = Rx {
        fx: Fx::new(pool, git, items, meta),
        script,
        calls: Mutex::default(),
        online,
    };
    let manager = Arc::new(PipelineManager::new(pool.clone(), rx));
    let (id, _) = manager
        .create_and_run(&config(), &specs(body), |_| {})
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
