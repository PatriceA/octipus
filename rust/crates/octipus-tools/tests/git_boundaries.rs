//! Input and configuration boundaries of the git tool. No network or shared config.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_tools::git::{
    EgressTarget, RemoteTarget, git_argument, git_count, git_ref_name, git_remote_target,
    rewrite_insteadof,
};
use octipus_tools::{Git, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs};
use serde_json::{Value, json};
use std::path::Path;

#[test]
fn counts_accept_exact_limits_and_reject_invalid_or_out_of_range_inputs() {
    for (input, expected) in [
        (json!(1), "1"),
        (json!(1_000_000), "1000000"),
        (json!("1e6"), "1000000"),
        (json!("0x10"), "16"),
        (json!(true), "1"),
        (json!([2]), "2"),
    ] {
        assert_eq!(git_count(&input, "count").unwrap(), expected, "{input}");
    }
    for input in [
        json!(0),
        json!(-1),
        json!(1_000_001),
        json!(1.5),
        json!(null),
        json!(false),
        json!([]),
        json!({}),
        json!([1, 2]),
        json!("Infinity"),
    ] {
        assert!(
            matches!(git_count(&input, "count"), Err(ToolError::NotExecuted(m))
            if m == "The count must be a positive integer"),
            "{input}"
        );
    }
}

#[test]
fn positional_arguments_reject_every_ascii_control_and_option_prefix() {
    for byte in (0..=31).chain(std::iter::once(127)) {
        let input = json!(format!("branch{}name", char::from(byte)));
        assert!(matches!(git_argument(Some(&input), "branch"),
            Err(ToolError::NotExecuted(m)) if m == "The branch contains a control character"));
    }
    for input in [
        json!(null),
        json!(false),
        json!(0),
        json!(""),
        json!(" \u{a0}"),
        json!("--help"),
    ] {
        assert!(matches!(
            git_argument(Some(&input), "branch"),
            Err(ToolError::NotExecuted(_))
        ));
    }
    for name in ["feature/topic", "release-1.0", "équipe"] {
        assert_eq!(git_ref_name(Some(&json!(name)), "branch").unwrap(), name);
    }
    for name in ["@", "a@{b", "a//b", "a/.b", "a.lock", "a.", "a/b/", "a b"] {
        assert!(
            matches!(
                git_ref_name(Some(&json!(name)), "branch"),
                Err(ToolError::NotExecuted(_))
            ),
            "{name}"
        );
    }
}

#[test]
fn push_rewrites_choose_longest_prefix_and_first_equal_length_match() {
    let rules = [
        "malformed",
        "url.https://short.example/.pushinsteadof https://source.example/",
        "url.ssh://first.example/.pushinsteadof https://source.example/team/",
        "url.ssh://second.example/.pushinsteadof https://source.example/team/",
    ];
    assert_eq!(
        rewrite_insteadof("https://source.example/team/repo", &rules),
        Some("ssh://first.example/repo".into())
    );
    assert_eq!(
        rewrite_insteadof("https://source.example/other", &rules),
        Some("https://short.example/other".into())
    );
    assert_eq!(
        rewrite_insteadof("https://unmatched.example/repo", &rules),
        None
    );
}

#[test]
fn remote_parser_distinguishes_local_paths_ports_and_ambiguous_transports() {
    for local in [
        "",
        "./repo:part",
        "/var/repos/repo.git",
        "file:///var/repos/repo.git",
    ] {
        assert_eq!(git_remote_target(local), RemoteTarget::Local, "{local}");
    }
    for remote in [
        " ext::helper",
        "ext::helper",
        "fd::3",
        "https://host/repo\n",
        "ssh://host:65536/repo",
        "[user@host:0]:repo",
        "host:x@other:repo",
    ] {
        assert_eq!(
            git_remote_target(remote),
            RemoteTarget::Unjudgeable,
            "{remote}"
        );
    }
    for (remote, host, port, scheme) in [
        ("https://HOST.example/repo", "host.example", 443, "https"),
        (
            "http://host.example:65535/repo",
            "host.example",
            65535,
            "http",
        ),
        ("[user@host.example:1]:repo", "host.example", 1, "ssh"),
        ("git@[2001:db8::1]:repo", "2001:db8::1", 22, "ssh"),
    ] {
        assert_eq!(
            git_remote_target(remote),
            RemoteTarget::Network(EgressTarget {
                host: host.into(),
                port,
                scheme
            }),
            "{remote}"
        );
    }
}

#[test]
fn branch_and_stash_permissions_follow_each_calls_arguments() {
    let group = Git::new();
    for (name, args, expected) in [
        ("branch", json!({}), "read"),
        ("branch", json!({"name": ""}), "read"),
        ("branch", json!({"name": null}), "read"),
        ("branch", json!({"name": "feature"}), "write"),
        ("branch", json!({"name": []}), "write"),
        ("stash", json!({"action": "list"}), "read"),
        ("stash", json!({}), "write"),
        ("stash", json!({"action": "pop"}), "write"),
        ("stash", json!({"action": "drop"}), "write"),
        ("stash", json!({"action": ["list"]}), "write"),
    ] {
        let handler = group.handlers().iter().find(|h| h.name == name).unwrap();
        assert_eq!(
            group.permission_action(handler, args.as_object().unwrap()),
            expected,
            "{name}: {args}"
        );
    }
}

