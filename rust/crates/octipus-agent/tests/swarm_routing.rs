//! `spawn_child_routed` end to end with a fake provider: primary → backup
//! routing, the scorer gate passing, failing and being retried with its
//! feedback until the bound, cumulative billable spend of every attempt in
//! the parent's pool (also when the spawn is dropped mid-ladder), and
//! cancellation and quota stopping the ladder.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use octipus_agent::swarm::{
    Attempt, AttemptOutcome, BackupResolver, ChildError, ChildStatus, LevelDefaults, ModelChoice,
    Route, Routing, Scorer, SideEffectCounters, SpawnBrief, SpawnPolicy, SpawnReason, SpawnRequest,
    SwarmNode, effective_scorers, spawn_child_routed,
};
use octipus_models::{ClassifiedError, FailoverReason, RecoveryAction};

fn model(id: &str) -> ModelChoice {
    ModelChoice {
        model_id: id.to_owned(),
        name: format!("{id}-row"),
        from_workspace: false,
    }
}

/// The lane's backup binding, counting lookups.
struct Backup(Option<ModelChoice>, AtomicUsize);

impl BackupResolver for Backup {
    fn backup_for<'a>(
        &'a self,
        _lane: &'a str,
    ) -> BoxFuture<'a, Result<Option<ModelChoice>, octipus_models::workspace::ResolveError>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let b = self.0.clone();
        async move { Ok(b) }.boxed()
    }
}

fn routing<'a>(backup: &'a Backup, scorers: &[Scorer], retries: u32) -> Routing<'a> {
    Routing {
        model: model("primary"),
        route: Route::Primary,
        reason: SpawnReason::Normal,
        requested_model: "primary".to_owned(),
        lane: "build".to_owned(),
        allow_backup: true,
        backup: Some(backup),
        message: "Implement one change".to_owned(),
        contract_retries: retries,
        fork: None,
        scorers: effective_scorers(None, None, scorers),
        wants_file_evidence: false,
        scorer_host: None,
    }
}

fn contains(value: &str) -> Scorer {
    Scorer::Contains {
        value: value.to_owned(),
        on: None,
    }
}

/// One fake provider turn: what the attempt answers and spends.
#[derive(Clone)]
enum Turn {
    Answer(&'static str, u64),
    Fail(fn() -> ChildError, u64),
}

#[derive(Default)]
struct Log {
    /// (node id, model, route, message head) per worker run.
    runs: Vec<(String, String, Route, String)>,
}

fn provider() -> ChildError {
    ChildError::Classified(ClassifiedError::new(
        FailoverReason::RateLimit,
        RecoveryAction::RetryBackoff,
        "Rate limit reached",
    ))
}

fn provider_quota() -> ChildError {
    ChildError::Classified(ClassifiedError::new(
        FailoverReason::QuotaExhausted,
        RecoveryAction::FallbackProvider,
        "Quota exhausted for provider",
    ))
}

fn user_quota() -> ChildError {
    ChildError::Quota("Daily token quota exceeded".to_owned())
}

/// Runs `turns` in order (the last repeats), logging each run and reporting
/// its spend on the attempt's node.
fn fake(
    turns: Vec<Turn>,
    log: Arc<Mutex<Log>>,
    counters: Option<SideEffectCounters>,
) -> impl FnMut(Arc<SwarmNode>, &Attempt) -> BoxFuture<'static, AttemptOutcome> {
    move |node, attempt| {
        let mut l = log.lock().unwrap();
        let turn = turns[l.runs.len().min(turns.len() - 1)].clone();
        l.runs.push((
            node.id.clone(),
            attempt.model.model_id.clone(),
            attempt.route,
            attempt.message.chars().take(26).collect(),
        ));
        let counters = counters.clone();
        async move {
            let (result, spend) = match turn {
                Turn::Answer(text, spend) => (Ok(text.to_owned()), spend),
                Turn::Fail(err, spend) => (Err(err()), spend),
            };
            node.record_spend(node.own_spend() + spend);
            AttemptOutcome { result, counters }
        }
        .boxed()
    }
}

fn req() -> SpawnRequest {
    SpawnRequest {
        id: "child".to_owned(),
        role: "coding".to_owned(),
        task_brief: "Implement one change".to_owned(),
    }
}

fn charged(root: &SwarmNode) -> (u64, u32) {
    let b = root.budget();
    (b.child_tokens_used, b.fan_out_used)
}

