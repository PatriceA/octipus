//! Conservative file evidence at snapshot boundaries.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use octipus_tools::workspace_snapshot::{
    WorkspaceSnapshot, count_changed_files, snapshot_workspace,
};

#[test]
fn exact_cap_is_complete_and_overflow_invalidates_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    let empty = snapshot_workspace(root, 0).unwrap();
    assert!(!empty.truncated);
    std::fs::write(dir.path().join("a"), "a").unwrap();
    assert!(snapshot_workspace(root, 0).unwrap().truncated);
    let exact = snapshot_workspace(root, 1).unwrap();
    assert!(!exact.truncated);
    assert_eq!(exact.files.len(), 1);
    std::fs::write(dir.path().join("b"), "b").unwrap();
    let over = snapshot_workspace(root, 1).unwrap();
    assert!(over.truncated);
    assert_eq!(count_changed_files(Some(&exact), Some(&over), true), None);
    assert_eq!(count_changed_files(Some(&over), Some(&exact), true), None);
    assert_eq!(count_changed_files(Some(&empty), None, true), None);
}

#[test]
fn regular_file_root_never_gives_zero_change_evidence() {
    let file = tempfile::NamedTempFile::new().unwrap();
    assert_eq!(snapshot_workspace(file.path().to_str().unwrap(), 10), None);
}

#[cfg(unix)]
#[test]
fn symlinks_skip_external_files_and_cycles() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("outside.txt"), "outside").unwrap();
    symlink(outside.path(), dir.path().join("external")).unwrap();
    symlink(dir.path(), dir.path().join("cycle")).unwrap();
    symlink(outside.path().join("outside.txt"), dir.path().join("file")).unwrap();
    assert_eq!(
        snapshot_workspace(dir.path().to_str().unwrap(), 10),
        Some(WorkspaceSnapshot::default())
    );
}

#[test]
fn snapshot_benchmark_counts_deliverables_in_bounded_tree() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..512 {
        std::fs::write(dir.path().join(format!("file-{i}")), "before").unwrap();
    }
    let root = dir.path().to_str().unwrap();
    let started = std::time::Instant::now();
    let before = snapshot_workspace(root, 512).unwrap();
    // Different lengths avoid timestamp-resolution dependence.
    std::fs::write(dir.path().join("file-0"), "after-longer").unwrap();
    for _ in 0..10 {
        let after = snapshot_workspace(root, 512).unwrap();
        assert_eq!(
            count_changed_files(Some(&before), Some(&after), true),
            Some(1)
        );
    }
    eprintln!(
        "snapshot benchmark: 11 scans of 512 files in {:?}",
        started.elapsed()
    );
}