/// Without an environment git works by the shell's rule: in the project, else
/// the workspace files, and a clone reads and creates only allowed folders.
#[test]
fn a_run_works_in_its_project_or_workspace_and_nowhere_else() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let at = |name: &str| base.join(name).to_string_lossy().into_owned();
    let init = |name: &str| {
        std::fs::create_dir_all(base.join(name)).unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                name,
            ],
        ] {
            let done = std::process::Command::new("git")
                .args(args)
                .current_dir(base.join(name))
                .status()
                .unwrap();
            assert!(done.success());
        }
    };
    init("repo/source");
    init("outside");
    let config = WorkspaceConfig {
        root_path: at("root"),
        additional_paths: Vec::new(),
        session_folders: false,
    };
    let group = Git::new().in_workspace(config.clone());
    let mut ctx = ToolContext {
        user_id: "11111111-1111-4111-8111-111111111111".into(),
        ..ToolContext::default()
    };
    let run = |name: &str, args: Value, ctx: &ToolContext| {
        group.run(name, args.as_object().unwrap(), ctx)
    };
    let refused = |r: Result<Value, ToolError>| matches!(r, Err(ToolError::NotExecuted(m)) if m.contains("outside"));

    let files = WorkspaceFs::for_agent(&config, &ctx).unwrap().root;
    let url = format!("file://{}", at("outside"));
    for source in [
        at("outside"),
        url.clone(),
        "../../../../../../outside".into(),
    ] {
        assert!(
            refused(run("clone", json!({"url": source}), &ctx)),
            "{source}"
        );
    }
    assert!(refused(run(
        "log",
        json!({"path": at("repo/source")}),
        &ctx
    )));

    ctx.project_path = Some(at("repo"));
    run("clone", json!({"url": "source", "path": "copy"}), &ctx).unwrap();
    assert!(base.join("repo/copy/.git").is_dir());
    let log = run("log", json!({"path": "copy"}), &ctx).unwrap();
    assert!(log.to_string().contains("repo/source"), "{log}");
    for path in [at("outside"), "../outside".into()] {
        assert!(refused(run("log", json!({"path": path}), &ctx)), "{path}");
        let fresh = format!("{path}-new");
        let clone = run("clone", json!({"url": "source", "path": fresh}), &ctx);
        assert!(refused(clone), "{fresh}");
    }
    assert!(!base.join("outside-new").exists());

    ctx.project_path = None;
    std::fs::create_dir_all(&files).unwrap();
    std::fs::rename(base.join("repo/source"), Path::new(&files).join("mine")).unwrap();
    run("clone", json!({"url": "./mine", "path": "again"}), &ctx).unwrap();
    assert!(Path::new(&files).join("again/.git").is_dir());
}

/// git as a user runs it, to set repositories up and look at them.
fn real_git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "git {args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A commit `message` in the repository at `dir`, made when missing.
fn commit(dir: &Path, message: &str) {
    std::fs::create_dir_all(dir).unwrap();
    if !dir.join(".git").exists() {
        real_git(dir, &["init", "-q", "-b", "main"]);
    }
    std::fs::write(dir.join("a.txt"), message).unwrap();
    real_git(dir, &["add", "-A"]);
    real_git(dir, &["commit", "-qm", message]);
}

/// One user's workspace beside a folder they may not use, with real git.
struct Bounds {
    _dir: tempfile::TempDir,
    base: std::path::PathBuf,
    files: std::path::PathBuf,
    group: Git,
    ctx: ToolContext,
}

impl Bounds {
    /// `outside/repo` and `outside/repo.git` hold a commit named "private".
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let config = WorkspaceConfig {
            root_path: base.join("root").to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: false,
        };
        let ctx = ToolContext {
            user_id: "11111111-1111-4111-8111-111111111111".into(),
            ..ToolContext::default()
        };
        let files = WorkspaceFs::for_agent(&config, &ctx).unwrap().root.into();
        let out = Self {
            _dir: dir,
            base,
            files,
            group: Git::new().in_workspace(config),
            ctx,
        };
        commit(&out.base.join("outside/repo"), "private");
        real_git(
            &out.base,
            &["clone", "-q", "--bare", "outside/repo", "outside/repo.git"],
        );
        std::fs::create_dir_all(&out.files).unwrap();
        out
    }

    fn outside(&self, name: &str) -> String {
        self.base.join("outside").join(name).display().to_string()
    }

    fn run(&self, name: &str, args: &Value) -> Result<Value, ToolError> {
        self.group.run(name, args.as_object().unwrap(), &self.ctx)
    }

    /// The call is refused before git works on anything.
    fn refused(&self, name: &str, args: &Value) {
        match self.run(name, args) {
            Err(ToolError::NotExecuted(_)) => {}
            other => panic!("{name} {args}: {other:?}"),
        }
    }
}

