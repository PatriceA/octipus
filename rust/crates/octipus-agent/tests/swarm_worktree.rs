//! Swarm worktree isolation (`src/core/swarm/worktree.test.ts`) against
//! temporary git repositories: create, clean merge, conflict kept,
//! uncommitted work kept, the stale reaper pruning merged worktrees only,
//! and concurrent children on one repo merging one at a time.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use octipus_agent::swarm::{
    ChildKind, ChildResult, ChildStatus, MergeOutcome, SwarmReceipt, create_worktree,
    finish_worktree, inherited_tree_metadata, is_worktree_live, reap_stale_worktrees,
    release_worktree, remove_if_nothing_lost, remove_worktree, settle_worktree,
    worktree_cwd_override,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repo with one commit on `main`, plus an empty worktrees root.
fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let repo = base.join("repo");
    let root = base.join("wts");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    (tmp, repo, root)
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .args([
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(repo)
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn create_rejects_bad_ids_and_non_roots() {
    let (_t, repo, root) = setup();
    for id in ["-f", "", "a/b", "../x", &"x".repeat(65)] {
        assert!(
            create_worktree(&repo, id, Some(&root), false, None)
                .await
                .is_err(),
            "{id}"
        );
    }
    std::fs::create_dir(repo.join("sub")).unwrap();
    let err = create_worktree(&repo.join("sub"), "c1", Some(&root), false, None)
        .await
        .unwrap_err();
    assert!(err.contains("not a git repository root"), "{err}");
}

#[tokio::test]
async fn create_then_clean_merge_deletes_branch_and_tree() {
    let (_t, repo, root) = setup();
    std::fs::create_dir(repo.join("node_modules")).unwrap();
    let h = create_worktree(&repo, "c1", Some(&root), true, None)
        .await
        .unwrap();
    assert_eq!(h.branch, "octipus/c1");
    assert_eq!(h.path, root.join("c1"));
    assert_eq!(h.base_sha, git(&repo, &["rev-parse", "HEAD"]));
    assert!(is_worktree_live("c1"));
    assert!(root.join("c1.pid").exists());
    // node_modules shim: a symlink, ignored, so not committed.
    assert!(
        std::fs::symlink_metadata(h.path.join("node_modules"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(git(&h.path, &["status", "--porcelain"]), "");

    // The child edits without committing (most CLI agents never commit).
    std::fs::write(h.path.join("b.txt"), "two\n").unwrap();
    let report = finish_worktree(&h, true, None, Some("swarm node n1"))
        .await
        .unwrap();
    assert_eq!(report.merge, MergeOutcome::Merged);
    assert_eq!(report.merge_detail.as_deref(), Some("main"));
    assert_eq!(report.files_changed, 1);
    assert!(
        report.diff_stat.contains("1 file changed"),
        "{}",
        report.diff_stat
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("b.txt")).unwrap(),
        "two\n"
    );
    let msg = git(&repo, &["log", "-1", "--format=%B", &report.head_sha]);
    assert!(
        msg.starts_with("octipus: uncommitted work from swarm child c1"),
        "{msg}"
    );

    let r = remove_worktree(&h.id, &h.repo_root, &h.path, &h.branch, true).await;
    assert!(r.removed && r.branch_deleted, "{r:?}");
    assert!(!h.path.exists());
    assert!(!branch_exists(&repo, "octipus/c1"));
    assert!(!is_worktree_live("c1") && !root.join("c1.pid").exists());
    // The repo's node_modules is untouched.
    assert!(repo.join("node_modules").is_dir());
}

/// Known issue #92: the build output of a merged child goes with its worktree.
#[tokio::test]
async fn a_merged_childs_build_output_is_deleted_issue92() {
    let (_t, repo, root) = setup();
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "ignore"]);
    let h = create_worktree(&repo, "c92", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("b.txt"), "two\n").unwrap();
    std::fs::create_dir_all(h.path.join("target/debug")).unwrap();
    std::fs::write(h.path.join("target/debug/app"), "binary").unwrap();
    let mut result = ChildResult::new(
        "n92".into(),
        ChildKind::Agent,
        ChildStatus::Ok,
        Some("done".into()),
        1,
        None,
    );
    result.attempt_tree = Some(h.path.clone());
    settle_worktree(&h, Some(&mut result)).await;
    assert_eq!(result.worktree.unwrap().merge, MergeOutcome::Merged);
    assert!(repo.join("b.txt").exists());
    assert!(!h.path.exists());
}

#[tokio::test]
async fn conflict_is_aborted_and_branch_kept() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "c2", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("a.txt"), "child\n").unwrap();
    std::fs::write(repo.join("a.txt"), "user\n").unwrap();
    git(&repo, &["commit", "-qam", "user edit"]);

    let mut result = ChildResult::new(
        "n2".into(),
        ChildKind::Agent,
        ChildStatus::Ok,
        Some("done".into()),
        1,
        None,
    );
    result.attempt_tree = Some(h.path.clone());
    result.receipt = Some(SwarmReceipt::build(
        "n2",
        ChildKind::Agent,
        ChildStatus::Ok,
        None,
        (1, 10),
        5,
    ));
    settle_worktree(&h, Some(&mut result)).await;

    let w = result.worktree.clone().unwrap();
    assert_eq!(w.merge, MergeOutcome::Conflict);
    assert!(
        w.merge_detail
            .as_deref()
            .unwrap()
            .contains("merge conflict into main; aborted, branch kept")
    );
    assert!(w.branch_kept);
    assert_eq!(result.receipt.as_ref().unwrap().worktree.as_ref(), Some(&w));
    assert!(
        result
            .receipt
            .as_ref()
            .unwrap()
            .block()
            .contains("<worktree branch=\"octipus/c2\"")
    );
    assert!(
        result
            .notes
            .as_deref()
            .unwrap()
            .starts_with("Work is on branch octipus/c2"),
        "{:?}",
        result.notes
    );
    // Project untouched, not mid-merge; branch holds the child's commit.
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "user\n"
    );
    assert!(!repo.join(".git/MERGE_HEAD").exists());
    assert_eq!(git(&repo, &["show", "octipus/c2:a.txt"]), "child");
    // Its HEAD is on a branch, so the clean worktree itself is removed.
    assert!(!h.path.exists());
}

