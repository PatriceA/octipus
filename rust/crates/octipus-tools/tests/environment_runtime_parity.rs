//! github, git and shell in SSH and sandbox execution environments: calls
//! recorded from Node's handlers run through this crate. Answers (masked
//! output, refusals) and what reached the fakes must be equal.
//!
//! - SSH: a fake `ssh` first on PATH logs its argv and the request it got on
//!   stdin, then runs the remote payload on this machine as the "remote host".
//!   How a run is carried is Rust's on purpose: Node started `node` on the
//!   remote host, Rust starts only its `sh`. So the saved payload is Rust's, and
//!   the environment's directories are on `gh`'s PATH once (Node's transport
//!   added them a second time to find `node`).
//! - Sandbox: the host's bubblewrap (skipped with a reason when there is none,
//!   or it cannot create namespaces here).
//! - `gh` is a fake in the environment's PATH directory that logs argv, cwd and
//!   identity; git is the real git on a fixed repository.
//!
//! The world lives under the target directory, not /tmp: the sandbox gives the
//! command a private /tmp.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

use crate::saved;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use octipus_tools::environment::{
    Backend, EnvironmentCredential, ExecutionEnvironment, Secret, SshTarget,
};
use octipus_tools::workspace_fs::WorkspaceConfig;
use octipus_tools::{
    Filesystem, Git, Github, Shell, ShellConfig, ToolContext, ToolError, ToolGroup, call,
};
use serde_json::{Map, Value, json};

const CHILD: &str = "OCTIPUS_ENV_RUNTIME_PARITY_CHILD";
const USER: &str = "6f1d2c3b-4a59-4e8f-9a0b-1c2d3e4f5a6b";
static SERIAL: Mutex<()> = Mutex::new(());

/// `sshd` with this machine as the remote host: the account's login shell runs
/// the payload. The log holds the request as its parts, read back from the
/// line the payload evaluates.
const FAKE_SSH: &str = r#"#!/usr/bin/env python3
import json, os, shlex, subprocess, sys
world = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
data = sys.stdin.buffer.read()
line = data.split(b"\n", 1)[0].decode().replace("'\"$__octipus_nl\"'", "\n")
words = shlex.split(line)
request = {"command": words[-1], "pathDirectories": [], "cwd": words[2]}
for i, word in enumerate(words):
    if word == "export":
        name, value = words[i + 1].removesuffix(";").split("=", 1)
        if name == "PATH" and value.endswith(":$PATH"):
            request["pathDirectories"] = value.split(":")[:-1]
        else:
            request.setdefault("env", {})[name] = value
entry = json.dumps({"argv": sys.argv[1:], "input": request}).replace(world, "<W>")
with open(os.path.join(world, "ssh-log.jsonl"), "a") as f:
    f.write(entry + "\n")
sys.exit(subprocess.run(["sh", "-c", sys.argv[-1]], input=data).returncode)
"#;

const FAKE_GH: &str = r#"#!/usr/bin/env python3
import json, os, sys
world = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
def norm(v):
    return v.replace(world, "<W>")
keys = ["HOME", "XDG_CONFIG_HOME", "GH_CONFIG_DIR", "GIT_CONFIG_GLOBAL", "GIT_TERMINAL_PROMPT",
        "GIT_PAGER", "SSH_AUTH_SOCK", "GH_TOKEN", "OCTI_HOST_SECRET", "DEPLOY_TOKEN"]
env = {k: norm(os.environ[k]) for k in keys if k in os.environ}
env["PATH"] = ":".join(norm(p) for p in os.environ.get("PATH", "").split(":") if p.startswith(world))
with open(os.path.join(world, "root", "gh-log.jsonl"), "a") as f:
    f.write(json.dumps({"argv": sys.argv[1:], "cwd": norm(os.getcwd()), "env": env}) + "\n")
token = os.environ.get("DEPLOY_TOKEN", "-")
if "o/fail" in sys.argv:
    sys.stderr.write("denied " + token + "\n")
    sys.exit(1)