#[test]
fn a_clone_reads_only_the_repository_that_was_checked() {
    let t = Bounds::new();
    commit(&t.files.join("mine"), "mine");
    // Each into a folder of its own, which stays absent.
    let tried = std::cell::Cell::new(0);
    let refused = |url: String| {
        tried.set(tried.get() + 1);
        let path = format!("a{}", tried.get());
        t.refused("clone", &json!({"url": url, "path": path}));
        assert!(!t.files.join(&path).exists(), "{url}");
    };
    // The path a URL parser reads is allowed; the one git reads is not.
    let up = "../".repeat(t.files.components().count());
    std::fs::create_dir_all(t.files.join("x?")).unwrap();
    std::fs::create_dir_all(t.files.join("x#")).unwrap();
    for mark in ['?', '#'] {
        let away = format!("{up}{}", t.outside("repo").trim_start_matches('/'));
        let url = format!("file://{}/x{mark}/{away}", t.files.display());
        refused(url);
    }
    refused(format!(
        "file://localhost{}",
        t.files.join("mine").display()
    ));
    // git adds `.git` to a name that is missing, or is not a repository.
    std::os::unix::fs::symlink(t.outside("repo.git"), t.files.join("y.git")).unwrap();
    refused("./y".into());
    std::fs::create_dir(t.files.join("y")).unwrap();
    refused("./y".into());
    refused("./missing".into());
    // A source that is not what it seems.
    std::fs::create_dir(t.files.join("pointer")).unwrap();
    let pointer = format!("gitdir: {}/.git\n", t.outside("repo"));
    std::fs::write(t.files.join("pointer/.git"), &pointer).unwrap();
    std::fs::write(t.files.join("file"), &pointer).unwrap();
    refused("./pointer".into());
    refused("./file".into());

    // Ordinary clones: a path, a file URL with an escape and a depth, a bare
    // repository by its short name, and a bundle.
    commit(&t.files.join("mine"), "again");
    real_git(&t.files, &["clone", "-q", "--bare", "mine", "bare.git"]);
    real_git(
        &t.files.join("mine"),
        &["bundle", "create", "-q", "../b.bundle", "--all"],
    );
    let url = format!("file://{}/m%69ne", t.files.display());
    for (i, (args, commits)) in [
        (json!({"url": "./mine"}), "2"),
        (json!({"url": url, "depth": 1}), "1"),
        (json!({"url": "./bare"}), "2"),
        (json!({"url": "./b.bundle"}), "2"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = args;
        args["path"] = json!(format!("copy{i}"));
        t.run("clone", &args).unwrap();
        let copy = t.files.join(format!("copy{i}"));
        assert_eq!(
            real_git(&copy, &["rev-list", "--count", "--all"]),
            commits,
            "{args}"
        );
    }
}

#[test]
fn a_run_stays_in_a_repository_inside_the_folders() {
    let t = Bounds::new();
    let outside = t.outside("repo");
    let make = |name: &str| {
        let dir = t.files.join(name);
        commit(&dir, "mine");
        dir
    };
    std::fs::create_dir(t.files.join("pointer")).unwrap();
    std::fs::write(
        t.files.join("pointer/.git"),
        format!("gitdir: {outside}/.git\n"),
    )
    .unwrap();
    let tree = make("tree");
    real_git(&tree, &["config", "core.worktree", &outside]);
    let common = make("common");
    std::fs::write(common.join(".git/commondir"), format!("{outside}/.git\n")).unwrap();
    let borrow = make("borrow");
    std::fs::write(
        borrow.join(".git/objects/info/alternates"),
        format!("# note\n../../../nothing\n{outside}/.git/objects\n"),
    )
    .unwrap();
    let linked = make("linked");
    std::fs::remove_dir_all(linked.join(".git/refs")).unwrap();
    std::os::unix::fs::symlink(format!("{outside}/.git/refs"), linked.join(".git/refs")).unwrap();
    // A pretended worktree: its own record says so, the other repository not.
    let fake = t.files.join("fake");
    let record = t.files.join("record/worktrees/fake");
    std::fs::create_dir_all(&fake).unwrap();
    std::fs::create_dir_all(&record).unwrap();
    std::fs::write(fake.join(".git"), format!("gitdir: {}\n", record.display())).unwrap();
    std::fs::write(record.join("gitdir"), format!("{}/.git\n", fake.display())).unwrap();
    std::fs::write(record.join("commondir"), format!("{outside}/.git\n")).unwrap();
    std::fs::write(record.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    // A submodule whose directory is another repository.
    let host = make("host");
    commit(&t.files.join("part"), "part");
    real_git(&host, &["submodule", "--quiet", "add", "../part", "sub"]);
    real_git(&host, &["commit", "-qm", "sub"]);
    std::fs::write(host.join("sub/.git"), format!("gitdir: {outside}/.git\n")).unwrap();

    for name in [
        "pointer", "tree", "common", "borrow", "linked", "fake", "host",
    ] {
        for (action, extra) in [
            ("log", json!({})),
            ("status", json!({})),
            ("add", json!({"files": "."})),
            ("reset", json!({"mode": "hard"})),
        ] {
            let mut args = extra;
            args["path"] = json!(name);
            t.refused(action, &args);
        }
    }
    // A repository above the workspace is not the workspace's.
    std::fs::create_dir(t.files.join("plain")).unwrap();
    commit(&t.base, "above");
    t.refused("log", &json!({"path": "plain"}));
    assert_eq!(
        real_git(Path::new(&outside), &["status", "--porcelain"]),
        ""
    );

    // Ordinary repositories: one, a folder in it, its own worktree, a shared
    // clone inside the workspace, a submodule.
    let mine = make("mine");
    std::fs::create_dir(mine.join("deep")).unwrap();
    real_git(&mine, &["worktree", "add", "-q", "../mine-tree"]);
    real_git(&t.files, &["clone", "-q", "--shared", "mine", "shared"]);
    real_git(&mine, &["submodule", "--quiet", "add", "../part", "sub"]);
    for name in ["mine", "mine/deep", "mine-tree", "shared", "mine/sub"] {
        t.run("status", &json!({"path": name})).unwrap();
        assert!(t.run("log", &json!({"path": name})).unwrap()[0].is_object());
    }
}

/// A child or lane works in a worktree the server made elsewhere of a
/// repository that is not among its own folders.
#[test]
fn a_worktree_its_repository_registered_still_works() {
    let mut t = Bounds::new();
    let repo = t.base.join("outside/repo");
    let lane = t.base.join("lanes/one");
    let path = lane.display().to_string();
    real_git(&repo, &["worktree", "add", "-q", "-b", "lane", &path]);
    t.ctx.project_path = Some(path);
    real_git(&repo, &["config", "user.name", "t"]);
    real_git(&repo, &["config", "user.email", "t@example.com"]);
    std::fs::write(lane.join("new.txt"), "new").unwrap();
    let status = t.run("status", &json!({})).unwrap();
    assert_eq!(status["untracked"], json!(["new.txt"]));
    t.run("add", &json!({"files": "new.txt"})).unwrap();
    t.run("commit", &json!({"message": "lane work"})).unwrap();
    assert_eq!(
        real_git(&repo, &["log", "-1", "--format=%s", "lane"]),
        "lane work"
    );
    t.refused("log", &json!({"path": repo.display().to_string()}));
}

#[test]
fn a_pull_and_a_push_reach_only_local_repositories_inside_the_folders() {
    let t = Bounds::new();
    let outside = t.outside("repo.git");
    real_git(&t.files, &["init", "-q", "--bare", "-b", "main", "hub.git"]);
    let work = t.files.join("work");
    commit(&work, "one");
    for (key, value) in [("user.name", "t"), ("user.email", "t@example.com")] {
        real_git(&work, &["config", key, value]);
    }
    let before = real_git(Path::new(&outside), &["rev-parse", "main"]);
    std::os::unix::fs::symlink(&outside, t.files.join("link.git")).unwrap();
    let config = std::fs::read_to_string(work.join(".git/config")).unwrap();
    for extra in [
        format!("[remote \"r\"]\n\turl = {outside}\n"),
        format!("[remote \"r\"]\n\turl = file://{outside}\n"),
        "[remote \"r\"]\n\turl = ../link\n".to_owned(),
        "[remote \"r\"]\n\turl = ~/repo\n".to_owned(),
        format!(
            "[remote \"r\"]\n\turl = https://host.example/r\n[url \"{outside}\"]\n\tinsteadOf = https://host.example/r\n"
        ),
        format!("[remote \"x\"]\n\turl = {outside}\n[remotes]\n\tr = x\n"),
    ] {
        std::fs::write(work.join(".git/config"), format!("{config}{extra}")).unwrap();
        for action in ["pull", "push"] {
            t.refused(
                action,
                &json!({"path": "work", "remote": "r", "branch": "main"}),
            );
        }
    }
    // Only the push goes elsewhere.
    for extra in [
        format!("[remote \"r\"]\n\turl = ../hub.git\n\tpushurl = {outside}\n"),
        format!(
            "[remote \"r\"]\n\turl = ../hub.git\n[url \"{outside}\"]\n\tpushInsteadOf = ../hub.git\n"
        ),
    ] {
        std::fs::write(work.join(".git/config"), format!("{config}{extra}")).unwrap();
        t.refused(
            "push",
            &json!({"path": "work", "remote": "r", "branch": "main"}),
        );
    }
    // A partial clone fetches what it misses during any command.
    let promised = format!("[remote \"r\"]\n\turl = {outside}\n\tpromisor = true\n");
    std::fs::write(work.join(".git/config"), format!("{config}{promised}")).unwrap();
    t.refused("pull", &json!({"path": "work", "remote": "../hub.git"}));
    std::fs::write(work.join(".git/config"), &config).unwrap();
    // As a path or URL of the call's own.
    for remote in [
        outside.clone(),
        format!("file://{outside}"),
        "../link".into(),
    ] {
        for action in ["pull", "push"] {
            t.refused(
                action,
                &json!({"path": "work", "remote": remote, "branch": "main"}),
            );
        }
    }
    assert_eq!(
        real_git(Path::new(&outside), &["rev-parse", "main"]),
        before
    );

    // Ordinary: push to and pull from a repository in the workspace, from a
    // folder below the top too, where the path still counts from the top.
    real_git(&work, &["remote", "add", "origin", "../hub"]);
    std::fs::create_dir(work.join("deep")).unwrap();
    let push = json!({"path": "work/deep", "branch": "main", "setUpstream": true});
    t.run("push", &push).unwrap();
    t.run("clone", &json!({"url": "./hub.git", "path": "second"}))
        .unwrap();
    commit(&t.files.join("second"), "two");
    t.run("push", &json!({"path": "second"})).unwrap();
    t.run("pull", &json!({"path": "work", "branch": "main"}))
        .unwrap();
    assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "two");
}

/// What a push reaches is what git makes of the remote, whatever its name
/// looks like, and every one of its URLs.
#[test]
fn a_push_reaches_only_what_was_checked_whatever_the_remote_is_called() {
    let t = Bounds::new();
    let outside = t.outside("repo.git");
    real_git(Path::new(&outside), &["branch", "extra"]);
    let (work, hub) = (t.files.join("work"), t.files.join("hub.git"));
    commit(&work, "one");
    real_git(&t.files, &["clone", "-q", "--bare", "work", "hub.git"]);
    let ran = t.base.join("ran");
    for repo in [Path::new(&outside), &hub] {
        for hook in ["pre-receive", "update", "post-receive"] {
            let file = repo.join("hooks").join(hook);
            std::fs::create_dir_all(repo.join("hooks")).unwrap();
            std::fs::write(&file, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&file, mode).unwrap();
        }
    }
    let config = std::fs::read_to_string(work.join(".git/config")).unwrap();
    let web = "http://127.0.0.1:1/x";
    // A push of the remote's own refspec deletes a branch and sends nothing.
    let push = |remote: &str| json!({"path": "work", "remote": remote});
    let deletes = "\tpush = :refs/heads/extra\n";
    for name in ["r", "a/b", web] {
        for urls in [
            format!("url = {web}\n\tpushurl = {outside}"),
            format!("pushurl = {outside}"),
            format!("url = {web}\n\turl = {outside}"),
        ] {
            let extra = format!("[remote \"{name}\"]\n\t{urls}\n{deletes}");
            std::fs::write(work.join(".git/config"), format!("{config}{extra}")).unwrap();
            t.refused("push", &push(name));
        }
        // One that may be reached runs none of its hooks.
        real_git(&hub, &["branch", "-f", "extra", "HEAD"]);
        let extra =
            format!("[remote \"{name}\"]\n\turl = {web}\n\tpushurl = ../hub.git\n{deletes}");
        std::fs::write(work.join(".git/config"), format!("{config}{extra}")).unwrap();
        t.run("push", &push(name)).unwrap();
        assert_eq!(real_git(&hub, &["branch", "--list", "extra"]), "");
        assert!(!ran.exists());
    }
    real_git(Path::new(&outside), &["rev-parse", "extra"]);
}

/// git would take the URL it pushes to for the name of a remote when it
/// negotiates, and fetch from the URL of that one.
#[test]
fn a_push_negotiates_with_no_other_remote() {
    let t = Bounds::new();
    let work = t.files.join("work");
    commit(&work, "one");
    real_git(&t.files, &["clone", "-q", "--bare", "work", "hub.git"]);
    commit(&work, "two");
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let url = format!("http://{}/x", other.local_addr().unwrap());
    real_git(&work, &["config", "push.negotiate", "true"]);
    real_git(&work, &["config", "http.lowSpeedLimit", "1"]);
    real_git(&work, &["config", "http.lowSpeedTime", "1"]);
    real_git(&work, &["remote", "add", "r", "../hub.git"]);
    real_git(&work, &["config", "remote.../hub.git.url", &url]);
    t.run(
        "push",
        &json!({"path": "work", "remote": "r", "branch": "main:new"}),
    )
    .unwrap();
    assert!(other.accept().is_err(), "it connected to {url}");
}

#[test]
fn a_receiver_found_by_its_short_name_runs_none_of_its_programs() {
    let t = Bounds::new();
    let (work, hub) = (t.files.join("work"), t.files.join("hub.git"));
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join(".gitattributes"), "*.txt filter=own\n").unwrap();
    commit(&work, "one");
    real_git(&t.files, &["clone", "-q", "work", "hub.git"]);
    let ran = t.base.join("ran");
    let program = format!("touch '{}'; cat", ran.display());
    real_git(
        &hub,
        &["config", "receive.denyCurrentBranch", "updateInstead"],
    );
    real_git(&hub, &["config", "filter.own.smudge", &program]);
    real_git(&hub, &["config", "filter.own.clean", &program]);
    commit(&work, "two");
    t.run(
        "push",
        &json!({"path": "work", "remote": "../hub", "branch": "main"}),
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(hub.join("a.txt")).unwrap(), "two");
    assert!(!ran.exists());
}

