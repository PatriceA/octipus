//! GitHub tool parity in a space and in an execution environment: the same
//! calls run through Node's handlers (tests/github-space-peer.test.ts, under
//! vitest) and through this crate against one fake `gh` that logs its argv,
//! cwd, the identity variables it sees and the tool home's files. Answers
//! (masked output, refusals) and the logged runs must be equal.
//! `fixtures/github-space.json` is Node's side, recorded with
//! `RECORD_GITHUB_SPACE_FIXTURE=1`; it keeps the check alive once src/ is
//! gone.
//!
//! The caller-resolved inputs (the space's token, the member, the selected
//! environment and its vault bindings) are the op's on both sides. Paths are
//! logged relative to the test's world (`<W>`) and to a space run's
//! temporary tool home (`<HOME>`), whose removal after each run is checked.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use octipus_tools::environment::{
    Backend, EnvironmentCredential, ExecutionEnvironment, GitAuthor, Secret, SpaceRun,
};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{Github, ToolContext, ToolError, call};
use serde_json::{Map, Value, json};

const CHILD: &str = "OCTIPUS_GITHUB_SPACE_PARITY_CHILD";
static SERIAL: Mutex<()> = Mutex::new(());
const SPACE: &str = "0b5e1f7a-1c2d-4e3f-8a9b-0c1d2e3f4a5b";

const FAKE_GH: &str = r#"#!/usr/bin/env python3
import json, os, sys
world = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
home = os.environ.get("HOME", "")
space_home = "octipus-space-home-" in home
repo = os.environ.get("OCTI_PARITY_REPO", "")
def norm(v):
    if space_home:
        v = v.replace(home, "<HOME>")
    v = v.replace(world, "<W>")
    return v.replace(repo, "<R>") if repo else v
def read(p):
    try:
        with open(p) as f:
            return norm(f.read())
    except OSError:
        return None
argv = sys.argv[1:]
keys = ["GH_TOKEN", "GITHUB_TOKEN", "GH_HOST", "HOME", "USERPROFILE", "XDG_CONFIG_HOME", "GH_CONFIG_DIR",
        "GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM", "GIT_TERMINAL_PROMPT", "GIT_SSH_COMMAND", "GIT_PAGER",
        "SSH_AUTH_SOCK", "OCTI_HOST_SECRET", "SHORT_KEY", "DEPLOY_TOKEN", "PATH", "GIT_CONFIG_COUNT"]
keys += ["GIT_CONFIG_%s_%d" % (k, i) for i in range(10) for k in ("KEY", "VALUE")]
env = {k: norm(os.environ[k]) for k in keys if k in os.environ}
if "PATH" in env:  # the machine's own entries are not the fixture's business
    env["PATH"] = ":".join(p for p in env["PATH"].split(":") if p.startswith("<W>"))
files = None
if space_home:
    files = {"hosts": read(os.path.join(os.environ.get("GH_CONFIG_DIR", ""), "hosts.yml")),
             "gitconfig": read(os.path.join(home, ".gitconfig"))}
    with open(os.path.join(world, "homes.txt"), "a") as f:
        f.write(home + "\n")
with open(os.path.join(world, "gh-log.jsonl"), "a") as f:
    f.write(json.dumps({"argv": argv, "cwd": norm(os.getcwd()), "env": env, "files": files}) + "\n")
secrets = " ".join(os.environ.get(k, "-") for k in ("DEPLOY_TOKEN", "OCTI_HOST_SECRET", "SHORT_KEY", "GH_TOKEN"))
if "o/masking-boundary" in argv:
    sys.stdout.write(" ".join(os.environ.get(k, "-") for k in ("SEVEN_TOKEN", "EIGHT_TOKEN", "UNICODE_TOKEN")))
    sys.exit(0)
if "o/fail" in argv:
    sys.stderr.write("denied " + secrets + "\n")
    sys.exit(1)
if "o/pending" in argv:
    sys.stdout.write("[]")
    sys.exit(8)