/// Observational benchmark: no machine-dependent timing assertion.
#[tokio::test]
async fn benchmark_one_hundred_primary_gate_passes() {
    let started = std::time::Instant::now();
    for _ in 0..100 {
        let root = SwarmNode::root("root", "general", &LevelDefaults::default());
        let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
        let log = Arc::new(Mutex::new(Log::default()));
        let r = spawn_child_routed(
            &root,
            req(),
            &SpawnBrief::default(),
            &LevelDefaults::default(),
            SpawnPolicy::default(),
            routing(&backup, &[contains("PASS")], 2),
            fake(
                vec![Turn::Answer("PASS", 3)],
                Arc::clone(&log),
                Some(SideEffectCounters::default()),
            ),
        )
        .await
        .unwrap();
        assert_eq!(r.status, ChildStatus::Ok);
        assert_eq!(r.discarded_tokens, 0);
        assert_eq!(log.lock().unwrap().runs.len(), 1);
        assert_eq!(backup.1.load(Ordering::SeqCst), 0);
        assert_eq!(charged(&root), (3, 0));
    }
    eprintln!("100 primary gate passes: {:?}", started.elapsed());
}

#[tokio::test]
async fn zero_contract_retries_keeps_the_first_gate_failure() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 0),
        fake(
            vec![Turn::Answer("nope", 13), Turn::Answer("PASS", 17)],
            Arc::clone(&log),
            Some(SideEffectCounters::default()),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::ContractFailed);
    assert_eq!((r.used_tokens, r.discarded_tokens), (13, 0));
    assert_eq!(log.lock().unwrap().runs.len(), 1);
    assert_eq!(backup.1.load(Ordering::SeqCst), 0);
    assert_eq!(charged(&root), (13, 0));
}

#[tokio::test]
async fn disabled_backup_never_resolves_or_runs_after_provider_quota() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let mut plan = routing(&backup, &[], 2);
    plan.allow_backup = false;
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        plan,
        fake(
            vec![Turn::Fail(provider_quota, 19), Turn::Answer("done", 23)],
            Arc::clone(&log),
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::ProviderError);
    assert_eq!((r.used_tokens, r.discarded_tokens), (19, 0));
    assert_eq!(log.lock().unwrap().runs.len(), 1);
    assert_eq!(backup.1.load(Ordering::SeqCst), 0);
    assert_eq!(charged(&root), (19, 0));
}

/// A workspace's backup that nobody can use.
struct Unusable;

impl BackupResolver for Unusable {
    fn backup_for<'a>(
        &'a self,
        _lane: &'a str,
    ) -> BoxFuture<'a, Result<Option<ModelChoice>, octipus_models::workspace::ResolveError>> {
        async {
            Err(octipus_models::workspace::ResolveError::Workspace(
                "the backup 'gone' was removed".to_owned(),
            ))
        }
        .boxed()
    }
}

/// The parent reads why the failed child was not tried on the backup.
#[tokio::test]
async fn an_unusable_workspace_backup_is_named_in_the_result() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let none = Backup(None, AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let mut plan = routing(&none, &[], 0);
    plan.backup = Some(&Unusable);
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        plan,
        fake(vec![Turn::Fail(provider_quota, 1)], Arc::clone(&log), None),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::ProviderError);
    assert_eq!(log.lock().unwrap().runs.len(), 1);
    let notes = r.notes.unwrap();
    assert!(
        notes.ends_with("No backup attempt: the backup 'gone' was removed"),
        "{notes}"
    );
}

#[tokio::test]
async fn backup_gate_retry_stays_on_backup_and_charges_all_three_attempts() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 1),
        fake(
            vec![
                Turn::Fail(provider_quota, 11),
                Turn::Answer("nope", 29),
                Turn::Answer("PASS", 37),
            ],
            Arc::clone(&log),
            Some(SideEffectCounters::default()),
        ),
    )
    .await
    .unwrap();
    let runs = &log.lock().unwrap().runs;
    assert_eq!(runs.len(), 3);
    assert_eq!((runs[1].1.as_str(), runs[1].2), ("backup", Route::Backup));
    assert_eq!((runs[2].1.as_str(), runs[2].2), ("backup", Route::Backup));
    assert_ne!(runs[1].0, runs[2].0);
    assert_eq!(runs[2].3, "PREVIOUS ATTEMPT REJECTED.");
    assert_eq!(r.status, ChildStatus::Ok);
    assert_eq!((r.used_tokens, r.discarded_tokens), (37, 40));
    assert_eq!(r.receipt.unwrap().status, ChildStatus::Ok);
    assert_eq!(backup.1.load(Ordering::SeqCst), 1);
    assert_eq!(charged(&root), (77, 0));
}