/// What the settings of a repository, `config`, do in a workspace that also
/// has a repository to pull from, two commits apart in both.
struct Planted {
    t: Bounds,
    work: std::path::PathBuf,
    ran: std::path::PathBuf,
}

impl Planted {
    fn new() -> Self {
        let t = Bounds::new();
        let work = t.files.join("work");
        commit(&t.files.join("hub"), "one");
        real_git(&t.files, &["clone", "-q", "hub", "work"]);
        std::fs::write(t.files.join("hub/theirs"), "").unwrap();
        commit(&t.files.join("hub"), "two");
        std::fs::write(work.join("ours"), "").unwrap();
        real_git(&work, &["add", "-A"]);
        real_git(&work, &["commit", "-qm", "ours"]);
        let ran = t.base.join("ran");
        let out = Self { t, work, ran };
        out.plant("[user]\n\tname = t\n\temail = t@example.com\n[pull]\n\trebase = false\n");
        out
    }
    fn plant(&self, config: &str) {
        let file = self.work.join(".git/config");
        let text = std::fs::read_to_string(&file).unwrap() + config;
        std::fs::write(file, text).unwrap();
    }
    fn program(&self) -> String {
        format!("touch '{}'; cat", self.ran.display())
    }
    fn run(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        let mut args = args;
        args["path"] = json!("work");
        self.t.run(name, &args)
    }
    fn refused_for(&self, name: &str, args: Value, key: &str) {
        match self.run(name, args) {
            Err(ToolError::NotExecuted(why)) => assert!(why.contains(key), "{why}"),
            other => panic!("{name}: {other:?}"),
        }
        assert!(!self.ran.exists());
    }
}

