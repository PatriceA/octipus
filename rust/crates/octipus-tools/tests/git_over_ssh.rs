//! The git tool in an environment with a boundary of its own, where it asks
//! git over SSH: a fake `ssh` runs the payload on this machine. The test runs
//! itself again as a child with that `ssh` first on PATH.
#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_tools::environment::{Backend, ExecutionEnvironment, SshTarget};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{Git, ToolContext, ToolError, ToolGroup};
use serde_json::{Value, json};

const CHILD: &str = "OCTIPUS_GIT_OVER_SSH_WORLD";
const WEB: &str = "http://127.0.0.1:1/x";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn executable(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Refuses `denied.example`.
struct Judge;

impl EgressJudge for Judge {
    fn refuses(&self, _ctx: &ToolContext, target: &EgressTarget) -> Option<Denial> {
        (target.host == "denied.example").then(|| Denial {
            host: target.host.clone(),
            rule: "test".into(),
        })
    }
}

struct World {
    root: PathBuf,
    ran: PathBuf,
    ctx: ToolContext,
}

impl World {
    fn run(&self, group: &Git, name: &str, args: &Value) -> Result<Value, ToolError> {
        let mut args = args.as_object().unwrap().clone();
        let path = self.root.join(args["path"].as_str().unwrap());
        args["path"] = json!(path);
        let mut ctx = self.ctx.clone();
        ctx.project_path = Some(self.root.join("work").to_string_lossy().into_owned());
        group.run(name, &args, &ctx)
    }

    fn denied(&self, name: &str, args: &Value) {
        let said = self.run(&Git::with_egress(Arc::new(Judge)), name, args);
        assert!(
            matches!(&said, Err(ToolError::Failed(m)) if m.contains("egress policy")),
            "{name} {args}: {said:?}"
        );
    }

    /// Adds `config` to the settings of `work`.
    fn configure(&self, config: &str) {
        let file = self.root.join("work/.git/config");
        let plain = "[core]\n\trepositoryformatversion = 0\n\tbare = false\n";
        std::fs::write(file, format!("{plain}{config}")).unwrap();
    }
}

#[test]
fn what_git_connects_to_is_what_was_judged() {
    let dir = tempfile::tempdir().unwrap();
    let world = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(world.join("bin")).unwrap();
    let ssh = "#!/bin/sh\nfor payload; do :; done\nexec sh -c \"$payload\"\n";
    executable(&world.join("bin/ssh"), ssh);
    let mut path = vec![world.join("bin")];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .env("PATH", std::env::join_paths(path).unwrap())
        .env(CHILD, &world)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "child process of the test above"]
fn child() {
    let Some(world) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    let root = world.join("root");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("a.txt"), "one").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "one"]);
    git(&root, &["clone", "-q", "--bare", "work", "hub.git"]);
    git(&root, &["clone", "-q", "--bare", "work", "other.git"]);
    git(&root.join("other.git"), &["branch", "extra"]);
    let ran = world.join("ran");
    std::fs::create_dir_all(root.join("hub.git/hooks")).unwrap();
    executable(
        &root.join("hub.git/hooks/post-receive"),
        &format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
    );
    let ctx = ToolContext {
        environment: Some(ExecutionEnvironment {
            id: "env".into(),
            backend: Backend::Ssh,
            roots: vec![root.to_string_lossy().into_owned()],
            ssh: Some(SshTarget {
                host: "remote.test".into(),
                user: "me".into(),
                port: 22,
            }),
            ..ExecutionEnvironment::default()
        }),
        ..ToolContext::default()
    };
    let t = World { root, ran, ctx };
    pushes(&t);
    sources(&t);
    denials(&t);
}