if "comment" in argv:
    sys.stdout.write("posted " + secrets + "\n")
    sys.exit(0)
sys.stdout.write(json.dumps({"argv": argv}))
"#;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github-space.json")
}

/// Preserve the added Node-peer cases for the Rust-only check after cutover.
fn check_extra_node_fixture(
    world: &World,
    name: &str,
    ops: &[Value],
    answers: &[Value],
    log: &[Value],
) {
    let path = fixture().with_file_name("github-space-qa.json");
    let observed = portable(
        &json!({ "ops": ops, "answers": answers, "gh": log }),
        &world.d,
    );
    if std::env::var_os("RECORD_GITHUB_SPACE_QA_FIXTURE").is_some() {
        let mut recorded: Value = if path.exists() {
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
        } else {
            json!({})
        };
        recorded[name] = observed.clone();
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&recorded).unwrap()),
        )
        .unwrap();
    }
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(
        observed, recorded[name],
        "Node moved from QA fixture {name}"
    );
}

/// The isolated environment both sides run in: the fake first on PATH, a
/// host GitHub login and identity variables a space run must not see, a
/// long and a short credential-looking variable, and git configuration.
fn isolated(cmd: &mut Command, d: &Path) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![d.join("bin")];
    paths.extend(std::env::split_paths(&path));
    cmd.env_clear()
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("HOME", d.join("home"))
        .env("TMPDIR", "/tmp")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("GH_TOKEN", "gho_host_login")
        .env("GH_HOST", "ghe.example")
        .env("SSH_AUTH_SOCK", d.join("agent.sock"))
        .env("OCTI_HOST_SECRET", "host-secret-value-1")
        .env("SHORT_KEY", "abc")
        .env("SEVEN_TOKEN", "short77")
        .env("EIGHT_TOKEN", "boundary")
        .env("UNICODE_TOKEN", "🦀🦀🦀🦀")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.sshCommand")
        .env("GIT_CONFIG_VALUE_0", "touch pwned")
        .env("GIT_CONFIG_KEY_7", "core.editor")
        .env("GIT_CONFIG_VALUE_7", "host-editor")
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .env(
            "OCTI_PARITY_REPO",
            std::fs::canonicalize(repo_root()).unwrap(),
        );
}