#[test]
fn merge_options_of_a_repository_name_no_file() {
    let p = Planted::new();
    let secret = p.t.base.join("secret");
    std::fs::write(&secret, "a server's secret").unwrap();
    p.plant(&format!(
        "[branch \"main\"]\n\tmergeOptions = --no-commit -F {}\n",
        secret.display()
    ));
    p.run("pull", json!({"branch": "main"})).unwrap();
    assert!(!p.work.join(".git/MERGE_MSG").exists());
    let log = real_git(&p.work, &["log", "-1", "--format=%P %B"]);
    assert!(
        log.contains("Merge branch") && !log.contains("secret"),
        "{log}"
    );
}

#[test]
fn the_steps_of_a_rebase_are_not_the_repositorys() {
    let p = Planted::new();
    p.plant(&format!(
        "[pull]\n\trebase = true\n[rebase]\n\tinstructionFormat = \"%s%nexec touch {}\"\n",
        p.ran.display()
    ));
    p.run("pull", json!({"branch": "main"})).unwrap();
    assert!(!p.ran.exists());
    let log = real_git(&p.work, &["log", "--format=%s"]);
    assert!(log.starts_with("ours\ntwo\n"), "{log}");
}

#[test]
fn a_pull_writes_no_file_a_repository_names() {
    let p = Planted::new();
    let jar = p.t.base.join("jar");
    std::fs::write(&jar, "kept").unwrap();
    p.plant(&format!(
        "[http]\n\tcookieFile = {}\n\tsaveCookies = true\n[remote \"r\"]\n\turl = http://127.0.0.1:1/r\n",
        jar.display()
    ));
    p.refused_for(
        "pull",
        json!({"remote": "r", "branch": "main"}),
        "http.cookiefile",
    );
    assert_eq!(std::fs::read_to_string(&jar).unwrap(), "kept");
    // It means nothing to a run that does not connect.
    p.run("status", json!({})).unwrap();
}

#[test]
fn a_repository_starts_no_housekeeping_and_no_program_in_it() {
    let p = Planted::new();
    let packs = || {
        std::fs::read_dir(p.work.join(".git/objects/pack"))
            .unwrap()
            .filter(|f| {
                let path = f.as_ref().unwrap().path();
                path.extension().is_some_and(|e| e == "pack")
            })
            .count()
    };
    real_git(&p.work, &["repack", "-q"]);
    std::fs::write(p.work.join("more"), "").unwrap();
    real_git(&p.work, &["add", "-A"]);
    real_git(&p.work, &["-c", "gc.auto=0", "commit", "-qm", "more"]);
    real_git(&p.work, &["repack", "-q"]);
    let before = packs();
    assert!(before > 1);
    p.plant("[gc]\n\tauto = 1\n\tautoPackLimit = 1\n\tautoDetach = false\n");
    p.run("pull", json!({"branch": "main"})).unwrap();
    assert_eq!(packs(), before);
    p.plant(&format!(
        "[gc]\n\trecentObjectsHook = \"{}\"\n",
        p.program()
    ));
    p.refused_for("commit", json!({"message": "x"}), "gc.recentobjectshook");
}

#[test]
fn a_nested_repository_that_becomes_a_submodule_runs_nothing() {
    let p = Planted::new();
    let (work, sub) = (&p.work, p.work.join("sub"));
    commit(&p.t.files.join("part"), "part");
    real_git(work, &["switch", "-qc", "with"]);
    real_git(work, &["submodule", "--quiet", "add", "../part", "sub"]);
    real_git(work, &["commit", "-qm", "sub"]);
    real_git(work, &["switch", "-q", "main"]);
    let _ = std::fs::remove_dir_all(&sub);
    real_git(work, &["clone", "-q", "../part", "sub"]);
    std::fs::write(sub.join(".gitattributes"), "*.txt filter=f\n").unwrap();
    std::fs::write(sub.join("a.txt"), "tarp").unwrap();
    real_git(&sub, &["config", "filter.f.clean", &p.program()]);
    p.run("checkout", json!({"target": "with"})).unwrap();
    p.run("status", json!({})).unwrap();
    assert!(!p.ran.exists());
    // One whose directory is elsewhere is not entered at all.
    real_git(work, &["switch", "-q", "main"]);
    let _ = std::fs::remove_file(&p.ran);
    std::fs::remove_dir_all(sub.join(".git")).unwrap();
    let away = format!("gitdir: {}/.git\n", p.t.outside("repo"));
    std::fs::write(sub.join(".git"), away).unwrap();
    p.refused_for("checkout", json!({"target": "with"}), "outside");
}

#[test]
fn a_repository_that_includes_a_file_is_refused_without_its_content() {
    let p = Planted::new();
    let other = p.t.base.join("other");
    std::fs::write(&other, "[remote \"r\"]\n\turl = https://u:hidden@h/r\n").unwrap();
    p.plant(&format!("[include]\n\tpath = {}\n", other.display()));
    for (name, args) in [("status", json!({})), ("pull", json!({"remote": "r"}))] {
        let answer = format!("{:?}", p.run(name, args.clone()));
        assert!(!answer.contains("hidden"), "{answer}");
        p.refused_for(name, args, "include.path");
    }
}