#[tokio::test]
async fn ok_from_another_attempt_is_not_merged() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "c3", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("b.txt"), "x\n").unwrap();
    // `ok`, but from a native backup on the shared tree.
    let mut result = ChildResult::new(
        "n3".into(),
        ChildKind::Agent,
        ChildStatus::Ok,
        None,
        0,
        None,
    );
    settle_worktree(&h, Some(&mut result)).await;
    let w = result.worktree.unwrap();
    assert_eq!(w.merge, MergeOutcome::SkippedOtherAttempt);
    assert!(!repo.join("b.txt").exists());
    assert!(branch_exists(&repo, "octipus/c3"));
}

#[tokio::test]
async fn uncommitted_and_detached_work_is_kept() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "c4", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("dirty.txt"), "wip\n").unwrap();
    let r = remove_worktree(&h.id, &h.repo_root, &h.path, &h.branch, false).await;
    assert!(!r.removed);
    assert_eq!(r.reason.as_deref(), Some("uncommitted changes"));
    assert!(h.path.join("dirty.txt").exists());

    // Detached work on no branch is pinned before removal.
    std::fs::remove_file(h.path.join("dirty.txt")).unwrap();
    git(&h.path, &["checkout", "-q", "--detach"]);
    std::fs::write(h.path.join("d.txt"), "d\n").unwrap();
    git(&h.path, &["add", "."]);
    git(&h.path, &["commit", "-qm", "detached"]);
    let sha = git(&h.path, &["rev-parse", "HEAD"]);
    let report = finish_worktree(&h, true, None, None).await.unwrap();
    assert_eq!(report.merge, MergeOutcome::Failed);
    let r = remove_worktree(&h.id, &h.repo_root, &h.path, &h.branch, false).await;
    assert!(r.removed, "{r:?}");
    // octipus/c4 was at base, so it fast-forwards onto the detached commit.
    assert_eq!(r.kept_ref.as_deref(), Some("octipus/c4"));
    assert_eq!(git(&repo, &["rev-parse", "octipus/c4"]), sha);
}

