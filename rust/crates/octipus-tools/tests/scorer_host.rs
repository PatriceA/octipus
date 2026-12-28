//! `files_touched` through the real gate: the child's tree is snapshotted
//! once, before its first attempt, and every retry is measured against that
//! baseline (Node's `fsBaselines`), so a retry that only fixes its answer
//! still gets credit for the files an earlier attempt wrote.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures_util::FutureExt;
use octipus_agent::swarm::{
    AttemptOutcome, ChildStatus, LevelDefaults, ModelChoice, Route, Routing, Scorer, ScorerHost,
    SideEffectCounters, SpawnBrief, SpawnPolicy, SpawnReason, SpawnRequest, SwarmNode,
    effective_scorers, spawn_child_routed,
};
use octipus_tools::WorkspaceConfig;
use octipus_tools::permissions::Rules;
use octipus_tools::scorers::{ScorerScope, ScorerSettings, ToolScorerHost};
use octipus_tools::shell::ShellConfig;
use octipus_tools::shell::sandbox::SandboxMode;
use sqlx::PgPool;

fn host(tree: &str) -> ToolScorerHost {
    // Never connected: `files_touched` reads only the tree.
    let db = PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap();
    let settings = ScorerSettings {
        shell: ShellConfig {
            workspace: WorkspaceConfig {
                root_path: String::new(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: octipus_tools::heavy::HeavyLimits::default(),
        },
        flow_guard: true,
    };
    let scope = ScorerScope {
        tree_root: Some(tree.to_owned()),
        ..ScorerScope::default()
    };
    ToolScorerHost::new(
        db,
        Rules::defaults(),
        settings,
        scope,
        Arc::new(AtomicBool::new(false)),
    )
}

#[tokio::test]
async fn the_baseline_is_taken_once_and_measures_every_later_write() {
    let dir = tempfile::tempdir().unwrap();
    let h = host(dir.path().to_str().unwrap());
    // Asked before any baseline: nothing measured, never "no change".
    assert_eq!(h.files_touched().await, None);
    h.baseline().await;
    std::fs::write(dir.path().join("a.txt"), "a").unwrap();
    h.baseline().await;
    std::fs::write(dir.path().join("b.txt"), "b").unwrap();
    assert_eq!(h.files_touched().await, Some(2));
}

/// In a project, `file_exists` looks there first, and finds a file the app
/// kept in the workspace files by its absolute path.
#[tokio::test]
async fn a_file_kept_in_the_workspace_files_counts_in_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let user = "11111111-1111-4111-8111-111111111111";
    let files = base.join(format!("root/users/{user}/workspaces/default/files"));
    for (folder, name) in [
        (base.join("project"), "a.txt"),
        (files.join(".octipus"), "kept.txt"),
        (base.join("other"), "b.txt"),
    ] {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(name), "x").unwrap();
    }
    let settings = ScorerSettings {
        shell: ShellConfig {
            workspace: WorkspaceConfig {
                root_path: base.join("root").to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
            heavy: octipus_tools::heavy::HeavyLimits::default(),
        },
        flow_guard: true,
    };
    let mut scope = ScorerScope::default();
    scope.ctx.user_id = user.into();
    scope.ctx.project_path = Some(base.join("project").to_string_lossy().into_owned());
    let h = ToolScorerHost::new(
        PgPool::connect_lazy("postgres://nobody@127.0.0.1:1/none").unwrap(),
        Rules::defaults(),
        settings,
        scope,
        Arc::new(AtomicBool::new(false)),
    );
    let missing = async |path: &str| h.file_exists(path).await.is_some();
    assert!(!missing("a.txt").await);
    assert!(!missing(&files.join(".octipus/kept.txt").to_string_lossy()).await);
    assert!(missing(".octipus/kept.txt").await);
    assert!(missing(&base.join("other/b.txt").to_string_lossy()).await);
}

#[tokio::test]
async fn a_retry_is_judged_against_the_first_attempts_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().to_path_buf();
    let h = host(tree.to_str().unwrap());
    let root = SwarmNode::root("root", "general", &LevelDefaults::default());
    // The parent's own checks: the answer must say PASS and a file must
    // change. The counters see no file tool (the work went through a shell).
    let explicit = [
        Scorer::Contains {
            value: "PASS".into(),
            on: None,
        },
        Scorer::SideEffect {
            min_files_changed: Some(1),
            min_commands_run: None,
            max_tool_errors: None,
            require_working_tools: false,
        },
    ];
    let routing = Routing {
        model: ModelChoice {
            model_id: "primary".into(),
            name: "primary-row".into(),
            from_workspace: false,
        },
        route: Route::Primary,
        reason: SpawnReason::Normal,
        requested_model: "primary".into(),
        lane: "build".into(),
        allow_backup: false,
        backup: None,
        message: "Write out.txt".into(),
        contract_retries: 1,
        fork: None,
        scorers: effective_scorers(None, None, &explicit),
        wants_file_evidence: true,
        scorer_host: Some(&h),
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let r = spawn_child_routed(
        &root,
        SpawnRequest {
            id: "child".into(),
            role: "coding".into(),
            task_brief: "Write out.txt".into(),
        },
        &SpawnBrief::default(),
        &LevelDefaults::default(),
        SpawnPolicy::default(),
        routing,
        |_node, _attempt| {
            let n = runs.fetch_add(1, Ordering::SeqCst);
            let tree = tree.clone();
            // The first attempt writes the file but answers wrongly; the
            // retry only fixes its answer.
            if n == 0 {
                std::fs::write(tree.join("out.txt"), "work").unwrap();
            }
            async move {
                AttemptOutcome {
                    result: Ok(if n == 0 { "nope" } else { "PASS" }.to_owned()),
                    counters: Some(SideEffectCounters::default()),
                }
            }
            .boxed()
        },
    )
    .await
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    // Re-snapshotted per attempt, the retry would measure 0 changed files
    // and fail `minFilesChanged`.
    assert_eq!(r.status, ChildStatus::Ok, "notes: {:?}", r.notes);
}

#[tokio::test]
async fn concurrent_baselines_keep_original_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let h = host(dir.path().to_str().unwrap());
    tokio::join!(h.baseline(), h.baseline(), h.baseline());
    std::fs::write(dir.path().join("created.txt"), "first").unwrap();
    tokio::join!(h.baseline(), h.baseline());
    assert_eq!(h.files_touched().await, Some(1));
}