struct World {
    _dir: tempfile::TempDir,
    d: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("octipus-ghs-")
            .tempdir()
            .unwrap();
        let d = std::fs::canonicalize(dir.path()).unwrap();
        for sub in ["bin", "home", "root", "extra-bin"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("bin/gh"), FAKE_GH).unwrap();
        std::fs::set_permissions(d.join("bin/gh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { _dir: dir, d }
    }

    fn take(&self, name: &str) -> String {
        let path = self.d.join(name);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text
    }

    /// The gh runs since the last call; every space tool home they ran in
    /// must be gone.
    fn take_log(&self) -> Vec<Value> {
        for home in self.take("homes.txt").lines() {
            assert!(
                !Path::new(home).exists(),
                "tool home {home} outlived its run"
            );
        }
        self.take("gh-log.jsonl")
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn space(role: &str, token: Option<&str>) -> Value {
    json!({ "workspaceId": SPACE, "role": role, "token": token })
}

fn environment(w: &Path, backend: &str, host_identity: bool) -> Value {
    json!({
        "id": "env-1", "userId": "u1", "name": "e", "enabled": true, "isDefault": true, "workspaceId": null,
        "backend": backend, "hostIdentity": host_identity, "roots": [w.join("root")],
        "pathDirectories": [w.join("extra-bin")], "network": true, "hostServices": false,
        "installedPrograms": "approved", "authority": "workspace",
        "credentials": [{ "variable": "DEPLOY_TOKEN", "secret": "deploy" }],
    })
}

fn ops(w: &Path) -> Vec<Value> {
    let comment = json!({ "repo": "o/r", "number": 5, "body": "hi" });
    let view = json!({ "repo": "o/r" });
    let member = json!({ "username": "ana", "email": "ana@x.example" });
    let no_email = json!({ "username": "bo\"b", "email": null });
    let secrets = json!({ "deploy": "deploy-secret-value" });
    let host = environment(w, "host", true);
    let isolated_host = environment(w, "host", false);
    let mut missing_root = host.clone();
    missing_root["roots"] = json!([w.join("gone")]);
    vec![
        // Spaces.
        json!({ "tool": "repo_view", "args": view, "space": space("owner", None), "user": member }),
        json!({ "tool": "repo_view", "args": view, "space": space("owner", Some("")), "user": member }),
        json!({ "tool": "repo_view", "args": view, "space": space("owner", Some("ghs_space")), "user": member }),
        json!({ "tool": "pr_comment", "args": comment, "space": space("editor", Some("ghs_space")), "user": no_email }),
        json!({ "tool": "repo_view", "args": view, "space": space("commenter", Some("ghs_space")), "user": member }),
        json!({ "tool": "repo_view", "args": view, "space": space("owner", Some("ghs_space")), "user": null }),
        json!({ "tool": "repo_view", "args": view, "space": space("owner", Some("a b")), "user": member }),
        json!({ "tool": "repo_view", "args": view, "space": space("commenter", Some("a b")), "user": member }),
        json!({ "tool": "repo_view", "args": view, "space": { "workspaceId": "not-a-space", "role": "owner", "token": "ghs_space" }, "user": member }),
        // A space's gh calls github.com, not the host's default (GH_HOST).
        json!({ "tool": "repo_view", "args": view, "space": space("owner", Some("ghs_space")), "user": member,
                "policy": { "rules": [{ "action": "deny", "host": "github.com" }] } }),
        json!({ "tool": "repo_view", "args": view, "space": space("owner", Some("ghs_space")), "user": member,
                "policy": { "rules": [{ "action": "deny", "host": "ghe.example" }] } }),
        // Execution environments.
        json!({ "tool": "pr_comment", "args": comment, "environment": host, "secrets": secrets }),
        json!({ "tool": "repo_view", "args": { "repo": "o/fail" }, "environment": host, "secrets": secrets }),
        json!({ "tool": "pr_checks", "args": { "repo": "o/pending", "number": 5 }, "environment": host, "secrets": secrets }),
        json!({ "tool": "pr_comment", "args": comment, "environment": isolated_host, "secrets": secrets }),
        json!({ "tool": "repo_view", "args": { "repo": "o/fail" }, "environment": isolated_host, "secrets": secrets }),
        json!({ "tool": "pr_comment", "args": comment, "environment": host, "secrets": {} }),
        json!({ "tool": "pr_comment", "args": { "repo": "o/r", "number": 5, "body": "two\nlines" }, "environment": host, "secrets": secrets }),
        json!({ "tool": "pr_comment", "args": comment, "environment": missing_root, "secrets": secrets }),
    ]
}

/// Exact-host rules, then the default (as `tests/github_parity.rs`).
struct TestPolicy(Value);

impl EgressJudge for TestPolicy {
    fn refuses(&self, _ctx: &ToolContext, target: &EgressTarget) -> Option<Denial> {
        let host = target.host.to_lowercase();
        let rules = self.0["rules"].as_array().cloned().unwrap_or_default();
        for want in ["deny", "allow"] {
            for (i, r) in rules.iter().enumerate() {
                if r["action"] == want && r["host"] == host.as_str() {
                    let rule = format!("global rule {} ({want} {host})", i + 1);
                    return (want == "deny").then_some(Denial { host, rule });
                }
            }
        }
        (self.0["default"] == "deny").then(|| Denial {
            host,
            rule: "default (deny)".into(),
        })
    }
}

/// The context Rust's caller resolves from the op.
fn context(op: &Value) -> ToolContext {
    let mut ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: "u1".into(),
        session_id: "s1".into(),
        role: "coding".into(),
        in_space: op["inSpace"] == true,
        own_turns_only: op["ownTurnsOnly"] == true,
        ..ToolContext::default()
    };
    if let Some(s) = op.get("space") {
        let role = s["role"].as_str().unwrap();
        ctx.in_space = true;
        ctx.workspace_id = s["workspaceId"].as_str().map(str::to_owned);
        ctx.space = Some(SpaceRun {
            workspace_id: s["workspaceId"].as_str().unwrap().into(),
            github_token: s["token"].as_str().map(|t| Secret(t.into())),
            may_write: matches!(role, "owner" | "editor"),
            author: op["user"].as_object().map(|u| {
                let name = u["username"].as_str().unwrap().to_owned();
                let email = u["email"]
                    .as_str()
                    .map_or_else(|| format!("{name}@users.octipus.invalid"), str::to_owned);
                GitAuthor { name, email }
            }),
            guest_folders: None,
        });
    }
    if let Some(e) = op.get("environment") {
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_owned())
                .collect()
        };
        ctx.environment = Some(ExecutionEnvironment {
            id: e["id"].as_str().unwrap().into(),
            user_id: e["userId"].as_str().unwrap().into(),
            backend: match e["backend"].as_str().unwrap() {
                "ssh" => Backend::Ssh,
                "sandbox" => Backend::Sandbox,
                _ => Backend::Host,
            },
            host_identity: e["hostIdentity"] == true,
            roots: strings(&e["roots"]),
            path_directories: strings(&e["pathDirectories"]),
            credentials: e["credentials"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    let secret = c["secret"].as_str().unwrap().to_owned();
                    EnvironmentCredential {
                        variable: c["variable"].as_str().unwrap().into(),
                        value: op["secrets"][&secret].as_str().map(|v| Secret(v.into())),
                        secret,
                    }
                })
                .collect(),
        });
    }
    ctx
}