#[tokio::test]
async fn stale_reaper_prunes_merged_only() {
    let (_t, repo, root) = setup();
    let merged = create_worktree(&repo, "m1", Some(&root), false, None)
        .await
        .unwrap();
    let unmerged = create_worktree(&repo, "u1", Some(&root), false, None)
        .await
        .unwrap();
    let dirty = create_worktree(&repo, "d1", Some(&root), false, None)
        .await
        .unwrap();
    let foreign = create_worktree(&repo, "f1", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(unmerged.path.join("u.txt"), "u\n").unwrap();
    git(&unmerged.path, &["add", "."]);
    git(&unmerged.path, &["commit", "-qm", "u"]);
    std::fs::write(dirty.path.join("d.txt"), "d\n").unwrap();

    // Owned in this process: never judged.
    let live = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert!(
        live.pruned.is_empty() && live.reported.is_empty(),
        "{live:?}"
    );

    // Owners gone (a crash); f1's owner is another live process (pid 1).
    for id in ["m1", "u1", "d1", "f1"] {
        release_worktree(id);
    }
    std::fs::write(root.join("f1.pid"), "1").unwrap();
    // Too young.
    let young = reap_stale_worktrees(&root, Duration::from_hours(1), None).await;
    assert!(young.pruned.is_empty() && young.reported.is_empty());

    let out = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert_eq!(out.pruned, ["m1"]);
    let mut reported: Vec<(&str, &str)> = out
        .reported
        .iter()
        .map(|r| (r.id.as_str(), r.reason.as_str()))
        .collect();
    reported.sort_unstable();
    assert_eq!(reported.len(), 2, "{reported:?}");
    assert_eq!(reported[0], ("d1", "uncommitted changes"));
    assert_eq!(reported[1].0, "u1");
    assert!(
        reported[1].1.contains("is not merged into"),
        "{}",
        reported[1].1
    );
    assert!(!merged.path.exists() && !branch_exists(&repo, "octipus/m1"));
    assert!(unmerged.path.exists() && dirty.path.exists() && foreign.path.exists());
}

#[tokio::test]
async fn concurrent_children_on_one_repo_merge_one_at_a_time() {
    let (_t, repo, root) = setup();
    let started = std::time::Instant::now();
    let mut handles = Vec::new();
    for i in 0..4 {
        let h = create_worktree(&repo, &format!("p{i}"), Some(&root), false, None)
            .await
            .unwrap();
        std::fs::write(h.path.join(format!("f{i}.txt")), format!("{i}\n")).unwrap();
        handles.push(h);
    }
    let reports = futures_util::future::join_all(
        handles.iter().map(|h| finish_worktree(h, true, None, None)),
    )
    .await;
    for r in reports {
        assert_eq!(r.unwrap().merge, MergeOutcome::Merged);
    }
    for i in 0..4 {
        assert!(repo.join(format!("f{i}.txt")).exists());
    }
    let merges = git(&repo, &["rev-list", "--merges", "--count", "HEAD"]);
    assert_eq!(merges, "4");
    eprintln!(
        "four isolated children, create/commit/merge: {:?}",
        started.elapsed()
    );
    for h in &handles {
        assert!(
            remove_worktree(&h.id, &h.repo_root, &h.path, &h.branch, true)
                .await
                .removed
        );
    }
}

#[tokio::test]
async fn merge_guards_preserve_project_head_and_child_commit() {
    for (id, expected) in [
        ("dirty", MergeOutcome::SkippedDirty),
        ("detached", MergeOutcome::SkippedDetached),
        ("moved", MergeOutcome::SkippedMoved),
    ] {
        let (_t, repo, root) = setup();
        let h = create_worktree(&repo, id, Some(&root), false, None)
            .await
            .unwrap();
        std::fs::write(h.path.join("child.txt"), "child\n").unwrap();
        match id {
            "dirty" => std::fs::write(repo.join("a.txt"), "user wip\n").unwrap(),
            "detached" => {
                git(&repo, &["checkout", "-q", "--detach"]);
            }
            "moved" => {
                git(&repo, &["checkout", "-q", "--orphan", "replacement"]);
                git(&repo, &["commit", "-qm", "independent history"]);
            }
            _ => unreachable!(),
        }
        let before = git(&repo, &["rev-parse", "HEAD"]);
        let report = finish_worktree(&h, true, None, None).await.unwrap();
        assert_eq!(report.merge, expected, "{id}: {report:?}");
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), before);
        assert!(!repo.join("child.txt").exists());
        assert_eq!(
            git(&repo, &["show", &format!("{}:child.txt", h.branch)]),
            "child"
        );
        if id == "dirty" {
            assert_eq!(
                std::fs::read_to_string(repo.join("a.txt")).unwrap(),
                "user wip\n"
            );
        }
        let removed = remove_worktree(&h.id, &repo, &h.path, &h.branch, false).await;
        assert!(removed.removed && !removed.branch_deleted, "{removed:?}");
    }
}

#[tokio::test]
async fn existing_project_merge_is_left_for_its_owner() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "existingmerge", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("child.txt"), "child\n").unwrap();
    git(&repo, &["checkout", "-qb", "other"]);
    std::fs::write(repo.join("a.txt"), "other\n").unwrap();
    git(&repo, &["commit", "-qam", "other"]);
    git(&repo, &["checkout", "-q", "main"]);
    std::fs::write(repo.join("a.txt"), "main\n").unwrap();
    git(&repo, &["commit", "-qam", "main"]);
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "merge",
            "other",
        ])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let merge_head = std::fs::read(repo.join(".git/MERGE_HEAD")).unwrap();
    let conflicted = std::fs::read(repo.join("a.txt")).unwrap();
    let report = finish_worktree(&h, true, None, None).await.unwrap();
    assert_eq!(report.merge, MergeOutcome::SkippedDirty);
    assert_eq!(
        std::fs::read(repo.join(".git/MERGE_HEAD")).unwrap(),
        merge_head
    );
    assert_eq!(std::fs::read(repo.join("a.txt")).unwrap(), conflicted);
    git(&repo, &["merge", "--abort"]);
    assert!(
        remove_worktree(&h.id, &repo, &h.path, &h.branch, false)
            .await
            .removed
    );
}