sys.stdout.write(json.dumps({"argv": sys.argv[1:], "token": token}))
"#;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

/// Both sides' process environment: the fakes first on PATH, a host login
/// and secret an environment run must not see.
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
        .env("OCTI_HOST_SECRET", "host-secret-value-1")
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal");
}

struct World {
    _dir: tempfile::TempDir,
    d: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("env-runtime-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
            .unwrap();
        let d = std::fs::canonicalize(dir.path()).unwrap();
        for sub in ["bin", "extra-bin", "home", "root/repo", "ws"] {
            std::fs::create_dir_all(d.join(sub)).unwrap();
        }
        for (file, body) in [("bin/ssh", FAKE_SSH), ("extra-bin/gh", FAKE_GH)] {
            std::fs::write(d.join(file), body).unwrap();
            std::fs::set_permissions(d.join(file), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let repo = d.join("root/repo");
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@x",
            "commit",
            "-qm",
            "first",
        ]);
        std::fs::write(repo.join("b.txt"), "b\n").unwrap();
        Self { _dir: dir, d }
    }

    fn take(&self, name: &str) -> Vec<Value> {
        let path = self.d.join(name);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn logs(&self) -> Value {
        json!({ "ssh": transport_logs(self.take("ssh-log.jsonl")), "gh": self.take("root/gh-log.jsonl") })
    }
}

/// A detached `true` may reach SSH before or after the following `which`.
/// Keep every request and all foreground ordering, but compare the detached
/// probe last. Draining it alone cannot establish an order with other calls.
fn transport_logs(mut runs: Vec<Value>) -> Vec<Value> {
    runs.sort_by_key(|run| run["input"]["command"] == "'true'");
    runs
}

#[test]
fn transport_log_comparison_preserves_foreground_order() {
    let request = |command| json!({ "input": { "command": command } });
    let a = request("first");
    let b = request("second");
    let detached = request("'true'");
    let expected = vec![a.clone(), b.clone(), detached.clone()];
    assert_eq!(
        transport_logs(vec![a.clone(), detached.clone(), b.clone()]),
        expected
    );
    assert_eq!(transport_logs(expected.clone()), expected);
    assert_ne!(transport_logs(vec![b, a, detached]), expected);
}

fn environment(w: &Path, backend: &str) -> Value {
    let mut e = json!({
        "id": format!("env-{backend}"), "userId": USER, "name": "e", "enabled": true, "isDefault": true,
        "workspaceId": null, "backend": backend, "hostIdentity": false, "roots": [w.join("root")],
        "pathDirectories": [w.join("extra-bin")], "network": false, "hostServices": false,
        "installedPrograms": "approved", "authority": "tools",
        "credentials": [{ "variable": "DEPLOY_TOKEN", "secret": "deploy" }],
    });
    // The sandbox mounts every PATH program (`installedPrograms: all`), so
    // the fake gh in the environment's PATH directory is found there.
    if backend == "sandbox" {
        e["installedPrograms"] = json!("all");
    }
    if backend == "ssh" {
        e["ssh"] = json!({ "host": "remote.test", "user": "me", "port": 2222 });
    }
    e
}

fn ops(w: &Path, backend: &str) -> Vec<Value> {
    let env = environment(w, backend);
    let secrets = json!({ "deploy": "deploy-secret-value" });
    let repo = w.join("root/repo");
    let op = |group: &str, tool: &str, args: Value, secrets: &Value| json!({ "group": group, "tool": tool, "args": args, "environment": env, "secrets": secrets, "userId": USER });
    vec![
        op("github", "repo_view", json!({ "repo": "o/r" }), &secrets),
        op("github", "repo_view", json!({ "repo": "o/fail" }), &secrets),
        op("github", "repo_view", json!({ "repo": "o/r" }), &json!({})),
        op("git", "status", json!({ "path": repo }), &secrets),
        op(
            "git",
            "log",
            json!({ "path": repo, "oneline": true }),
            &secrets,
        ),
        op("git", "status", json!({ "path": "/etc" }), &secrets),
        op(
            "shell",
            "run",
            json!({ "command": "echo \"$DEPLOY_TOKEN\" && pwd && echo \"$HOME\" && echo \"$OCTI_X\" && echo \"${OCTI_HOST_SECRET:-none}\"",
                    "useShell": true, "cwd": "repo", "env": { "OCTI_X": "x1" } }),
            &secrets,
        ),
        op(
            "shell",
            "run",
            json!({ "command": "git status --short" , "cwd": "repo" }),
            &secrets,
        ),
        op(
            "shell",
            "run",
            json!({ "command": "ls", "cwd": "/etc" }),
            &secrets,
        ),
        op("shell", "run", json!({ "command": "ls" }), &json!({})),
        op(
            "shell",
            "run_background",
            json!({ "command": "true" }),
            &secrets,
        ),
        op("shell", "which", json!({ "name": "sh" }), &secrets),
        op("shell", "env", json!({ "name": "bad-name" }), &secrets),
        op("shell", "env", json!({ "name": "DEPLOY_TOKEN" }), &secrets),
    ]
}

/// The context Rust's caller resolves from the op.
fn context(op: &Value) -> ToolContext {
    let e = &op["environment"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect()
    };
    ToolContext {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        session_id: "s1".into(),
        role: "coding".into(),
        environment: Some(ExecutionEnvironment {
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
            network: e["network"] == true,
            host_services: e["hostServices"] == true,
            all_installed_programs: e["installedPrograms"] == "all",
            ssh: e.get("ssh").map(|s| SshTarget {
                host: s["host"].as_str().unwrap().into(),
                user: s["user"].as_str().unwrap().into(),
                port: u16::try_from(s["port"].as_u64().unwrap()).unwrap(),
            }),
        }),
        ..ToolContext::default()
    }
}

fn answer(op: &Value, ws: &str) -> Value {
    let args: Map<String, Value> = op["args"].as_object().cloned().unwrap();
    let shell = Shell::new(ShellConfig {
        workspace: WorkspaceConfig {
            root_path: ws.to_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
        sandbox_mode: octipus_tools::shell::sandbox::SandboxMode::Off,
        ssh_agent: false,
        cli_runtimes: Vec::new(),
        heavy: octipus_tools::heavy::HeavyLimits::default(),
    });
    let (github, git) = (Github::new(), Git::new());
    let filesystem = Filesystem::new(WorkspaceConfig {
        root_path: ws.to_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    });
    let group: &dyn ToolGroup = match op["group"].as_str().unwrap() {
        "github" => &github,
        "git" => &git,
        "filesystem" => &filesystem,
        _ => &shell,
    };
    match call(group, op["tool"].as_str().unwrap(), &args, &context(op)) {
        Ok(result) => json!({ "result": result }),
        Err(ToolError::NotExecuted(m)) => json!({ "notExecuted": m }),
        Err(ToolError::Failed(m)) => json!({ "error": m }),
    }
}

/// World paths as `<W>` and a background pid as `<pid>`.
fn portable(v: &Value, w: &Path) -> Value {
    let mut v: Value =
        serde_json::from_str(&v.to_string().replace(&*w.to_string_lossy(), "<W>")).unwrap();
    if let Some(answers) = v.as_array_mut() {
        for a in answers {
            if a["result"]["pid"].is_number() {
                a["result"]["pid"] = json!("<pid>");
            }
            // `file_info` times: each side wrote the file anew.
            for key in ["created", "modified"] {
                if a["result"][key].is_string() {
                    a["result"][key] = json!("<time>");
                }
            }
        }
    }
    v
}

/// A detached tool returns its pid before SSH has necessarily read stdin.
/// Drain that process before collecting/removing its log or temporary world.
fn drain_background(answers: &Value) {
    for answer in answers.as_array().unwrap() {
        let Some(pid) = answer["result"]["pid"].as_u64() else {
            continue;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            // Zombies have exited too; their parent owns reaping them.
            let running = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| !s.rsplit_once(") ").unwrap().1.starts_with('Z'));
            if !running {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .status();
                panic!("background test process {pid} did not finish in 10 seconds");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

fn rust(world: &World, ops: &[Value]) -> (Value, Value) {
    let ops_file = world.d.join("ops.json");
    let out_file = world.d.join("answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    isolated(&mut cmd, &world.d);
    let out = cmd
        .args([
            "--exact",
            "environment_runtime_parity::rust_side",
            "--nocapture",
            "--include-ignored",
        ])
        .current_dir(repo_root())
        .env(CHILD, &ops_file)
        .env("OCTIPUS_ENV_RUNTIME_OUT", &out_file)
        .env("OCTIPUS_ENV_RUNTIME_WS", world.d.join("ws"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rust side failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    drain_background(&answers);
    std::fs::remove_file(ops_file).unwrap();
    std::fs::remove_file(out_file).unwrap();
    (portable(&answers, &world.d), world.logs())
}

/// Runs only as the child of `rust` (ignored otherwise).
#[test]
#[ignore = "child process of the parity tests"]
fn rust_side() {
    let Some(ops_file) = std::env::var_os(CHILD) else {
        return;
    };
    let ws = std::env::var("OCTIPUS_ENV_RUNTIME_WS").unwrap();
    let ops: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(ops_file).unwrap()).unwrap();
    let answers: Vec<Value> = ops.iter().map(|op| answer(op, &ws)).collect();
    std::fs::write(
        std::env::var_os("OCTIPUS_ENV_RUNTIME_OUT").unwrap(),
        Value::Array(answers).to_string(),
    )
    .unwrap();
}

/// Why the sandbox half cannot run here, if it cannot.
fn bwrap_unavailable() -> Option<String> {
    match Command::new("bwrap")
        .args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--unshare-all",
            "true",
        ])
        .output()
    {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(format!(
            "bwrap cannot create a sandbox here: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Some(format!("no bwrap on this host: {e}")),
    }
}

/// `shell__env` probes, checked apart: Rust reads the variable with
/// `printenv` where Node used `node -e`.
fn env_probes(w: &Path, backend: &str) -> Vec<Value> {
    ["LANG", "OCTI_UNSET"]
        .iter()
        .map(|name| {
            json!({ "group": "shell", "tool": "env", "args": { "name": name },
                    "environment": environment(w, backend), "secrets": { "deploy": "deploy-secret-value" }, "userId": USER })
        })
        .collect()
}

fn compare(backend: &str) -> (Value, Value) {
    compare_ops(&format!("{backend} runs"), backend, ops)
}

fn compare_ops(name: &str, backend: &str, ops: fn(&Path, &str) -> Vec<Value>) -> (Value, Value) {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let ops = ops(&world.d, backend);
    let want = saved::saved("environment-runtime", name);
    let (rust_answers, rust_logs) = rust(&world, &ops);
    let got = saved::stable(
        &json!({ "answers": rust_answers, "logs": rust_logs }),
        "<W>",
    );
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            got["answers"][i], want["answers"][i],
            "{backend} op {i} differs from Node: {op}"
        );
    }
    // What each run was asked is Node's; how it is carried there is Rust's.
    // The remote file scripts are Rust's own, so only their answers are saved.
    // The port adds these to every git run, and first asks for the
    // configuration without the files it includes.
    let added = " '-c' 'gc.auto=0' '-c' 'maintenance.auto=false' '-c' 'diff.submodule=short'";
    let logs = got["logs"].to_string();
    assert_eq!(
        logs.matches(added).count(),
        logs.matches("'git' '--no-pager'").count()
    );
    let logs = logs
        .replace(added, "")
        .replace("'config' '--no-includes'", "'config'");
    let mut logs: Value = serde_json::from_str(&logs).unwrap();
    // It also keeps git from connecting where nothing asks it to.
    for run in logs["ssh"].as_array_mut().into_iter().flatten() {
        if let Some(env) = run.pointer_mut("/input/env").and_then(Value::as_object_mut) {
            env.retain(|k, _| k != "GIT_NO_LAZY_FETCH" && k != "GIT_ALLOW_PROTOCOL");
        }
    }
    for (name, log) in want["logs"].as_object().unwrap() {
        assert_eq!(&logs[name], log, "{backend}: what reached {name} differs");
    }
    (rust_answers, rust_logs)
}

/// The runs really ran in the environment (equal failures would pass the
/// comparison too).
fn assert_ran(answers: &Value, home: &str) {
    let a = |i: usize| &answers[i];
    assert_eq!(a(0)["result"]["token"], "[REDACTED_CREDENTIAL]", "{}", a(0));
    assert_eq!(a(1)["error"], "denied [REDACTED_CREDENTIAL]\n", "{}", a(1));
    assert!(
        a(2)["error"]
            .as_str()
            .unwrap()
            .starts_with("Credential deploy is unavailable")
    );
    assert_eq!(a(3)["result"]["untracked"], json!(["b.txt"]), "{}", a(3));
    assert_eq!(a(4)["result"].as_array().map(Vec::len), Some(1), "{}", a(4));
    assert!(
        a(5)["notExecuted"].as_str().unwrap().contains("outside"),
        "{}",
        a(5)
    );
    assert_eq!(
        a(6)["result"]["stdout"],
        format!("[REDACTED_CREDENTIAL]\n<W>/root/repo\n{home}\nx1\nnone\n"),
        "{}",
        a(6)
    );
    assert_eq!(a(7)["result"]["stdout"], "?? b.txt\n", "{}", a(7));
    assert!(a(8)["notExecuted"].is_string(), "{}", a(8));
    assert!(
        a(9)["notExecuted"]
            .as_str()
            .unwrap()
            .starts_with("Credential deploy")
    );
    assert_eq!(a(10)["result"]["pid"], "<pid>", "{}", a(10));
    assert_eq!(a(11)["result"]["path"], "/usr/bin/sh", "{}", a(11));
}

/// Every answer and log line is free of the binding and the host's secrets,
/// and the binding is masked where the command printed it.
fn assert_masked(answers: &Value) {
    let text = answers.to_string();
    for secret in [
        "deploy-secret-value",
        "host-secret-value-1",
        "gho_host_login",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    assert!(text.contains("[REDACTED_CREDENTIAL]"), "{text}");
}

#[test]
fn ssh_runs_match_node() {
    let (answers, logs) = compare("ssh");
    assert_masked(&answers);
    assert_ran(&answers, "<W>/home");
    let ssh = logs["ssh"].as_array().unwrap();
    // gh ×2, git ×4 (config + command per call), shell run ×2, background,
    // which, env ×2; refusals never reach ssh.
    assert!(ssh.len() >= 10, "{ssh:?}");
    for run in ssh {
        let argv = run["argv"].as_array().unwrap();
        assert_eq!(
            Value::Array(argv[..10].to_vec()),
            json!([
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ConnectTimeout=10",
                "-p",
                "2222",
                "--",
                "me@remote.test"
            ])
        );
    }
}

/// The filesystem tool in an SSH environment: every handler runs on the
/// "remote host" (`src/remote_fs.rs`).
fn fs_ops(w: &Path, backend: &str) -> Vec<Value> {
    let env = environment(w, backend);
    let op = |tool: &str, args: Value| json!({ "group": "filesystem", "tool": tool, "args": args, "environment": env, "secrets": {}, "userId": USER });
    vec![
        op(
            "write_file",
            json!({ "path": "notes/a.txt", "content": "hello" }),
        ),
        op("read_file", json!({ "path": "notes/a.txt" })),
        op(
            "edit_file",
            json!({ "path": "notes/a.txt", "old_string": "hello", "new_string": "bye" }),
        ),
        op(
            "edit_file",
            json!({ "path": "notes/a.txt", "old_string": "absent", "new_string": "x" }),
        ),
        op(
            "append_file",
            json!({ "path": "notes/a.txt", "content": "!" }),
        ),
        op("read_file", json!({ "path": "notes/a.txt" })),
        op("list_directory", json!({ "path": "notes" })),
        op("file_info", json!({ "path": "notes/a.txt" })),
        op("create_directory", json!({ "path": "made/deep" })),
        op(
            "copy_file",
            json!({ "source": "notes/a.txt", "destination": "notes/b.txt" }),
        ),
        op(
            "move_file",
            json!({ "source": "notes/b.txt", "destination": "notes/c.txt" }),
        ),
        op("search_files", json!({ "pattern": "*.txt" })),
        op("search_files", json!({ "pattern": "(a+)+" })),
        op("delete_file", json!({ "path": "notes/c.txt" })),
        op("read_file", json!({ "path": "missing.txt" })),
        op("read_file", json!({ "path": "/etc/hostname" })),
        op("delete_file", json!({ "path": "." })),
    ]
}

#[test]
fn ssh_filesystem_matches_node() {
    let (answers, logs) = compare_ops("ssh filesystem", "ssh", fs_ops);
    let a = |i: usize| &answers[i];
    assert_eq!(a(1)["result"]["content"], "hello", "{}", a(1));
    assert_eq!(a(5)["result"]["content"], "bye!", "{}", a(5));
    assert!(
        a(3)["notExecuted"]
            .as_str()
            .unwrap()
            .contains("exactly once"),
        "{}",
        a(3)
    );
    assert_eq!(a(7)["result"]["isFile"], true, "{}", a(7));
    // notes/a.txt, notes/c.txt and the fixture repository's two files.
    assert_eq!(
        a(11)["result"]["results"].as_array().map(Vec::len),
        Some(4),
        "{}",
        a(11)
    );
    assert_eq!(
        a(12)["result"]["error"],
        "Invalid or too complex regex pattern"
    );
    assert!(
        a(14)["notExecuted"].as_str().unwrap().contains("ENOENT"),
        "{}",
        a(14)
    );
    assert_eq!(
        a(15)["notExecuted"],
        "Path is outside approved remote folders",
        "{}",
        a(15)
    );
    assert_eq!(
        a(16)["notExecuted"],
        "Cannot delete an environment root",
        "{}",
        a(16)
    );
    // Every handler but the refused search went over SSH, an edit that
    // matched twice: read, then write.
    assert_eq!(logs["ssh"].as_array().unwrap().len(), 17);
}

#[test]
fn sandbox_runs_match_node() {
    if let Some(reason) = bwrap_unavailable() {
        eprintln!("skipped: {reason}");
        return;
    }
    let (answers, logs) = compare("sandbox");
    assert_masked(&answers);
    assert_ran(
        &answers,
        &format!("<W>/home/.octipus/runtime-homes/{USER}/env-sandbox"),
    );
    assert!(logs["ssh"].as_array().unwrap().is_empty());
    for run in logs["gh"].as_array().unwrap() {
        assert_eq!(
            run["env"]["HOME"],
            format!("<W>/home/.octipus/runtime-homes/{USER}/env-sandbox")
        );
        assert!(run["env"].get("GH_TOKEN").is_none(), "{run}");
    }
}

/// Boundary and failure cases must agree as well as successful commands.
/// Each backend gets a private world; rejected calls must never reach SSH.
fn edge_cases_match_node(backend: &str) {
    let world = World::new();
    let template = ops(&world.d, backend)[6].clone();
    let mut cases = Vec::new();
    for args in [
        json!({ "command": "printf '%s' \"$DEPLOY_TOKEN\"; printf '%s' \"$DEPLOY_TOKEN\" >&2; exit 7", "useShell": true }),
        json!({ "command": "printf '%s' 'space and apostrophe'", "cwd": "repo/.." }),
        json!({ "command": "pwd", "cwd": "../root-sibling" }),
        json!({ "command": "pwd", "cwd": "../../" }),
        json!({ "command": "pwd", "cwd": 42 }),
    ] {
        let mut op = template.clone();
        op["args"] = args;
        cases.push(op);
    }
    // Empty vault values have the same fail-closed semantics as missing ones,
    // including the different shell and github/git error classifications.
    for group in ["shell", "github", "git"] {
        let index = match group {
            "github" => 0,
            "git" => 3,
            _ => 6,
        };
        let mut op = ops(&world.d, backend)[index].clone();
        op["secrets"]["deploy"] = json!("");
        cases.push(op);
    }
    let want = saved::saved("environment-runtime", &format!("{backend} edge cases"));
    let (answers, logs) = rust(&world, &cases);
    let got = saved::stable(&json!({ "answers": answers, "logs": logs }), "<W>");
    assert_eq!(
        got["answers"], want["answers"],
        "{backend} edge answers differ"
    );
    assert_eq!(
        got["logs"], want["logs"],
        "{backend} edge transport differs"
    );
    assert_masked(&answers);
    assert_eq!(answers[0]["result"]["exitCode"], 7);
    for stream in ["stdout", "stderr"] {
        assert_eq!(answers[0]["result"][stream], "[REDACTED_CREDENTIAL]");
    }
    assert_eq!(answers[1]["result"]["stdout"], "space and apostrophe");
    for i in [2, 3, 4, 5] {
        assert!(answers[i]["notExecuted"].is_string(), "{}", answers[i]);
    }
    for i in [6, 7] {
        assert!(answers[i]["error"].is_string(), "{}", answers[i]);
    }
    if backend == "ssh" {
        assert_eq!(logs["ssh"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn ssh_edge_cases_match_node() {
    edge_cases_match_node("ssh");
}

#[test]
fn sandbox_edge_cases_match_node() {
    if let Some(reason) = bwrap_unavailable() {
        eprintln!("skipped: {reason}");
        return;
    }
    edge_cases_match_node("sandbox");
}

/// A batch benchmark, including startup. Timings are evidence,
/// never pass/fail thresholds: shared CI load must not make this test flaky.
#[test]
fn shell_batch_benchmark() {
    for backend in ["ssh", "sandbox"] {
        if backend == "sandbox"
            && let Some(reason) = bwrap_unavailable()
        {
            eprintln!("sandbox benchmark skipped: {reason}");
            continue;
        }
        let world = World::new();
        let mut op = ops(&world.d, backend)[6].clone();
        op["args"] = json!({ "command": "printf benchmark" });
        let batch = vec![op; 20];
        let start = std::time::Instant::now();
        let (answers, _) = rust(&world, &batch);
        let rust_elapsed = start.elapsed();
        for answer in answers.as_array().unwrap() {
            assert_eq!(answer["result"]["exitCode"], 0);
            assert_eq!(answer["result"]["stdout"], "benchmark");
        }
        eprintln!("{backend}: 20 shell runs including startup: {rust_elapsed:?}");
    }
}

/// The `shell__env` probe answers as Node over SSH and in a sandbox that
/// mounts every program (only the probe command differs). Node's probe runs
/// its own Node binary, which an `installedPrograms: approved` sandbox does
/// not mount, so there Node fails where Rust answers: a recorded deviation,
/// Node's defect.
#[test]
fn env_probe_answers_and_the_sandbox_deviation() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let world = World::new();
    let expected = json!([{ "result": { "LANG": "C" } }, { "result": { "OCTI_UNSET": null } }]);
    let ops = env_probes(&world.d, "ssh");
    let (rust_answers, rust_logs) = rust(&world, &ops);
    assert_eq!(rust_answers, expected);
    let probes: Vec<&Value> = rust_logs["ssh"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["input"]["command"])
        .collect();
    assert_eq!(
        probes,
        [
            &json!("'printenv' 'LANG'"),
            &json!("'printenv' 'OCTI_UNSET'")
        ]
    );
    if let Some(reason) = bwrap_unavailable() {
        eprintln!("sandbox half skipped: {reason}");
        return;
    }
    let mut ops = env_probes(&world.d, "sandbox");
    let (rust_answers, _) = rust(&world, &ops);
    assert_eq!(rust_answers, expected);
    for op in &mut ops {
        op["environment"]["installedPrograms"] = json!("approved");
    }
    let (rust_answers, _) = rust(&world, &ops);
    assert_eq!(rust_answers, expected);
}
