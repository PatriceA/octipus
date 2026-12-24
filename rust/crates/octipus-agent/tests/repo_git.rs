//! A repository that changes while git is being started in it, with real git.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Command;

use octipus_agent::repo_git::command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "git {args:?}: {said}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "1\n").unwrap();
    std::fs::write(dir.join(".gitattributes"), "*.txt filter=f\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "one"]);
}

/// The outer configuration was read when git comes to the submodule, where it
/// waits at `HEAD`. That is when the configuration changes.
#[test]
fn a_configuration_changed_before_git_starts_does_not_count() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (inner, outer) = (base.join("inner"), base.join("outer"));
    commit(&inner);
    commit(&outer);
    git(&outer, &["submodule", "--quiet", "add", "../inner", "sub"]);
    git(&outer, &["commit", "-qam", "two"]);
    std::fs::write(outer.join("a.txt"), "2\n").unwrap();

    let marker = base.join("ran");
    let config = outer.join(".git/config");
    let planted = format!(
        "{}[filter \"f\"]\n\tclean = \"touch '{}'; cat\"\n",
        std::fs::read_to_string(&config).unwrap(),
        marker.display()
    );
    let gate = outer.join(".git/modules/sub/HEAD");
    let head = std::fs::read_to_string(&gate).unwrap();
    std::fs::remove_file(&gate).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&gate)
            .status()
            .unwrap()
            .success()
    );
    let (planted_at, gate_at) = (config.clone(), gate.clone());
    // Ends with the process: it waits for a reader.
    std::thread::spawn(move || {
        while let Ok(mut open) = std::fs::OpenOptions::new().write(true).open(&gate_at) {
            std::fs::write(&planted_at, &planted).unwrap();
            let _ = std::io::Write::write_all(&mut open, head.as_bytes());
            drop(open);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });

    let out = command(&outer, &["status", "--porcelain"])
        .unwrap()
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(" M a.txt"), "{said}");
    assert!(
        std::fs::read_to_string(&config).unwrap().contains("touch"),
        "the configuration changed meanwhile"
    );
    assert!(!marker.exists());
    git(&outer, &["status"]);
    assert!(marker.exists(), "git itself runs it");
}