#[tokio::test]
async fn creation_boundaries_and_failures_leave_no_owner() {
    let (_t, repo, root) = setup();
    let boundary_id = "x".repeat(64);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    std::fs::write(repo.join("later.txt"), "later\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "later"]);
    let h = create_worktree(&repo, &boundary_id, Some(&root), false, Some(&base))
        .await
        .unwrap();
    assert_eq!(h.base_sha, base);
    assert!(!h.path.join("later.txt").exists());
    assert_eq!(
        finish_worktree(&h, true, None, None).await.unwrap().merge,
        MergeOutcome::NoChanges
    );
    assert!(
        remove_worktree(&h.id, &repo, &h.path, &h.branch, true)
            .await
            .removed
    );

    for (id, base_ref) in [("badbase", Some("missing-ref")), ("collision", None)] {
        if id == "collision" {
            git(&repo, &["branch", "octipus/collision"]);
        }
        assert!(
            create_worktree(&repo, id, Some(&root), false, base_ref)
                .await
                .is_err()
        );
        assert!(!is_worktree_live(id));
        assert!(!root.join(format!("{id}.pid")).exists());
        assert!(!root.join(id).exists());
    }
    assert!(
        create_worktree(&repo, "relative", Some(Path::new("relative")), false, None)
            .await
            .is_err()
    );
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[tokio::test]
async fn detached_divergence_is_pinned_without_overwriting_branch() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "diverged", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("branch.txt"), "branch\n").unwrap();
    git(&h.path, &["add", "."]);
    git(&h.path, &["commit", "-qm", "branch work"]);
    let branch_head = git(&h.path, &["rev-parse", "HEAD"]);
    git(&h.path, &["checkout", "-q", "--detach", &h.base_sha]);
    std::fs::write(h.path.join("detached.txt"), "detached\n").unwrap();
    git(&h.path, &["add", "."]);
    git(&h.path, &["commit", "-qm", "detached work"]);
    let detached_head = git(&h.path, &["rev-parse", "HEAD"]);
    let r = remove_worktree(&h.id, &repo, &h.path, &h.branch, false).await;
    assert!(r.removed && !r.branch_deleted, "{r:?}");
    assert_eq!(r.kept_ref.as_deref(), Some("octipus/diverged-detached"));
    assert_eq!(git(&repo, &["rev-parse", &h.branch]), branch_head);
    assert_eq!(
        git(&repo, &["rev-parse", "octipus/diverged-detached"]),
        detached_head
    );
}

#[tokio::test]
async fn failed_child_keeps_committed_work_and_receipt_explains_skip() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "failedchild", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("partial.txt"), "partial\n").unwrap();
    let mut result = ChildResult::new(
        "failed".into(),
        ChildKind::Agent,
        ChildStatus::ToolError,
        None,
        0,
        None,
    );
    result.attempt_tree = Some(h.path.clone());
    result.notes = Some("original note".into());
    result.receipt = Some(SwarmReceipt::build(
        "failed",
        ChildKind::Agent,
        ChildStatus::ToolError,
        None,
        (1, 10),
        5,
    ));
    settle_worktree(&h, Some(&mut result)).await;
    let report = result.worktree.as_ref().unwrap();
    assert_eq!(report.merge, MergeOutcome::SkippedStatus);
    assert!(report.branch_kept);
    assert_eq!(
        result.receipt.as_ref().unwrap().worktree.as_ref(),
        Some(report)
    );
    assert!(
        result
            .notes
            .as_deref()
            .unwrap()
            .starts_with("original note\n")
    );
    assert!(
        result
            .notes
            .as_deref()
            .unwrap()
            .contains("NOT merged: skipped_status")
    );
    assert_eq!(
        git(&repo, &["show", "octipus/failedchild:partial.txt"]),
        "partial"
    );
    assert!(!repo.join("partial.txt").exists());
    assert!(!h.path.exists() && !root.join("failedchild.pid").exists());
    assert!(!is_worktree_live(&h.id));
}

#[test]
fn cwd_override_accepts_only_direct_children_of_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(root.join("c1/deep")).unwrap();
    let meta = |p: &Path| {
        let m = inherited_tree_metadata(p.to_str().unwrap());
        m.into_iter()
            .map(|(k, v)| (k.to_owned(), serde_json::Value::String(v)))
            .collect::<serde_json::Map<_, _>>()
    };
    assert_eq!(
        worktree_cwd_override(&meta(&root.join("c1")), &root),
        Some(root.join("c1"))
    );
    assert_eq!(
        worktree_cwd_override(&meta(&root.join("c1/deep")), &root),
        None
    );
    assert_eq!(
        worktree_cwd_override(&meta(&root.join("missing")), &root),
        None
    );
    assert_eq!(
        worktree_cwd_override(&meta(Path::new("rel/c1")), &root),
        None
    );
}

