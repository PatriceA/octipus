//! Where `repo_clone` puts a repository, with a `gh` that clones one on this
//! machine and real git.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_tools::environment::{Backend, ExecutionEnvironment};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{Github, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs};
use serde_json::{Value, json};

const BASE: &str = "OCTIPUS_GITHUB_CLONE_BASE";

/// `gh repo clone <repo> [<dir>] [-- <flags>]`, as gh reads it.
const GH: &str = r#"#!/bin/sh
case "$1 $2" in
  "repo clone") ;;
  "repo view") echo '{"url": "https://github.com/o/r", "sshUrl": ""}'; exit ;;
  "config get") echo https; exit ;;
  *) exit 64 ;;
esac
name=${3##*/}; shift 3
if [ $# -gt 0 ] && [ "$1" != "--" ]; then dir=$1; shift; else dir=$name; fi
[ $# -gt 0 ] && shift
git clone "$@" "$SOURCE" "$dir" || exit
host=github.com
[ "$name" = moved ] && host=moved.example
git -C "$dir" remote set-url origin "https://$host/o/$name.git"
"#;

/// `gh` is found by the environment of the process, so the test starts itself
/// again with one of its own.
#[test]
fn a_clone_goes_only_to_the_folders_of_the_chat() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let (bin, source, server) = (base.join("bin"), base.join("source"), base.join("server"));
    for dir in [&bin, &source, &server] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::write(
        bin.join("gh"),
        GH.replace("$SOURCE", source.to_str().unwrap()),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("gh"), PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::write(source.join("a.txt"), "a").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "-A"],
        &["commit", "-qm", "one"],
    ] {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(&source)
            .status()
            .unwrap();
        assert!(done.success());
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "github_clone::in_a_server",
            "--nocapture",
            "--include-ignored",
        ])
        .current_dir(&server)
        .env("PATH", path)
        .env(BASE, &base)
        .output()
        .unwrap();
    let said = [out.stdout, out.stderr].concat();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&said));
}

fn refused(said: &Result<Value, ToolError>) -> bool {
    matches!(said, Err(ToolError::NotExecuted(m)) if m.contains("outside"))
}

/// Refuses `moved.example`.
struct NotMoved;

impl EgressJudge for NotMoved {
    fn refuses(&self, _ctx: &ToolContext, target: &EgressTarget) -> Option<Denial> {
        (target.host == "moved.example").then(|| Denial {
            host: target.host.clone(),
            rule: "test".into(),
        })
    }
}

#[test]
#[ignore = "started by a_clone_goes_only_to_the_folders_of_the_chat"]
fn in_a_server() {
    let Some(base) = std::env::var_os(BASE).map(PathBuf::from) else {
        return;
    };
    let config = WorkspaceConfig {
        root_path: base.join("root").to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: false,
    };
    let ctx = ToolContext {
        user_id: "11111111-1111-4111-8111-111111111111".into(),
        ..ToolContext::default()
    };
    let files = PathBuf::from(WorkspaceFs::for_agent(&config, &ctx).unwrap().root);
    let group = Github::new().in_workspace(config.clone());
    let run =
        |args: Value, ctx: &ToolContext| group.run("repo_clone", args.as_object().unwrap(), ctx);
    let there = |at: &Path| std::fs::read_to_string(at.join("a.txt")).is_ok_and(|t| t == "a");
    let outside = base.join("elsewhere");

    // Relative paths start in the workspace, not where the server does.
    run(json!({"repo": "o/named"}), &ctx).unwrap();
    assert!(there(&files.join("named")));
    run(json!({"repo": "o/named", "path": "sub/copy"}), &ctx).unwrap();
    assert!(there(&files.join("sub/copy")));
    let said = run(json!({"repo": "o/named"}), &ctx);
    assert!(
        matches!(&said, Err(ToolError::Failed(m)) if m.contains("already exists")),
        "{said:?}"
    );
    std::os::unix::fs::symlink(&base, files.join("link")).unwrap();
    for path in [outside.to_str().unwrap(), "../../out", "link/elsewhere"] {
        let said = run(json!({"repo": "o/named", "path": path}), &ctx);
        assert!(refused(&said), "{path}: {said:?}");
    }

    // Before the files are written git may connect once more, to the remote
    // the repository has by then.
    let judged = Github::with_egress(Arc::new(NotMoved)).in_workspace(config);
    let clone = |repo: &str| {
        let args = json!({"repo": repo, "path": repo.replace('/', "-")});
        judged.run("repo_clone", args.as_object().unwrap(), &ctx)
    };
    clone("o/named").unwrap();
    assert!(there(&files.join("o-named")));
    let said = clone("o/moved");
    assert!(
        matches!(&said, Err(ToolError::Failed(m)) if m.contains("moved.example")),
        "{said:?}"
    );

    // A host environment has its own folders.
    let own = base.join("own");
    std::fs::create_dir(&own).unwrap();
    let ctx = ToolContext {
        environment: Some(ExecutionEnvironment {
            backend: Backend::Host,
            host_identity: true,
            roots: vec![own.to_string_lossy().into_owned()],
            ..ExecutionEnvironment::default()
        }),
        ..ctx
    };
    run(json!({"repo": "o/named"}), &ctx).unwrap();
    assert!(there(&own.join("named")));
    let said = run(json!({"repo": "o/named", "path": outside}), &ctx);
    assert!(refused(&said), "{said:?}");

    assert!(!outside.exists());
    let left = std::fs::read_dir(base.join("server")).unwrap();
    assert_eq!(left.count(), 0, "nothing in the server's own folder");
}