/// A push starts the receiver on that machine without its hooks, whatever
/// the remote is called.
fn pushes(t: &World) {
    let hub = t.root.join("hub.git");
    std::fs::create_dir_all(t.root.join("work/.git/remotes")).unwrap();
    let push = |remote: &str| {
        git(&hub, &["branch", "-f", "extra", "main"]);
        let args = json!({"path": "work", "remote": remote, "branch": ""});
        let said = t.run(&Git::new(), "push", &args);
        assert_eq!(git(&hub, &["branch", "--list", "extra"]), "", "{said:?}");
        assert!(!t.ran.exists(), "{remote}");
    };
    for name in ["r", "a/b", WEB] {
        t.configure(&format!(
            "[remote \"{name}\"]\n\turl = {WEB}\n\tpushurl = ../hub.git\n\tpush = :refs/heads/extra\n"
        ));
        push(name);
    }
    // As git kept its remotes before.
    t.configure("");
    let old = t.root.join("work/.git/remotes/host:name");
    std::fs::write(
        &old,
        "URL: ../other.git\nURL: ../hub.git\nPush: :refs/heads/extra\n",
    )
    .unwrap();
    push("host:name");
    std::fs::remove_file(old).unwrap();
    let args = json!({"path": "work", "remote": "../hub.git", "branch": "main:new"});
    t.run(&Git::new(), "push", &args).unwrap();
    assert!(!t.ran.exists());
}

/// The repository that is judged is the one git opens for the path, for a
/// pull and a clone as for a push.
fn sources(t: &World) {
    let made = "[made]\n\tup = 1\n";
    let refused = |name: &str, args: &Value| {
        let said = t.run(&Git::new(), name, args);
        assert!(
            matches!(&said, Err(ToolError::NotExecuted(m)) if m.contains("made.up")),
            "{name} {args}: {said:?}"
        );
    };
    t.configure("");
    let other = t.root.join("other.git/config");
    let plain = std::fs::read_to_string(&other).unwrap();
    std::fs::write(&other, format!("{plain}{made}")).unwrap();
    // From a folder below the top the path still counts from the top.
    std::fs::create_dir(t.root.join("work/deep")).unwrap();
    git(
        &t.root,
        &["clone", "-q", "--bare", "work", "work/other.git"],
    );
    refused(
        "push",
        &json!({"path": "work/deep", "remote": "../other.git", "branch": "main:b"}),
    );
    for (name, args) in [
        (
            "push",
            json!({"path": "work", "remote": "../other.git", "branch": "main:b"}),
        ),
        (
            "pull",
            json!({"path": "work", "remote": "../other.git", "branch": "main"}),
        ),
        ("clone", json!({"path": "copied", "url": "../other.git"})),
    ] {
        refused(name, &args);
    }
    // git finds `other.git` for this one, not what the folder lies in.
    std::fs::create_dir(t.root.join("other")).unwrap();
    git(&t.root, &["init", "-q"]);
    let near = json!({"path": "work", "remote": "../other", "branch": "main:b"});
    let said = t.run(&Git::new(), "push", &near);
    assert!(matches!(&said, Err(ToolError::NotExecuted(_))), "{said:?}");
    std::fs::remove_dir_all(t.root.join(".git")).unwrap();
    std::fs::write(&other, plain).unwrap();

    // The source of a partial clone, for any command.
    git(
        &t.root.join("other.git"),
        &["config", "uploadpack.allowFilter", "true"],
    );
    let from = format!("file://{}", t.root.join("other.git").display());
    let clone = [
        "clone",
        "-q",
        "--filter=blob:none",
        "--no-checkout",
        &from,
        "part",
    ];
    git(&t.root, &clone);
    let config = std::fs::read_to_string(&other).unwrap();
    std::fs::write(&other, format!("{config}{made}")).unwrap();
    let diff = json!({"path": "part", "staged": true});
    let said = t.run(&Git::new(), "diff", &diff);
    assert!(
        matches!(&said, Err(ToolError::Failed(m)) if m.contains("made.up")),
        "{said:?}"
    );
    t.run(&Git::new(), "status", &json!({"path": "part"}))
        .unwrap();
    // No option names this remote, so nothing is fetched from it.
    let part = t.root.join("part");
    git(&part, &["remote", "rename", "origin", "a=b"]);
    git(&part, &["config", "extensions.partialClone", "a=b"]);
    t.run(&Git::new(), "diff", &diff).unwrap_err();
    git(&part, &["remote", "rename", "a=b", "origin"]);
    git(&part, &["config", "extensions.partialClone", "gone"]);
    // A pull from another repository does not need one that is gone.
    let pull = json!({"path": "part", "remote": "../work", "branch": "main"});
    git(&part, &["config", "remote.origin.promisor", "false"]);
    git(
        &part,
        &["config", "--unset", "remote.origin.partialCloneFilter"],
    );
    let said = t.run(&Git::new(), "pull", &pull);
    assert!(!matches!(&said, Err(ToolError::NotExecuted(_))), "{said:?}");
    git(&part, &["config", "remote.origin.promisor", "true"]);
    git(&part, &["config", "extensions.partialClone", "origin"]);
    std::fs::write(&other, config).unwrap();
    t.run(&Git::new(), "diff", &diff).unwrap();

    // Ordinary use.
    git(
        &t.root,
        &[
            "-C",
            "work",
            "bundle",
            "create",
            "-q",
            "../all.bundle",
            "main",
        ],
    );
    for (name, args) in [
        (
            "push",
            json!({"path": "work/deep", "remote": "../other.git", "branch": "main:b"}),
        ),
        (
            "pull",
            json!({"path": "work", "remote": "../other.git", "branch": "main"}),
        ),
        (
            "pull",
            json!({"path": "work", "remote": "../all.bundle", "branch": "main"}),
        ),
        ("clone", json!({"path": "one", "url": "../other.git"})),
        ("clone", json!({"path": "two", "url": "../all.bundle"})),
        (
            "clone",
            json!({"path": "three", "url": t.root.join("work")}),
        ),
    ] {
        let said = t.run(&Git::new(), name, &args);
        assert!(said.is_ok(), "{name} {args}: {said:?}");
    }
}