/// Whether this process runs test `name` with a git configuration of its own.
/// Only the operator's filters run in a worktree, never the repository's, so
/// a test that needs one starts itself again with that file in place.
fn with_operator_config(name: &str) -> bool {
    const SET: &str = "OCTIPUS_TEST_OPERATOR_CONFIG";
    if std::env::var_os(SET).is_some() {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gitconfig");
    std::fs::write(&config, "").unwrap();
    let run = Command::new(std::env::current_exe().unwrap())
        .args([&format!("swarm_worktree::{name}"), "--exact", "--nocapture"])
        .env("GIT_CONFIG_GLOBAL", &config)
        .env(SET, "1")
        .status()
        .unwrap();
    assert!(run.success(), "{name} failed");
    false
}

/// Commit `gate.txt` under a smudge filter that holds every checkout of it:
/// the filter writes to the `started` FIFO, then blocks until a line is
/// written to `release`. A `git worktree add` (its forked `reset --hard`)
/// therefore stays in flight, holding the new tree's index lock, for exactly
/// as long as the test wants, with no timing involved.
fn gate_checkout(repo: &Path) -> (PathBuf, PathBuf) {
    let base = repo.parent().unwrap();
    let (started, release) = (base.join("started"), base.join("release"));
    for fifo in [&started, &release] {
        let ok = Command::new("mkfifo").arg(fifo).status().unwrap().success();
        assert!(ok, "mkfifo {}", fifo.display());
    }
    std::fs::write(repo.join(".gitattributes"), "gate.txt filter=gate\n").unwrap();
    std::fs::write(repo.join("gate.txt"), "gate\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-q", "-m", "gate"]);
    let smudge = format!(
        "echo > '{}'; read _ < '{}'; cat",
        started.display(),
        release.display()
    );
    git(repo, &["config", "--global", "filter.gate.smudge", &smudge]);
    (started, release)
}

/// Drop `create_worktree` while git is checking the tree out (a cancelled
/// child spawn), then let git finish and wait until ownership is released.
async fn cancel_mid_checkout(
    repo: &Path,
    root: &Path,
    id: &str,
    gate: &(PathBuf, PathBuf),
    check_reaper: bool,
) -> PathBuf {
    let (started, release) = gate.clone();
    let mut fut = Box::pin(create_worktree(repo, id, Some(root), false, None));
    let wait = started.clone();
    let mut entered = tokio::task::spawn_blocking(move || std::fs::read(wait));
    tokio::select! {
        r = &mut fut => {
            // Unblock the FIFO reader so the runtime can shut down.
            std::fs::write(&started, "").unwrap();
            panic!("create finished before the checkout gate: {r:?}");
        }
        r = &mut entered => { r.unwrap().unwrap(); }
    }
    drop(fut);
    // git still writes the tree: the reaper must keep treating it as owned.
    // Read before releasing the gate so a failure leaves no git blocked.
    let owned = (
        is_worktree_live(id),
        root.join(format!("{id}.pid")).exists(),
    );
    let index_lock = repo.join(".git/worktrees").join(id).join("index.lock");
    let locked = index_lock.exists();
    // Exercise the real reaper while checkout is blocked, but never let a
    // broken ownership assertion strand git behind the FIFO.
    let reaped = if check_reaper && owned == (true, true) {
        Some(reap_stale_worktrees(root, Duration::ZERO, None).await)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || std::fs::write(release, "go\n"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owned, (true, true), "{id} released while git still runs");
    assert!(locked, "checkout gate must hold the index lock");
    if let Some(reaped) = reaped {
        assert!(
            reaped.pruned.is_empty() && reaped.reported.is_empty(),
            "reaper judged an in-flight checkout: {reaped:?}"
        );
    }
    // Wait for a state, not a duration: ownership goes once git has exited.
    for _ in 0..6000 {
        if !is_worktree_live(id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!is_worktree_live(id), "{id} ownership never released");
    assert!(!root.join(format!("{id}.pid")).exists(), "{id} pid kept");
    assert!(!index_lock.exists(), "{id} released before index unlock");
    root.join(id)
}

#[tokio::test]
async fn cancelled_create_releases_ownership_and_tree_is_recoverable() {
    if !with_operator_config("cancelled_create_releases_ownership_and_tree_is_recoverable") {
        return;
    }
    let (_t, repo, root) = setup();
    let gate = gate_checkout(&repo);
    let clean = cancel_mid_checkout(&repo, &root, "cancel1", &gate, true).await;
    let worked = cancel_mid_checkout(&repo, &root, "cancel2", &gate, false).await;
    for id in ["cancel1", "cancel2"] {
        assert!(!is_worktree_live(id), "{id} still owned");
        assert!(!root.join(format!("{id}.pid")).exists(), "{id} pid kept");
    }
    // Child work in an abandoned tree is never pruned.
    std::fs::write(worked.join("w.txt"), "w\n").unwrap();
    git(&worked, &["add", "."]);
    git(&worked, &["commit", "-qm", "child work"]);

    let out = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert_eq!(out.pruned, ["cancel1"]);
    assert_eq!(out.reported.len(), 1, "{:?}", out.reported);
    assert_eq!(out.reported[0].id, "cancel2");
    assert!(!clean.exists() && !branch_exists(&repo, "octipus/cancel1"));
    assert!(worked.join("w.txt").exists() && branch_exists(&repo, "octipus/cancel2"));
}

#[tokio::test]
async fn cancelled_create_preserves_uncommitted_child_work() {
    if !with_operator_config("cancelled_create_preserves_uncommitted_child_work") {
        return;
    }
    let (_t, repo, root) = setup();
    let gate = gate_checkout(&repo);
    let path = cancel_mid_checkout(&repo, &root, "cancel-dirty", &gate, true).await;
    let head = git(&path, &["rev-parse", "HEAD"]);
    std::fs::write(path.join("a.txt"), "child edit\n").unwrap();
    std::fs::write(path.join("untracked.txt"), "child draft\n").unwrap();

    let out = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert!(out.pruned.is_empty(), "{out:?}");
    assert_eq!(out.reported.len(), 1, "{out:?}");
    assert_eq!(out.reported[0].id, "cancel-dirty");
    assert_eq!(out.reported[0].reason, "uncommitted changes");
    assert_eq!(
        std::fs::read_to_string(path.join("a.txt")).unwrap(),
        "child edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("untracked.txt")).unwrap(),
        "child draft\n"
    );
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), head);
    assert!(branch_exists(&repo, "octipus/cancel-dirty"));

    // Save the abandoned work, then prove the ordinary finish/merge path can
    // recover it and remove the temporary worktree without a stale lock.
    git(
        &repo,
        &["config", "--global", "--unset", "filter.gate.smudge"],
    );
    let h = octipus_agent::swarm::WorktreeHandle {
        id: "cancel-dirty".into(),
        repo_root: repo.clone(),
        path: path.clone(),
        branch: "octipus/cancel-dirty".into(),
        base_sha: head,
    };
    assert_eq!(
        finish_worktree(&h, true, None, None).await.unwrap().merge,
        MergeOutcome::Merged
    );
    assert!(
        remove_worktree(&h.id, &repo, &path, &h.branch, true)
            .await
            .removed
    );
    assert!(!path.exists());
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "child edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("untracked.txt")).unwrap(),
        "child draft\n"
    );
}