fn answer(op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    let args: Map<String, Value> = op["args"].as_object().cloned().unwrap();
    let ctx = context(op);
    let group = if op["policy"].is_object() {
        Github::with_egress(Arc::new(TestPolicy(op["policy"].clone())))
    } else {
        Github::new()
    };
    match call(&group, tool, &args, &ctx) {
        Ok(result) => json!({ "result": result }),
        Err(ToolError::NotExecuted(m)) => json!({ "notExecuted": m }),
        Err(ToolError::Failed(m)) => json!({ "error": m }),
    }
}

/// Node's side and the gh runs it made.
fn node(world: &World, ops: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let root = repo_root();
    let ops_file = world.d.join("ops.json");
    let out_file = world.d.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(root.join("node_modules/.bin/vitest"));
    isolated(&mut cmd, &world.d);
    let out = cmd
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/github-space.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env("GH_SPACE_OPS", &ops_file)
        .env("GH_SPACE_OUT", &out_file)
        .output()
        .expect("the repository's node_modules (vitest) is required");
    assert!(
        out.status.success(),
        "github space peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers = std::fs::read_to_string(&out_file).unwrap();
    std::fs::remove_file(ops_file).unwrap();
    std::fs::remove_file(out_file).unwrap();
    (serde_json::from_str(&answers).unwrap(), world.take_log())
}

/// The Rust side, in a child test process with the isolated environment.
fn rust(world: &World, ops: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let ops_file = world.d.join("ops.json");
    let out_file = world.d.join("answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    isolated(&mut cmd, &world.d);
    let out = cmd
        .args(["--exact", "rust_side", "--nocapture", "--include-ignored"])
        // Node's peer runs from the repository root; gh inherits that cwd.
        .current_dir(repo_root())
        .env(CHILD, &ops_file)
        .env("OCTIPUS_GITHUB_SPACE_PARITY_OUT", &out_file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rust side failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers = std::fs::read_to_string(&out_file).unwrap();
    std::fs::remove_file(ops_file).unwrap();
    std::fs::remove_file(out_file).unwrap();
    (serde_json::from_str(&answers).unwrap(), world.take_log())
}

/// Runs only as the child of `rust` (ignored otherwise).
#[test]
#[ignore = "child process of the parity tests"]
fn rust_side() {
    let Some(ops_file) = std::env::var_os(CHILD) else {
        return;
    };
    let ops: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(ops_file).unwrap()).unwrap();
    let answers: Vec<Value> = ops.iter().map(answer).collect();
    std::fs::write(
        std::env::var_os("OCTIPUS_GITHUB_SPACE_PARITY_OUT").unwrap(),
        Value::Array(answers).to_string(),
    )
    .unwrap();
}

/// World paths in the ops as `<W>`, so the fixture is stable.
fn portable(v: &Value, w: &Path) -> Value {
    serde_json::from_str(&v.to_string().replace(&*w.to_string_lossy(), "<W>")).unwrap()
}

/// What a space's gh runs must hold: the space's token, its own home, none
/// of the host's identity.
fn assert_space_runs(log: &[Value]) {
    let space_runs: Vec<&Value> = log.iter().filter(|r| r["files"].is_object()).collect();
    assert_eq!(space_runs.len(), 6, "{log:?}");
    for run in space_runs {
        let env = &run["env"];
        assert_ne!(env["GH_TOKEN"], "gho_host_login", "{run}");
        assert_eq!(env["HOME"], "<HOME>", "{run}");
        assert_eq!(env["GH_CONFIG_DIR"], "<HOME>/.config/gh", "{run}");
        for host_var in ["GH_HOST", "SSH_AUTH_SOCK", "OCTI_HOST_SECRET"] {
            assert!(env.get(host_var).is_none(), "{host_var} in {run}");
        }
    }
}

fn compare(world: &World) -> Value {
    let ops = ops(&world.d);
    let (node_answers, node_log) = node(world, &ops);
    let (rust_answers, rust_log) = rust(world, &ops);
    assert_eq!(node_answers.len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_answers[i], node_answers[i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_log.len(), node_log.len(), "gh run counts differ");
    for (i, (r, n)) in rust_log.iter().zip(&node_log).enumerate() {
        assert_eq!(r, n, "gh run {i} differs from Node");
    }
    assert_space_runs(&node_log);
    portable(
        &json!({ "answers": node_answers, "gh": node_log }),
        &world.d,
    )
}

/// Node and Rust give equal answers and run gh with equal argv, cwd,
/// identity and tool home; Node's side is still the fixture.
#[test]
fn rust_matches_node_in_spaces_and_environments() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let node_side = compare(&world);
    if std::env::var_os("RECORD_GITHUB_SPACE_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node_side).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/github-space.json (record with RECORD_GITHUB_SPACE_FIXTURE=1)"),
    )
    .unwrap();
    assert_eq!(
        node_side, recorded,
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let ops = ops(&world.d);
    let recorded: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/github-space.json (record with RECORD_GITHUB_SPACE_FIXTURE=1)"),
    )
    .unwrap();
    let (answers, log) = rust(&world, &ops);
    let rust_side = portable(&json!({ "answers": answers, "gh": log }), &world.d);
    assert_eq!(
        rust_side, recorded,
        "Rust differs from the recorded fixture"
    );
    assert_space_runs(log.as_slice());
    let extra: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture().with_file_name("github-space-qa.json")).unwrap(),
    )
    .unwrap();
    for (name, recorded) in extra.as_object().unwrap() {
        let ops: Vec<Value> = serde_json::from_str(
            &recorded["ops"]
                .to_string()
                .replace("<W>", &world.d.to_string_lossy()),
        )
        .unwrap();
        let (answers, log) = rust(&world, &ops);
        assert_eq!(
            portable(&json!({ "answers": answers, "gh": log }), &world.d),
            json!({ "answers": recorded["answers"], "gh": recorded["gh"] }),
            "Rust differs from QA fixture {name}"
        );
    }
}