#[tokio::test]
async fn unrelated_contract_retry_failure_keeps_gate_diagnosis_and_charges_spend() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 3),
        fake(
            vec![
                Turn::Answer("nope", 31),
                Turn::Fail(user_quota, 7),
                Turn::Answer("PASS", 41),
            ],
            Arc::clone(&log),
            Some(SideEffectCounters::default()),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::ContractFailed);
    assert_eq!((r.used_tokens, r.discarded_tokens), (31, 7));
    assert!(!r.scorer_outcome.unwrap().passed);
    assert_eq!(r.receipt.unwrap().status, ChildStatus::ContractFailed);
    assert_eq!(log.lock().unwrap().runs.len(), 2);
    assert_eq!(backup.1.load(Ordering::SeqCst), 0);
    assert_eq!(charged(&root), (38, 0));
}

#[tokio::test]
async fn provider_failure_moves_to_the_backup_and_charges_both() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let turns = vec![
        Turn::Fail(provider, 10),
        Turn::Fail(provider, 10),
        Turn::Answer("done", 30),
    ];
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[], 1),
        fake(turns, Arc::clone(&log), None),
    )
    .await
    .unwrap();
    let runs = &log.lock().unwrap().runs;
    // Same-node provider retry, then one attempt on a new node on the backup.
    let seen: Vec<_> = runs
        .iter()
        .map(|r| (r.0.as_str(), r.1.as_str(), r.2))
        .collect();
    assert_eq!(
        seen,
        [
            ("child", "primary", Route::Primary),
            ("child", "primary", Route::Primary),
            ("child-retry1", "backup", Route::Backup),
        ]
    );
    assert_eq!(r.status, ChildStatus::Ok);
    assert_eq!((r.used_tokens, r.discarded_tokens), (30, 20));
    assert!(
        r.notes
            .unwrap()
            .starts_with("Recovered after 1 failed attempt(s): provider_error")
    );
    assert_eq!(
        charged(&root),
        (50, 0),
        "every attempt's spend, slot released"
    );
    // CLI-like worker: no counters, so the receipt says so instead of zeros.
    assert_eq!(r.receipt.unwrap().unavailable.len(), 1);
}

#[tokio::test]
async fn scorer_failure_is_retried_with_feedback_and_can_pass() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(None, AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let turns = vec![Turn::Answer("nope", 100), Turn::Answer("PASS", 40)];
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 1),
        fake(turns, Arc::clone(&log), Some(SideEffectCounters::default())),
    )
    .await
    .unwrap();
    let runs = &log.lock().unwrap().runs;
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].3, "Implement one change");
    assert_eq!(runs[1].3, "PREVIOUS ATTEMPT REJECTED.");
    assert_eq!(r.status, ChildStatus::Ok);
    assert!(r.scorer_outcome.as_ref().unwrap().passed);
    assert_eq!((r.used_tokens, r.discarded_tokens), (40, 100));
    let notes = r.notes.unwrap();
    assert!(notes.contains("Recovered after 1 failed attempt(s): contract_failed: Scorer gate failed: contains(output): output does not contain \"PASS\""), "{notes}");
    assert_eq!(r.receipt.unwrap().status, ChildStatus::Ok);
    assert_eq!(
        backup.1.load(Ordering::SeqCst),
        0,
        "a gate failure never consults the backup"
    );
    assert_eq!(charged(&root), (140, 0));
}

#[tokio::test]
async fn retries_stop_at_the_bound_and_every_attempt_is_charged() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 2),
        fake(
            vec![Turn::Answer("nope", 100)],
            Arc::clone(&log),
            Some(SideEffectCounters::default()),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        log.lock().unwrap().runs.len(),
        3,
        "one attempt + two retries"
    );
    assert_eq!(r.status, ChildStatus::ContractFailed);
    assert_eq!(
        r.receipt.as_ref().unwrap().status,
        ChildStatus::ContractFailed
    );
    assert!(
        r.notes
            .unwrap()
            .contains("Still failing after 3 attempt(s)")
    );
    assert_eq!((r.used_tokens, r.discarded_tokens), (100, 200));
    assert_eq!(charged(&root), (300, 0));
}