#[tokio::test]
async fn cancelled_create_releases_owner_when_checkout_fails() {
    if !with_operator_config("cancelled_create_releases_owner_when_checkout_fails") {
        return;
    }
    let (_t, repo, root) = setup();
    let gate = gate_checkout(&repo);
    let smudge = git(
        &repo,
        &["config", "--global", "--get", "filter.gate.smudge"],
    );
    git(
        &repo,
        &[
            "config",
            "--global",
            "filter.gate.smudge",
            &format!("{smudge}; exit 1"),
        ],
    );
    git(
        &repo,
        &["config", "--global", "filter.gate.required", "true"],
    );
    let path = cancel_mid_checkout(&repo, &root, "cancel-failed", &gate, true).await;
    // Git rolls back the failed checkout itself but retains the new branch.
    // The detached task must still await that rollback before releasing its
    // owner, with no phantom worktree for the reaper to report.
    let out = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert!(out.pruned.is_empty() && out.reported.is_empty(), "{out:?}");
    assert!(!path.exists());
    assert!(!repo.join(".git/worktrees/cancel-failed").exists());
    assert_eq!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
    assert!(branch_exists(&repo, "octipus/cancel-failed"));
    assert_eq!(
        git(&repo, &["rev-parse", "octipus/cancel-failed"]),
        git(&repo, &["rev-parse", "HEAD"])
    );

    // Remove only the unchanged test branch, fix the filter, and reuse the
    // same id to prove cancellation left neither an owner nor a Git lock.
    git(&repo, &["branch", "-d", "octipus/cancel-failed"]);
    git(
        &repo,
        &["config", "--global", "--unset", "filter.gate.smudge"],
    );
    git(
        &repo,
        &["config", "--global", "--unset", "filter.gate.required"],
    );
    let h = create_worktree(&repo, "cancel-failed", Some(&root), false, None)
        .await
        .unwrap();
    assert!(is_worktree_live(&h.id));
    release_worktree(&h.id);
    let out = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert_eq!(out.pruned, ["cancel-failed"]);
    assert!(out.reported.is_empty(), "{out:?}");
    assert!(!path.exists());
    assert!(!branch_exists(&repo, "octipus/cancel-failed"));
}

/// Is `pid` gone or a zombie, i.e. no longer able to write anything?
#[cfg(target_os = "linux")]
fn exited(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| {
        s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z'))
    })
}