/// A space turn the caller did not resolve, and the backends whose runtimes
/// are not ported, are refused before gh runs (Node would run them).
#[test]
fn unresolved_spaces_and_remote_backends_never_run_gh() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let w = &world.d;
    let ops = [
        json!({ "tool": "repo_view", "args": { "repo": "o/r" }, "environment": environment(w, "ssh", false), "secrets": {} }),
        json!({ "tool": "repo_view", "args": { "repo": "o/r" }, "environment": environment(w, "sandbox", false), "secrets": {} }),
        json!({ "tool": "repo_view", "args": { "repo": "o/r" }, "inSpace": true, "environment": environment(w, "host", true), "secrets": { "deploy": "test-binding" } }),
        json!({ "tool": "repo_view", "args": { "repo": "o/r" }, "ownTurnsOnly": true, "environment": environment(w, "host", true), "secrets": { "deploy": "test-binding" } }),
    ];
    let (answers, log) = rust(&world, &ops);
    assert!(log.is_empty(), "{log:?}");
    for a in &answers[..2] {
        assert!(
            a["notExecuted"].as_str().unwrap().contains("not supported"),
            "{a}"
        );
    }
    for answer in &answers[2..] {
        assert_eq!(
            answer["notExecuted"],
            "GitHub is unavailable in this space turn"
        );
    }
}

