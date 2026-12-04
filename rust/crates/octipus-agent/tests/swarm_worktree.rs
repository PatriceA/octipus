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
    release_worktree, remove_worktree, settle_worktree, worktree_cwd_override,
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
    for h in &handles {
        assert!(
            remove_worktree(&h.id, &h.repo_root, &h.path, &h.branch, true)
                .await
                .removed
        );
    }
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