/// A checkout that hangs past the mutate timeout: git's leader is killed, but
/// its forked `reset --hard` (and the smudge filter under it) hold the index
/// lock too. Ownership must outlive every one of them.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn timed_out_create_releases_ownership_only_after_checkout_dies() {
    if !with_operator_config("timed_out_create_releases_ownership_only_after_checkout_dies") {
        return;
    }
    let (_t, repo, root) = setup();
    let (started, release) = gate_checkout(&repo);
    let pids = repo.parent().unwrap().join("pids");
    let smudge = git(
        &repo,
        &["config", "--global", "--get", "filter.gate.smudge"],
    );
    git(
        &repo,
        &[
            "config",
            "--global",
            "filter.gate.smudge",
            &format!("echo \"$$ $PPID\" > '{}'; {smudge}", pids.display()),
        ],
    );
    let id = "timeout1";
    let mut fut = Box::pin(create_worktree(&repo, id, Some(&root), false, None));
    let mut entered = tokio::task::spawn_blocking(move || std::fs::read(started));
    tokio::select! {
        r = &mut fut => panic!("create finished before the checkout gate: {r:?}"),
        r = &mut entered => { r.unwrap().unwrap(); }
    }
    drop(fut);
    let pids = std::fs::read_to_string(&pids).unwrap();
    let pids: Vec<&str> = pids.split_whitespace().collect();
    assert_eq!(pids.len(), 2, "filter and checkout pids: {pids:?}");
    assert!(is_worktree_live(id));

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(901)).await;
    tokio::time::resume();
    // Wait for a state, not a duration: the timeout kills the group.
    for _ in 0..6000 {
        if !is_worktree_live(id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let released = !is_worktree_live(id);
    let alive: Vec<&str> = pids.iter().copied().filter(|p| !exited(p)).collect();
    // Unblock a surviving filter; O_RDWR never blocks on a reader-less FIFO.
    if !alive.is_empty() {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&release)
            .unwrap();
        f.write_all(b"go\n").unwrap();
    }
    assert!(released, "{id} ownership never released after the timeout");
    assert!(alive.is_empty(), "{id} released while {alive:?} still run");
    assert!(!root.join(format!("{id}.pid")).exists(), "{id} pid kept");
    // The killed checkout is rolled back; its branch stays, as when git
    // rolls back a failed checkout itself.
    assert!(!root.join(id).exists() && !repo.join(".git/worktrees").join(id).exists());
    let out = reap_stale_worktrees(&root, Duration::ZERO, None).await;
    assert!(out.pruned.is_empty() && out.reported.is_empty(), "{out:?}");
    assert!(branch_exists(&repo, "octipus/timeout1"));
}

/// A repository names programs in its own configuration; a worktree's whole
/// life runs none of them, and still merges the child's work.
#[tokio::test]
async fn a_repositorys_own_programs_never_run() {
    let (_t, repo, root) = setup();
    let ran = repo.parent().unwrap().join("ran");
    let program = format!("touch '{}'; cat", ran.display());
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=own merge=own\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "attributes"]);
    for key in ["filter.own.clean", "filter.own.smudge", "merge.own.driver"] {
        git(&repo, &["config", key, &program]);
    }
    git(&repo, &["config", "core.fsmonitor", &program]);
    let h = create_worktree(&repo, "own", Some(&root), false, None)
        .await
        .unwrap();
    std::fs::write(h.path.join("a.txt"), "two\n").unwrap();
    let report = finish_worktree(&h, true, None, None).await.unwrap();
    assert_eq!(report.merge, MergeOutcome::Merged);
    let removed = remove_worktree(&h.id, &h.repo_root, &h.path, &h.branch, true).await;
    assert!(removed.removed, "{removed:?}");
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "two\n"
    );
    assert!(!ran.exists());
}

/// A settling session removes a worktree only when nothing goes with it.
#[tokio::test]
async fn a_settled_worktree_goes_only_when_nothing_is_lost_with_it() {
    let (_t, repo, root) = setup();
    std::fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "ignore logs"]);
    std::fs::create_dir(repo.join("node_modules")).unwrap();
    let h = create_worktree(&repo, "s1", Some(&root), true, None)
        .await
        .unwrap();
    let kept = async |pushed: &[String]| {
        let why = remove_if_nothing_lost(&h.path, &root, pushed)
            .await
            .unwrap_err();
        assert!(h.path.join("a.txt").exists(), "{why}");
        why
    };
    // A run still works in it.
    assert!(kept(&[]).await.contains("a run still works"));
    release_worktree("s1");

    std::fs::write(h.path.join("new.txt"), "work\n").unwrap();
    assert!(kept(&[]).await.contains("uncommitted changes"));
    std::fs::remove_file(h.path.join("new.txt")).unwrap();
    std::fs::write(h.path.join("a.txt"), "changed\n").unwrap();
    assert!(kept(&[]).await.contains("uncommitted changes"));
    git(&h.path, &["checkout", "-q", "--", "a.txt"]);
    std::fs::write(h.path.join("notes.log"), "only here\n").unwrap();
    assert!(kept(&[]).await.contains("notes.log"));
    std::fs::remove_file(h.path.join("notes.log")).unwrap();

    std::fs::write(h.path.join("a.txt"), "two\n").unwrap();
    git(&h.path, &["commit", "-q", "-am", "work"]);
    assert!(kept(&[]).await.contains("neither pushed nor merged"));
    // A head that is not known here proves nothing.
    assert!(
        kept(&["0".repeat(40)])
            .await
            .contains("neither pushed nor merged")
    );

    // Only Octipus's own folder.
    let elsewhere = root.parent().unwrap().join("mine");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "mine",
            elsewhere.to_str().unwrap(),
        ],
    );
    assert!(
        remove_if_nothing_lost(&elsewhere, &root, &[])
            .await
            .is_err()
    );
    assert!(elsewhere.exists());

    // Pushed (a remote holds the commit): it goes, its branch stays.
    git(
        &repo,
        &[
            "update-ref",
            "refs/remotes/origin/s1",
            &branch_head(&repo, &h.branch),
        ],
    );
    remove_if_nothing_lost(&h.path, &root, &[]).await.unwrap();
    assert!(!h.path.exists());
    assert!(branch_exists(&repo, &h.branch));
    assert!(
        repo.join("node_modules").exists(),
        "the shared folder stays"
    );
}