/// The repository a pull or clone reads is somebody's as well.
#[test]
fn the_settings_of_a_source_on_this_machine_count_too() {
    let p = Planted::new();
    let file = p.t.files.join("hub/.git/config");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text.clone() + "[made]\n\tup = 1\n").unwrap();
    p.refused_for("pull", json!({"branch": "main"}), "made.up");
    let url = format!("file://{}/hub", p.t.files.display());
    let clone = json!({"url": url, "path": "copy"});
    p.t.refused("clone", &clone);
    std::fs::write(&file, text).unwrap();
    p.run("pull", json!({"branch": "main"})).unwrap();
    p.t.run("clone", &clone).unwrap();
}

/// The settings that git, `git lfs install --local`, `gh repo clone` and
/// editors write, and common ones of people, stand in no command's way.
#[test]
fn an_ordinary_repository_works_through_every_command() {
    let p = Planted::new();
    commit(&p.t.files.join("part"), "part");
    p.plant(concat!(
        "[lfs]\n\trepositoryformatversion = 0\n",
        "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n",
        "\tprocess = git-lfs filter-process\n\trequired = true\n",
        "[remote \"upstream\"]\n\turl = https://github.com/o/r.git\n",
        "\tfetch = +refs/heads/main:refs/remotes/upstream/main\n\tgh-resolved = base\n",
        "[branch \"main\"]\n\tvscode-merge-base = origin/main\n\tgh-merge-base = main\n",
        "[alias]\n\tst = status\n[color]\n\tui = auto\n[gui]\n\twmstate = normal\n",
        "[advice]\n\tdetachedHead = false\n[rerere]\n\tenabled = true\n",
        "[core]\n\thooksPath = .husky\n\tautocrlf = input\n\texcludesFile = ~/.ignore\n",
        "[push]\n\tdefault = simple\n[commit]\n\tgpgSign = true\n",
    ));
    real_git(&p.work, &["submodule", "--quiet", "add", "../part", "sub"]);
    std::fs::write(p.work.join(".gitattributes"), "*.bin filter=lfs\n").unwrap();
    std::fs::write(p.work.join("large.bin"), "x").unwrap();
    std::fs::write(p.work.join(".git/hooks/pre-commit"), "exit 1").unwrap();
    p.run("add", json!({"files": "."})).unwrap();
    p.run("commit", json!({"message": "all"})).unwrap();
    p.run("pull", json!({"branch": "main"})).unwrap();
    assert!(p.work.join("theirs").exists());
    p.run("branch", json!({"name": "topic", "checkout": true}))
        .unwrap();
    std::fs::write(p.work.join("a.txt"), "changed").unwrap();
    p.run("diff", json!({})).unwrap();
    p.run("stash", json!({})).unwrap();
    p.run("stash", json!({"action": "pop"})).unwrap();
    p.run("reset", json!({"mode": "hard"})).unwrap();
    p.run("checkout", json!({"target": "main"})).unwrap();
    p.run("push", json!({"branch": "topic"})).unwrap();
    assert_eq!(p.run("status", json!({})).unwrap()["modified"], json!([]));
    p.t.run("clone", &json!({"url": "./work", "path": "again"}))
        .unwrap();
    assert!(p.t.files.join("again/theirs").exists());
}

