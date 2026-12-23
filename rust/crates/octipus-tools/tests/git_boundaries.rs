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