/// The head of a merged pull request is on the remote, also once the remote's
/// branch is gone.
#[tokio::test]
async fn a_merged_pull_requests_head_counts_as_pushed() {
    let (_t, repo, root) = setup();
    let h = create_worktree(&repo, "s2", Some(&root), false, None)
        .await
        .unwrap();
    release_worktree("s2");
    std::fs::write(h.path.join("a.txt"), "two\n").unwrap();
    git(&h.path, &["commit", "-q", "-am", "work"]);
    let head = branch_head(&repo, &h.branch);
    remove_if_nothing_lost(&h.path, &root, &[head])
        .await
        .unwrap();
    assert!(!h.path.exists());
    assert!(branch_exists(&repo, &h.branch));
}

/// A submodule's commits are kept beside the worktree and would go with it.
#[tokio::test]
async fn a_worktree_with_a_submodule_is_kept() {
    let (_t, repo, root) = setup();
    let (_s, sub, _) = setup();
    let h = create_worktree(&repo, "s3", Some(&root), false, None)
        .await
        .unwrap();
    release_worktree("s3");
    git(
        &h.path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub.to_str().unwrap(),
            "sub",
        ],
    );
    git(&h.path, &["commit", "-q", "-m", "add sub"]);
    let head = branch_head(&repo, &h.branch);
    let why = remove_if_nothing_lost(&h.path, &root, &[head])
        .await
        .unwrap_err();
    assert!(why.contains("submodules"), "{why}");
    assert!(h.path.join("sub/a.txt").exists());
}

fn branch_head(repo: &Path, branch: &str) -> String {
    git(repo, &["rev-parse", branch])
}

/// A repository inside the worktree has its own branches, stashes and ignored
/// files, which removing the worktree would delete.
#[tokio::test]
async fn a_worktree_with_a_repository_inside_is_kept() {
    let (_t, repo, root) = setup();
    let inner = |dir: &Path| {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("d.txt"), "d\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "inner"]);
        git(dir, &["branch", "only-here"]);
    };

    // Committed as a gitlink, as `finish_worktree`'s `git add -A` does: the
    // status is clean and there is no `modules` folder.
    let h = create_worktree(&repo, "s4", Some(&root), false, None)
        .await
        .unwrap();
    release_worktree("s4");
    inner(&h.path.join("dep"));
    git(&h.path, &["add", "-A"]);
    git(&h.path, &["commit", "-q", "-m", "work"]);
    let head = branch_head(&repo, &h.branch);
    let why = remove_if_nothing_lost(&h.path, &root, &[head])
        .await
        .unwrap_err();
    assert!(why.contains("another repository"), "{why}");
    assert!(h.path.join("dep/.git").exists());

    // Around files the project already tracks, where git shows nothing at all.
    let h = create_worktree(&repo, "s5", Some(&root), false, None)
        .await
        .unwrap();
    release_worktree("s5");
    std::fs::create_dir(h.path.join("lib")).unwrap();
    std::fs::write(h.path.join("lib/d.txt"), "d\n").unwrap();
    git(&h.path, &["add", "-A"]);
    git(&h.path, &["commit", "-q", "-m", "work"]);
    inner(&h.path.join("lib"));
    assert_eq!(git(&h.path, &["status", "--porcelain", "--ignored"]), "");
    let head = branch_head(&repo, &h.branch);
    let why = remove_if_nothing_lost(&h.path, &root, &[head])
        .await
        .unwrap_err();
    assert!(why.contains("another repository"), "{why}");
    assert!(h.path.join("lib/.git").exists());
}

/// git does not look at a file marked so: its changes are in no status.
#[tokio::test]
async fn a_worktree_with_files_git_does_not_look_at_is_kept() {
    let (_t, repo, root) = setup();
    for (id, mark) in [("s6", "--assume-unchanged"), ("s7", "--skip-worktree")] {
        let h = create_worktree(&repo, id, Some(&root), false, None)
            .await
            .unwrap();
        release_worktree(id);
        git(&h.path, &["update-index", mark, "a.txt"]);
        std::fs::write(h.path.join("a.txt"), "only here\n").unwrap();
        assert_eq!(git(&h.path, &["status", "--porcelain"]), "", "{mark}");
        let why = remove_if_nothing_lost(&h.path, &root, &[])
            .await
            .unwrap_err();
        assert!(why.contains("does not check"), "{mark}: {why}");
        assert_eq!(
            std::fs::read_to_string(h.path.join("a.txt")).unwrap(),
            "only here\n"
        );
    }
}