/// Whoever can write the folder of a clone has no say in how it is made.
#[test]
fn a_clone_takes_no_settings_from_its_folder_while_it_is_made() {
    let t = Bounds::new();
    let source = t.files.join("source");
    commit(&source, "one");
    std::fs::write(source.join(".gitattributes"), "*.txt filter=f\n").unwrap();
    commit(&source, "two");
    let head = real_git(&source, &["rev-parse", "HEAD"]);
    real_git(&source, &["pack-refs", "--all"]);
    // git waits at this file, while the clone's own configuration exists.
    let gate = source.join(".git/refs/heads/main");
    let made = std::process::Command::new("mkfifo").arg(&gate).status();
    assert!(made.unwrap().success());
    let (marker, config) = (t.base.join("ran"), t.files.join("copy/.git/config"));
    let planted = format!(
        "[filter \"f\"]\n\tsmudge = \"touch '{}'; cat\"\n",
        marker.display()
    );
    std::thread::spawn(move || {
        loop {
            let mut open = std::fs::OpenOptions::new().write(true).open(&gate).unwrap();
            if let Ok(text) = std::fs::read_to_string(&config)
                && !text.contains("smudge")
            {
                let _ = std::fs::write(&config, text + &planted);
            }
            let _ = std::io::Write::write_all(&mut open, format!("{head}\n").as_bytes());
            drop(open);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
    let url = format!("file://{}", source.display());
    t.run("clone", &json!({"url": url, "path": "copy"}))
        .unwrap();
    let copy = t.files.join("copy");
    assert_eq!(std::fs::read_to_string(copy.join("a.txt")).unwrap(), "two");
    assert!(!marker.exists());
    assert_eq!(real_git(&copy, &["status", "--porcelain"]), "");
    assert_eq!(
        real_git(&copy, &["rev-parse", "--abbrev-ref", "main@{upstream}"]),
        "origin/main"
    );
    // Nothing is left of the place it was made in.
    let left = std::fs::read_dir(t.base.join("root")).unwrap();
    assert!(left.flatten().all(|e| e.file_name() == "users"));
}

/// An empty repository, and a folder that is taken.
#[test]
fn a_clone_ends_as_git_ends_it() {
    let t = Bounds::new();
    real_git(
        &t.files,
        &["init", "-q", "--bare", "-b", "trunk", "empty.git"],
    );
    t.run("clone", &json!({"url": "./empty.git", "path": "a/b"}))
        .unwrap();
    let copy = t.files.join("a/b");
    assert_eq!(
        real_git(&copy, &["symbolic-ref", "HEAD"]),
        "refs/heads/trunk"
    );
    let again = t.run("clone", &json!({"url": "./empty.git", "path": "a/b"}));
    let Err(ToolError::Failed(said)) = again else {
        panic!("{again:?}");
    };
    assert!(said.contains("already exists and is not an empty directory"));
    // An upstream git records with the first push.
    commit(&copy, "one");
    t.run(
        "push",
        &json!({"path": "a/b", "branch": "trunk", "setUpstream": true}),
    )
    .unwrap();
    assert_eq!(
        real_git(&copy, &["rev-parse", "--abbrev-ref", "trunk@{upstream}"]),
        "origin/trunk"
    );
}

/// A host environment has no boundary of its own: git keeps to its folders
/// and judges the repositories in them as it does without an environment.
#[test]
fn a_host_environment_checks_what_git_works_with() {
    use octipus_tools::environment::{Backend, ExecutionEnvironment};
    let t = Bounds::new();
    let (inside, outside) = (t.base.join("inside"), t.base.join("outside"));
    let ctx = ToolContext {
        environment: Some(ExecutionEnvironment {
            backend: Backend::Host,
            roots: vec![inside.to_string_lossy().into_owned()],
            ..ExecutionEnvironment::default()
        }),
        ..t.ctx.clone()
    };
    let run = |name: &str, args: Value| t.group.run(name, args.as_object().unwrap(), &ctx);
    commit(&outside, "secret");
    commit(&inside.join("repo"), "one");

    // Ordinary work, in the environment's folder.
    let repo = inside.join("repo");
    real_git(&repo, &["config", "user.name", "t"]);
    real_git(&repo, &["config", "user.email", "t@example.com"]);
    std::fs::write(inside.join("repo/b.txt"), "b").unwrap();
    run("add", json!({"path": "repo", "files": ["b.txt"]})).unwrap();
    run("commit", json!({"path": "repo", "message": "two"})).unwrap();
    run("clone", json!({"url": "./repo", "path": "copy"})).unwrap();
    assert!(inside.join("copy/b.txt").exists());
    run("pull", json!({"path": "copy"})).unwrap();

    // A repository elsewhere, a source elsewhere, a destination elsewhere.
    std::fs::create_dir(inside.join("link")).unwrap();
    let pointer = format!("gitdir: {}\n", outside.join(".git").display());
    std::fs::write(inside.join("link/.git"), pointer).unwrap();
    for (name, args) in [
        ("log", json!({"path": "link"})),
        ("clone", json!({"url": "../outside", "path": "c1"})),
        ("clone", json!({"url": "./repo", "path": "../outside/c2"})),
    ] {
        let said = run(name, args.clone());
        assert!(
            matches!(&said, Err(ToolError::NotExecuted(m)) if m.contains("outside")),
            "{name} {args}: {said:?}"
        );
    }
    assert!(!outside.join("c2").exists());

    // The settings of a submodule count.
    let marker = t.base.join("ran");
    commit(&inside.join("inner"), "inner");
    real_git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            "../inner",
            "sub",
        ],
    );
    let sub = repo.join("sub");
    std::fs::write(sub.join(".gitattributes"), "*.txt filter=f\n").unwrap();
    std::fs::write(sub.join("a.txt"), "other").unwrap();
    let program = format!("touch '{}'; cat", marker.display());
    real_git(&sub, &["config", "filter.f.clean", &program]);
    let said = run("status", json!({"path": "repo"}));
    assert!(!marker.exists(), "{said:?}");
    real_git(&repo, &["status"]);
    assert!(marker.exists(), "git itself runs it");
}

/// Refuses every host but `git.example`.
struct OneHost;

impl octipus_tools::git::EgressJudge for OneHost {
    fn refuses(
        &self,
        _ctx: &ToolContext,
        target: &EgressTarget,
    ) -> Option<octipus_tools::git::Denial> {
        (target.host != "git.example").then(|| octipus_tools::git::Denial {
            host: target.host.clone(),
            rule: "test".into(),
        })
    }
}

/// The URL that is judged is the one git connects to, whatever the project
/// the clone is asked for in says about URLs.
#[test]
fn a_clone_is_judged_by_the_url_it_connects_to() {
    let mut t = Bounds::new();
    let config = WorkspaceConfig {
        root_path: t.base.join("root").to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: false,
    };
    t.group = Git::with_egress(std::sync::Arc::new(OneHost)).in_workspace(config);
    let project = t.files.join("project");
    commit(&project, "one");
    real_git(
        &project,
        &[
            "config",
            "url.https://git.example/.insteadOf",
            "http://127.0.0.1:1/",
        ],
    );
    t.ctx.project_path = Some(project.to_string_lossy().into_owned());
    let said = t.run(
        "clone",
        &json!({"url": "http://127.0.0.1:1/r.git", "path": "copy"}),
    );
    assert!(
        matches!(&said, Err(ToolError::Failed(m)) if m.contains("denied by the operator's egress policy")),
        "{said:?}"
    );
}

/// Without its source a partial clone still answers what it can, and says
/// why it cannot do more. Nothing is fetched from outside the folders.
#[test]
fn a_partial_clone_works_without_its_source() {
    let t = Bounds::new();
    let source = t.files.join("source");
    commit(&source, "one");
    commit(&source, "two");
    let private = t.outside("repo");
    real_git(
        Path::new(&private),
        &["config", "uploadpack.allowFilter", "true"],
    );
    real_git(&source, &["config", "uploadpack.allowFilter", "true"]);
    let from = format!("file://{}", source.display());
    real_git(
        &t.files,
        &["clone", "-q", "--filter=blob:none", &from, "copy"],
    );
    let copy = t.files.join("copy");
    std::fs::rename(&source, t.files.join("moved")).unwrap();
    let run = |name: &str, args: Value| {
        let mut args = args;
        args["path"] = json!("copy");
        t.run(name, &args)
    };
    let works = || {
        run("status", json!({})).unwrap();
        run("log", json!({})).unwrap();
        let said = run("checkout", json!({"target": "HEAD~1"}));
        assert!(
            matches!(&said, Err(ToolError::Failed(m)) if m.contains("partial clone")),
            "{said:?}"
        );
    };
    works();
    real_git(&copy, &["remote", "set-url", "origin", &private]);
    works();
    real_git(&copy, &["remote", "remove", "origin"]);
    real_git(&copy, &["config", "core.repositoryFormatVersion", "1"]);
    real_git(&copy, &["config", "extensions.partialClone", "origin"]);
    run("status", json!({})).unwrap();
    run("log", json!({})).unwrap();
    run("checkout", json!({"target": "HEAD~1"})).unwrap_err();
    // A pull from another repository does not need it.
    real_git(&copy, &["remote", "add", "new", "../moved"]);
    real_git(&copy, &["checkout", "-q", "main"]);
    run("pull", json!({"remote": "new", "branch": "main"})).unwrap();
    // One that promises nothing any more.
    real_git(&copy, &["config", "--unset", "extensions.partialClone"]);
    real_git(&copy, &["config", "remote.old.url", &private]);
    real_git(&copy, &["config", "remote.old.promisor", "false"]);
    run("pull", json!({"remote": "new", "branch": "main"})).unwrap();
}

/// A partial clone also connects to the remote that promised what it misses,
/// and a submodule to its own.
#[test]
fn a_promisor_is_judged_like_the_remote_that_is_named() {
    let mut t = Bounds::new();
    let config = WorkspaceConfig {
        root_path: t.base.join("root").to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: false,
    };
    t.group = Git::with_egress(std::sync::Arc::new(OneHost)).in_workspace(config);
    let work = t.files.join("work");
    commit(&t.files.join("inner"), "one");
    commit(&work, "one");
    real_git(&work, &["submodule", "--quiet", "add", "../inner", "sub"]);
    real_git(&work, &["commit", "-qm", "sub"]);
    real_git(&t.files, &["clone", "-q", "--bare", "work", "hub.git"]);
    let run = |name: &str| {
        t.run(
            name,
            &json!({"path": "work", "remote": "../hub.git", "branch": "main"}),
        )
    };
    for file in [
        work.join(".git/config"),
        work.join(".git/modules/sub/config"),
    ] {
        let before = std::fs::read_to_string(&file).unwrap();
        for promise in [
            "[remote \"p\"]\n\turl = http://127.0.0.1:1/x\n\tpromisor = true\n",
            "[remote \"p\"]\n\turl = http://127.0.0.1:1/x\n\tpartialCloneFilter = blob:none\n",
            "[extensions]\n\tpartialClone = http://127.0.0.1:1/x\n",
        ] {
            std::fs::write(&file, format!("{before}{promise}")).unwrap();
            for name in ["pull", "push"] {
                let said = run(name);
                assert!(
                    matches!(&said, Err(ToolError::Failed(m)) if m.contains("egress policy")),
                    "{name} {promise}: {said:?}"
                );
            }
        }
        std::fs::write(&file, before).unwrap();
    }
    run("push").unwrap();
    run("pull").unwrap();
}

/// git's answers about a repository are read to their end, also in an
/// environment whose output is cut for the model.
#[test]
fn a_long_configuration_is_judged_to_its_end() {
    use octipus_tools::environment::{Backend, ExecutionEnvironment};
    let t = Bounds::new();
    let inside = t.base.join("inside");
    let repo = inside.join("repo");
    commit(&repo, "one");
    let ctx = ToolContext {
        environment: Some(ExecutionEnvironment {
            backend: Backend::Host,
            roots: vec![inside.to_string_lossy().into_owned()],
            ..ExecutionEnvironment::default()
        }),
        ..t.ctx.clone()
    };
    let status = || {
        let args = json!({"path": "repo"});
        t.group.run("status", args.as_object().unwrap(), &ctx)
    };
    let marker = t.base.join("ran");
    let config = repo.join(".git/config");
    let long = std::fs::read_to_string(&config).unwrap()
        + &format!(
            "[branch \"x\"]\n\tdescription = {}\n",
            "d".repeat(1_100_000)
        );
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=f\n").unwrap();
    std::fs::write(repo.join("a.txt"), "two").unwrap();
    let filter = format!(
        "[filter \"f\"]\n\tclean = \"touch '{}'; cat\"\n",
        marker.display()
    );
    std::fs::write(&config, long.clone() + &filter).unwrap();
    status().unwrap();
    assert!(!marker.exists());
    std::fs::write(&config, long + "[made]\n\tup = 1\n").unwrap();
    let said = status();
    assert!(
        matches!(&said, Err(ToolError::NotExecuted(m)) if m.contains("made.up")),
        "{said:?}"
    );
}

/// A receiver may update the files of the branch that is pushed, but only in
/// the work tree that was checked.
#[test]
fn a_push_updates_no_work_tree_that_was_not_checked() {
    let t = Bounds::new();
    let (work, hub) = (t.files.join("work"), t.files.join("hub.git"));
    commit(&work, "one");
    real_git(&t.files, &["clone", "-q", "--bare", "work", "hub.git"]);
    real_git(
        &hub,
        &["config", "receive.denyCurrentBranch", "updateInstead"],
    );
    let (away, near) = (t.base.join("outside/tree"), t.files.join("near"));
    for (tree, branch) in [(&away, "away"), (&near, "near")] {
        let tree = tree.to_str().unwrap();
        real_git(&hub, &["worktree", "add", "-q", "-b", branch, tree]);
        real_git(&work, &["branch", branch]);
    }
    std::fs::write(work.join("a.txt"), "two").unwrap();
    real_git(&work, &["commit", "-qam", "two"]);
    for branch in ["away", "near"] {
        real_git(&work, &["branch", "-f", branch, "main"]);
    }
    let push = |remote: &str, branch: &str| {
        t.run(
            "push",
            &json!({"path": "work", "remote": remote, "branch": branch}),
        )
    };
    let said = push("../hub.git", "away");
    assert_eq!(std::fs::read_to_string(away.join("a.txt")).unwrap(), "one");
    assert!(
        matches!(&said, Err(ToolError::Failed(m)) if m.contains("was not checked")),
        "{said:?}"
    );
    // The one the remote names, and a branch no work tree has.
    push("../near", "near").unwrap();
    assert_eq!(std::fs::read_to_string(near.join("a.txt")).unwrap(), "two");
    push("../hub.git", "main").unwrap();
}

/// What a partial clone left out comes from its source on this machine, with
/// the settings of the source that were judged.
#[test]
fn a_partial_clone_is_completed_from_a_checked_source() {
    let t = Bounds::new();
    let source = t.files.join("source");
    commit(&source, "one");
    commit(&source, "two");
    real_git(&source, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", source.display());
    for (path, url) in [("copy", url), ("short", "../source".to_owned())] {
        let from = format!("file://{}", source.display());
        real_git(
            &t.files,
            &["clone", "-q", "--filter=blob:none", &from, path],
        );
        let copy = t.files.join(path);
        real_git(&copy, &["remote", "set-url", "origin", &url]);
        t.run("checkout", &json!({"path": path, "target": "HEAD~1"}))
            .unwrap();
        assert_eq!(std::fs::read_to_string(copy.join("a.txt")).unwrap(), "one");
    }
}