/// Space identity wins even when a host environment is also selected. Check
/// refusal before spawning and cleanup after both successful and failed gh.
#[test]
fn space_identity_boundaries_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let env = environment(&world.d, "host", true);
    let cases = [
        (None, "o/r"),
        (Some(""), "o/r"),
        (Some(" \t\n"), "o/r"),
        (Some("token\u{a0}inside"), "o/r"),
        (Some("ghs_space"), "o/r"),
        (Some("ghs_space"), "o/fail"),
    ];
    let ops: Vec<Value> = cases
        .into_iter()
        .map(|(token, repo)| {
            json!({
                "tool": "repo_view", "args": { "repo": repo },
                "space": space("owner", token), "environment": env,
                // A missing environment binding must not override a space run.
                "secrets": {}
            })
        })
        .collect();
    let (node_answers, node_log) = node(&world, &ops);
    let (rust_answers, rust_log) = rust(&world, &ops);
    assert_eq!(rust_answers, node_answers);
    assert_eq!(rust_log, node_log);
    check_extra_node_fixture(&world, "space_identity", &ops, &node_answers, &node_log);
    assert_eq!(rust_log.len(), 2, "invalid tokens must never launch gh");
    assert!(rust_answers[..4].iter().all(|a| a["error"].is_string()));
    assert!(rust_answers[4]["result"].is_object());
    assert!(rust_answers[5]["error"].is_string());
    for run in &rust_log {
        assert_eq!(run["env"]["GH_TOKEN"], "ghs_space");
        assert_eq!(run["env"]["HOME"], "<HOME>");
        assert_eq!(run["env"]["GH_CONFIG_DIR"], "<HOME>/.config/gh");
        for key in [
            "GH_HOST",
            "GITHUB_TOKEN",
            "SSH_AUTH_SOCK",
            "OCTI_HOST_SECRET",
        ] {
            assert!(run["env"].get(key).is_none(), "{key} in {run}");
        }
    }
}

