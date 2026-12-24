//! Input and configuration boundaries of the git tool. No network or shared config.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use octipus_tools::git::{
    EgressTarget, RemoteTarget, git_argument, git_count, git_ref_name, git_remote_target,
    neutralizing_args, parse_config_listing, refused_keys, rerouting_repo_config,
    rewrite_insteadof,
};
use octipus_tools::{Git, ToolContext, ToolError, ToolGroup, WorkspaceConfig, WorkspaceFs};
use serde_json::{Value, json};
use std::path::Path;

/// The old line format (`scope TAB key=value`) as `git config -z` prints it.
fn z(lines: &str) -> String {
    lines
        .lines()
        .filter_map(|l| {
            let (scope, kv) = l.split_once('\t')?;
            let (k, v) = kv.split_once('=')?;
            Some(format!("{scope}\0{k}\n{v}\0"))
        })
        .collect()
}

#[test]
fn config_scopes_preserve_subsections_and_deduplicate_only_repository_keys() {
    let entries = parse_config_listing(&z(concat!(
        "not a config entry\n",
        "global\tCore.GitProxy=operator\n",
        "local\tRemote.MixedCase.UploadPack=first\n",
        "worktree\tRemote.MixedCase.UploadPack=second\n",
        "command\tCore.GitProxy=command\n",
        "worktree\tHTTP.Proxy=proxy\n",
        "local\tHTTP.Proxy=duplicate\n",
        "local\tcredential.https://MixedCase.Helper=\n",
    )));
    assert_eq!(entries.len(), 7);
    assert_eq!(entries[1].key, "remote.MixedCase.uploadpack");
    assert_eq!(entries[6].key, "credential.https://MixedCase.helper");
    assert_eq!(entries[6].value, "");
    assert_eq!(refused_keys(&entries), ["remote.MixedCase.uploadpack"]);
    assert_eq!(rerouting_repo_config(&entries), ["http.proxy"]);
    assert!(parse_config_listing("").is_empty());
}

#[test]
fn worktree_overrides_reset_helpers_and_restore_operator_precedence() {
    let entries = parse_config_listing(&z(concat!(
        "system\tcredential.helper=system-helper\n",
        "global\tcredential.helper=global-helper\n",
        "worktree\tcredential.helper=repo-helper\n",
        "local\tcredential.helper=duplicate\n",
        "system\tfilter.LFS.process=system-lfs\n",
        "global\tfilter.LFS.process=global-lfs\n",
        "worktree\tfilter.LFS.process=repo-lfs\n",
        "worktree\tfilter.LFS.required=true\n",
        "global\tcore.sshcommand=operator-ssh\n",
        "worktree\tcore.sshcommand=repo-ssh\n",
        "local\tpull.rebase=true\n",
        "worktree\tpull.rebase= Interactive \n",
    )));
    assert_eq!(
        neutralizing_args(&entries),
        [
            "-c",
            "credential.helper=",
            "-c",
            "credential.helper=system-helper",
            "-c",
            "credential.helper=global-helper",
            "-c",
            "filter.LFS.process=global-lfs",
            "-c",
            "filter.LFS.required=false",
            "-c",
            "core.sshcommand=operator-ssh",
            "-c",
            "pull.rebase=false",
        ]
    );
    assert!(
        neutralizing_args(&parse_config_listing(&z(
            "global\tcore.sshcommand=operator\nlocal\tpull.rebase=true\n"
        )))
        .is_empty()
    );
}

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
        out.commit(&out.base.join("outside/repo"), "private");
        real_git(
            &out.base,
            &["clone", "-q", "--bare", "outside/repo", "outside/repo.git"],
        );
        std::fs::create_dir_all(&out.files).unwrap();
        out
    }

    /// A commit `message` in the repository at `dir`, made when missing.
    fn commit(&self, dir: &Path, message: &str) {
        std::fs::create_dir_all(dir).unwrap();
        if !dir.join(".git").exists() {
            real_git(dir, &["init", "-q", "-b", "main"]);
        }
        std::fs::write(dir.join("a.txt"), message).unwrap();
        real_git(dir, &["add", "-A"]);
        real_git(dir, &["commit", "-qm", message]);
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
    t.commit(&t.files.join("mine"), "mine");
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
    t.commit(&t.files.join("mine"), "again");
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
        t.commit(&dir, "mine");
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
    t.commit(&t.files.join("part"), "part");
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
    t.commit(&t.base, "above");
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
    t.commit(&work, "one");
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
    t.refused("status", &json!({"path": "work"}));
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
    t.commit(&t.files.join("second"), "two");
    t.run("push", &json!({"path": "second"})).unwrap();
    t.run("pull", &json!({"path": "work", "branch": "main"}))
        .unwrap();
    assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "two");
}

#[test]
fn a_receiver_found_by_its_short_name_runs_none_of_its_programs() {
    let t = Bounds::new();
    let (work, hub) = (t.files.join("work"), t.files.join("hub.git"));
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join(".gitattributes"), "*.txt filter=own\n").unwrap();
    t.commit(&work, "one");
    real_git(&t.files, &["clone", "-q", "work", "hub.git"]);
    let ran = t.base.join("ran");
    let program = format!("touch '{}'; cat", ran.display());
    real_git(
        &hub,
        &["config", "receive.denyCurrentBranch", "updateInstead"],
    );
    real_git(&hub, &["config", "filter.own.smudge", &program]);
    real_git(&hub, &["config", "filter.own.clean", &program]);
    t.commit(&work, "two");
    t.run(
        "push",
        &json!({"path": "work", "remote": "../hub", "branch": "main"}),
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(hub.join("a.txt")).unwrap(), "two");
    assert!(!ran.exists());
}