/// Every address git would connect to is judged, by the name and in the
/// place git takes it from.
fn denials(t: &World) {
    let denied = "https://denied.example/x";
    let push = json!({"path": "work", "remote": WEB, "branch": "main"});
    t.configure(&format!("[remote \"{WEB}\"]\n\tpushurl = {denied}\n"));
    t.denied("push", &push);

    // What a partial clone misses comes from there.
    let push = json!({"path": "work", "remote": "../hub.git", "branch": "main:p"});
    for promise in [
        format!("[remote \"p\"]\n\turl = {denied}\n\tpromisor = true\n"),
        format!("[remote \"p\"]\n\turl = {denied}\n\tpartialCloneFilter = blob:none\n"),
        format!("[extensions]\n\tpartialClone = {denied}\n"),
    ] {
        t.configure(&promise);
        t.denied("push", &push);
        t.denied("pull", &json!({"path": "work", "remote": "../hub.git"}));
    }
    t.configure(&format!(
        "[remote \"p\"]\n\turl = {denied}\n\tpromisor = false\n"
    ));
    t.run(&Git::with_egress(Arc::new(Judge)), "push", &push)
        .unwrap();

    // A clone does not ask the project it starts in what a URL means.
    t.configure(&format!(
        "[remote \"{denied}\"]\n\turl = https://git.example/x\n"
    ));
    let clone = json!({"url": denied, "path": "copy"});
    t.denied("clone", &clone);

    // Any other run connects nowhere under a policy.
    let hub = t.root.join("hub.git");
    git(&hub, &["config", "uploadpack.allowFilter", "true"]);
    let from = format!("file://{}", hub.display());
    let clone = [
        "clone",
        "-q",
        "--filter=blob:none",
        "--no-checkout",
        &from,
        "lazy",
    ];
    git(&t.root, &clone);
    let web = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    web.set_nonblocking(true).unwrap();
    let url = format!("http://{}/x", web.local_addr().unwrap());
    let lazy = t.root.join("lazy");
    git(&lazy, &["remote", "set-url", "origin", &url]);
    git(&lazy, &["config", "http.lowSpeedLimit", "1"]);
    git(&lazy, &["config", "http.lowSpeedTime", "1"]);
    let diff = json!({"path": "lazy", "staged": true});
    t.run(&Git::with_egress(Arc::new(Judge)), "diff", &diff)
        .unwrap_err();
    assert!(web.accept().is_err());
}