/// Repeated calls must not reuse a previous space's token or selected
/// environment's vault binding; masking applies to success and error paths.
#[test]
fn alternating_credentials_match_node_without_cross_call_leaks() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let host = environment(&world.d, "host", true);
    let isolated_host = environment(&world.d, "host", false);
    let mut ops = Vec::new();
    for token in ["first-space-token", "second-space-token"] {
        ops.push(json!({
            "tool": "repo_view", "args": { "repo": "o/r" },
            "space": space("owner", Some(token))
        }));
        for env in [&host, &isolated_host] {
            for repo in ["o/r", "o/fail"] {
                ops.push(json!({
                    "tool": "pr_comment",
                    "args": { "repo": repo, "number": 5, "body": "'quotes' \\ and unicode 🦀" },
                    "environment": env, "secrets": { "deploy": token }
                }));
            }
        }
    }
    let (node_answers, node_log) = node(&world, &ops);
    let (rust_answers, rust_log) = rust(&world, &ops);
    assert_eq!(rust_answers, node_answers);
    assert_eq!(rust_log, node_log);
    check_extra_node_fixture(
        &world,
        "alternating_credentials",
        &ops,
        &node_answers,
        &node_log,
    );
    assert_eq!(rust_log.len(), ops.len());
    for (i, answer) in rust_answers.iter().enumerate() {
        if i % 5 == 0 {
            assert_eq!(rust_log[i]["env"]["GH_TOKEN"], ops[i]["space"]["token"]);
        } else {
            let text = answer.to_string();
            for token in [
                "first-space-token",
                "second-space-token",
                "host-secret-value-1",
            ] {
                assert!(!text.contains(token), "credential leaked in answer {i}");
            }
            assert!(
                text.contains("[REDACTED_CREDENTIAL]"),
                "mask missing in answer {i}"
            );
        }
    }
}

/// Informational benchmark: fake gh avoids network latency and owner state.
/// No wall-clock threshold is used as a correctness assertion.
#[test]
#[ignore = "explicit performance benchmark"]
fn benchmark_space_github_runs() {
    let world = World::new();
    let op = json!({
        "tool": "repo_view", "args": { "repo": "o/r" },
        "space": space("owner", Some("benchmark-test-token"))
    });
    let ops = vec![op; 30];
    let start = std::time::Instant::now();
    let (answers, log) = rust(&world, &ops);
    let elapsed = start.elapsed();
    assert_eq!(log.len(), ops.len());
    assert!(answers.iter().all(|a| a["result"].is_object()));
    println!(
        "30 isolated space gh runs: {elapsed:?}; {:?}/run",
        elapsed / 30
    );
}

/// Node counts UTF-16 units, not Unicode scalars or UTF-8 bytes, when
/// selecting inherited host credentials to mask (minimum length eight).
#[test]
fn inherited_credential_masking_length_boundary_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let ops: Vec<Value> = [true, false]
        .into_iter()
        .map(|identity| {
            json!({
                "tool": "pr_comment", "args": { "repo": "o/masking-boundary", "number": 5, "body": "hi" },
                "environment": environment(&world.d, "host", identity),
                "secrets": { "deploy": "test-binding" }
            })
        })
        .collect();
    let (node_answers, node_log) = node(&world, &ops);
    let (rust_answers, rust_log) = rust(&world, &ops);
    assert_eq!(rust_answers, node_answers);
    assert_eq!(rust_log, node_log);
    check_extra_node_fixture(&world, "masking_boundary", &ops, &node_answers, &node_log);
    assert_eq!(
        rust_answers[0]["result"]["output"],
        "short77 [REDACTED_CREDENTIAL] [REDACTED_CREDENTIAL]"
    );
    assert_eq!(rust_answers[1]["result"]["output"], "- - -");
}

/// Node refuses a binding whose secret is empty (`if (!value)`) exactly as
/// one that is missing, before anything runs.
#[test]
fn empty_and_missing_credential_bindings_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let host = environment(&world.d, "host", true);
    let ops: Vec<Value> = [json!({ "deploy": "" }), json!({})]
        .into_iter()
        .map(|secrets| {
            json!({
                "tool": "pr_comment", "args": { "repo": "o/r", "number": 5, "body": "hi" },
                "environment": host, "secrets": secrets
            })
        })
        .collect();
    let (node_answers, node_log) = node(&world, &ops);
    let (rust_answers, rust_log) = rust(&world, &ops);
    assert_eq!(rust_answers, node_answers);
    assert_eq!(rust_log, node_log);
    check_extra_node_fixture(&world, "empty_binding", &ops, &node_answers, &node_log);
    assert!(rust_log.is_empty(), "gh ran without its credential");
}