#[tokio::test]
async fn a_total_tool_outage_fails_the_always_on_gate() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(None, AtomicUsize::new(0));
    let log = Arc::new(Mutex::new(Log::default()));
    let outage = SideEffectCounters {
        tool_errors: 3,
        by_name: BTreeMap::from([("spawn_child".to_owned(), 1)]),
        ..SideEffectCounters::default()
    };
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[], 0),
        fake(vec![Turn::Answer("confident prose", 10)], log, Some(outage)),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::ContractFailed);
    let f = &r.scorer_outcome.unwrap().failures[0];
    assert_eq!(f.scorer, "side_effect");
    assert!(
        f.reason
            .contains("every tool call failed (3 error(s), 0 succeeded)")
    );
}

#[tokio::test]
async fn user_quota_is_final_and_provider_quota_skips_the_same_node_retry() {
    for (err, expect_status, expect_models, lookups) in [
        (
            user_quota as fn() -> ChildError,
            ChildStatus::Budget,
            vec!["primary"],
            0,
        ),
        (
            provider_quota,
            ChildStatus::ProviderError,
            vec!["primary", "backup"],
            1,
        ),
    ] {
        let root = SwarmNode::root("root", "general", &LevelDefaults::default());
        let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
        let log = Arc::new(Mutex::new(Log::default()));
        let r = spawn_child_routed(
            &root,
            req(),
            &SpawnBrief::default(),
            &LevelDefaults::default(),
            SpawnPolicy::default(),
            routing(&backup, &[], 1),
            fake(vec![Turn::Fail(err, 10)], Arc::clone(&log), None),
        )
        .await
        .unwrap();
        let models: Vec<_> = log
            .lock()
            .unwrap()
            .runs
            .iter()
            .map(|r| r.1.clone())
            .collect();
        assert_eq!(
            (r.status, models),
            (
                expect_status,
                expect_models
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(backup.1.load(Ordering::SeqCst), lookups);
        let runs = u64::try_from(expect_models.len()).unwrap();
        assert_eq!(charged(&root), (10 * runs, 0));
    }
}

#[tokio::test]
async fn cancellation_stops_every_further_attempt() {
    // Cancelled while the first attempt runs: no crash retry, no backup, no
    // contract retry, and the spend of the stopped attempt is still charged.
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(Some(model("backup")), AtomicUsize::new(0));
    let runs = Arc::new(AtomicUsize::new(0));
    let (r2, root2) = (Arc::clone(&runs), Arc::clone(&root));
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 3),
        move |node: Arc<SwarmNode>, _: &Attempt| {
            r2.fetch_add(1, Ordering::SeqCst);
            let root = Arc::clone(&root2);
            async move {
                node.record_spend(25);
                root.cancel("user stopped");
                std::future::pending::<()>().await;
                AttemptOutcome {
                    result: Ok("never".to_owned()),
                    counters: None,
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::Cancelled);
    assert!(r.notes.unwrap().contains("user stopped"));
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(backup.1.load(Ordering::SeqCst), 0);
    assert_eq!(charged(&root), (25, 0));

    // Cancelled after a gate failure: the contract retry is not started.
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let log = Arc::new(Mutex::new(Log::default()));
    let mut inner = fake(
        vec![Turn::Answer("nope", 7)],
        Arc::clone(&log),
        Some(SideEffectCounters::default()),
    );
    let stopper = Arc::clone(&root);
    let r = spawn_child_routed(
        &root,
        req(),
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 3),
        move |node: Arc<SwarmNode>, a: &Attempt| {
            let run = inner(node, a);
            let stopper = Arc::clone(&stopper);
            async move {
                let out = run.await;
                stopper.cancel("user stopped");
                out
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(r.status, ChildStatus::ContractFailed);
    assert_eq!(log.lock().unwrap().runs.len(), 1);
    assert_eq!(charged(&root), (7, 0));
}

#[tokio::test]
async fn a_dropped_spawn_charges_every_attempt_that_ran() {
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    let backup = Backup(None, AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let (brief, defaults) = (SpawnBrief::default(), LevelDefaults::default());
    let spawn = spawn_child_routed(
        &root,
        req(),
        &brief,
        &defaults,
        SpawnPolicy::default(),
        routing(&backup, &[contains("PASS")], 2),
        move |node: Arc<SwarmNode>, _: &Attempt| {
            let n = c.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    node.record_spend(100);
                    return AttemptOutcome {
                        result: Ok("nope".to_owned()),
                        counters: None,
                    };
                }
                node.record_spend(50);
                std::future::pending::<()>().await;
                unreachable!()
            }
        },
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), spawn)
            .await
            .is_err()
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the contract retry was running"
    );
    assert_eq!(
        charged(&root),
        (150, 0),
        "both attempts charged, slot freed"
    );
}