#[tokio::test]
async fn children_own_separate_baselines_in_the_same_tree() {
    let dir = tempfile::tempdir().unwrap();
    let first = host(dir.path().to_str().unwrap());
    let second = host(dir.path().to_str().unwrap());
    first.baseline().await;
    std::fs::write(dir.path().join("first.txt"), "first").unwrap();
    second.baseline().await;
    assert_eq!(first.files_touched().await, Some(1));
    assert_eq!(second.files_touched().await, Some(0));
    std::fs::write(dir.path().join("second.txt"), "second").unwrap();
    assert_eq!(first.files_touched().await, Some(2));
    assert_eq!(second.files_touched().await, Some(1));
}

#[tokio::test]
async fn missing_tree_baseline_counts_later_deliverables() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("later");
    let h = host(tree.to_str().unwrap());
    h.baseline().await;
    assert_eq!(h.files_touched().await, Some(0));
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("deliverable.whl"), "package").unwrap();
    h.baseline().await;
    assert_eq!(h.files_touched().await, Some(1));
}

#[tokio::test]
async fn deletions_count_but_cache_and_spill_writes_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old.txt");
    std::fs::write(&old, "old").unwrap();
    let h = host(dir.path().to_str().unwrap());
    h.baseline().await;
    std::fs::remove_file(old).unwrap();
    for rel in [
        "node_modules/cache.js",
        ".octipus/tool-output/result.txt",
        "pkg/__pycache__/x.pyc",
    ] {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "noise").unwrap();
    }
    assert_eq!(h.files_touched().await, Some(1));
}

#[tokio::test]
async fn an_invalid_initial_tree_never_becomes_trusted_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("not-a-directory");
    std::fs::write(&tree, "file").unwrap();
    let h = host(tree.to_str().unwrap());
    h.baseline().await;
    assert_eq!(h.files_touched().await, None);

    // A later usable tree cannot supply the missing pre-attempt evidence.
    std::fs::remove_file(&tree).unwrap();
    std::fs::create_dir(&tree).unwrap();
    h.baseline().await;
    std::fs::write(tree.join("deliverable.txt"), "work").unwrap();
    assert_eq!(h.files_touched().await, None);
}

#[tokio::test]
async fn repeated_retry_writes_count_paths_instead_of_write_operations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("result.txt");
    std::fs::write(&path, "original").unwrap();
    let h = host(dir.path().to_str().unwrap());
    h.baseline().await;

    for length in 1..=4 {
        // Different sizes make this independent of filesystem clock resolution.
        std::fs::write(&path, "x".repeat(length)).unwrap();
        h.baseline().await;
        assert_eq!(h.files_touched().await, Some(1));
    }
    std::fs::remove_file(&path).unwrap();
    h.baseline().await;
    assert_eq!(h.files_touched().await, Some(1));
}
