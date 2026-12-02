//! Docker tool parity: the same calls run through Node's handlers
//! (tests/docker-peer.ts, src/tools/docker/index.ts with compose-policy.ts)
//! and through [`octipus_tools::Docker`] against one fake `docker` (a script
//! first on PATH that answers by rules and logs every argv, the working
//! directory of Compose runs and the captured files Compose is pointed at),
//! each side with its own copy of one migrated database holding the Compose
//! project reservations. Answers, the logged docker runs and the resulting
//! `docker_project_owners` rows must be equal, with the world directory, the
//! snapshot directory and the daemon digest (it hashes the host name) masked.
//! `fixtures/docker.json` is Node's side, recorded with
//! `RECORD_DOCKER_FIXTURE=1`, so the check outlives src/.
//!
//! Recorded deviation: Node's isolation ownership check (`docker inspect`)
//! runs with the whole process environment; Rust's runs credential-free like
//! every other docker call. The secret marker is compared separately.
//!
//! Needs Docker for the database (label `octipus-rust-test=1`, removed on
//! drop) and `python3` (the fake); the live comparison also needs the
//! repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_tools::{
    Docker, DockerConfig, ToolContext, ToolError, ToolGroup, WorkspaceConfig, call,
};
use serde_json::{Map, Value, json};
use sha2::Digest as _;
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const W1: &str = "33333333-3333-4333-8333-333333333333";
const CHILD: &str = "OCTIPUS_DOCKER_PARITY_CHILD";

const FAKE_DOCKER: &str = r#"#!/usr/bin/env python3
import json, os, signal, sys, time
root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
argv = sys.argv[1:]
files = {}
for i, a in enumerate(argv[:-1]):
    p = argv[i + 1]
    if a in ("-f", "--env-file") and p.startswith("/tmp/octipus-compose-snapshot-") and os.path.isfile(p):
        with open(p) as f:
            files[p] = {"text": f.read(), "mode": oct(os.stat(p).st_mode & 0o777)}
entry = {"argv": argv, "secret": "OCTI_TEST_SECRET" in os.environ}
if argv[:1] == ["--host"]:
    entry["cwd"] = os.getcwd()
if files:
    entry["files"] = files
with open(os.path.join(root, "docker-log.jsonl"), "a") as f:
    f.write(json.dumps(entry) + "\n")
def on_term(*_):
    with open(os.path.join(root, "docker-log.jsonl"), "a") as f:
        f.write(json.dumps({"terminated": argv}) + "\n")
    sys.exit(143)
signal.signal(signal.SIGTERM, on_term)
with open(os.path.join(root, "docker-rules.json")) as f:
    rules = json.load(f)
for r in rules:
    if all(t in argv for t in r["has"]):
        time.sleep(r.get("sleep", 0))
        sys.stdout.write(r.get("stdout", "") * r.get("repeat", 1))
        sys.stderr.write(r.get("stderr", ""))
        sys.exit(r.get("code", 0))
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/docker.json")
}

/// The daemon identity prefix both sides compute (`sha256(JSON([host, socket]))`).
fn daemon() -> String {
    let host = whoami::hostname().unwrap();
    let digest = sha2::Sha256::digest(json!([host, "unix:///var/run/docker.sock"]).to_string());
    digest.iter().fold(String::new(), |mut h, b| {
        use std::fmt::Write as _;
        let _ = write!(h, "{b:02x}");
        h
    })
}

struct World {
    _dir: tempfile::TempDir,
    d: String,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("octipus-docker-")
            .tempdir_in("/tmp")
            .unwrap();
        let d = std::fs::canonicalize(dir.path())
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let w = Self { _dir: dir, d };
        for sub in ["bin", "ws", "data", "repos"] {
            std::fs::create_dir_all(w.path(sub)).unwrap();
        }
        std::fs::write(w.path("bin/docker"), FAKE_DOCKER).unwrap();
        std::fs::set_permissions(w.path("bin/docker"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let compose = "services:\n  web:\n    image: nginx\n    ports: ['4300:80']\n";
        let repos: &[(&str, &str)] = &[
            ("good", compose),
            ("envrepo", compose),
            ("envdir", compose),
            ("envlink", compose),
            ("inc", "include:\n  - other.yaml\nservices: {}\n"),
            (
                "ext",
                "services:\n  a:\n    extends: {file: x.yaml, service: b}\n",
            ),
            (
                "interp",
                "services:\n  a:\n    image: x\n    env_file: ${HOME}/a.env\n",
            ),
            (
                "buildpriv",
                "services:\n  a:\n    build: {context: ., ssh: [default]}\n",
            ),
            (
                "secretfile",
                "secrets:\n  s:\n    file: ./s.txt\nservices: {}\n",
            ),
            (
                "envmissing",
                "services:\n  a:\n    image: x\n    env_file: missing.env\n",
            ),
            (
                "envoptional",
                "services:\n  a:\n    image: x\n    env_file:\n      - path: missing.env\n        required: false\n",
            ),
            ("buildmissing", "services:\n  a:\n    build: ./nope\n"),
            ("buildok", "services:\n  a:\n    build: .\n"),
            ("bad", "a: [\n"),
            ("empty", ""),
            ("scalar", "just text\n"),
            ("nullsvc", "services:\n  web:\n"),
            (
                "merge",
                "x-base: &b\n  extends: {service: z}\nservices:\n  web:\n    <<: *b\n    image: x\n",
            ),
            ("dupe", "services: {}\nservices: {}\n"),
            ("nullbuild", "services:\n  web:\n    build:\n"),
        ];
        for (name, text) in repos {
            std::fs::create_dir_all(w.repo(name)).unwrap();
            std::fs::write(format!("{}/compose.yaml", w.repo(name)), text).unwrap();
        }
        std::fs::write(format!("{}/alt.yml", w.repo("good")), compose).unwrap();
        std::fs::write(format!("{}/.env", w.repo("envrepo")), "A=1\n").unwrap();
        std::fs::create_dir(format!("{}/.env", w.repo("envdir"))).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", format!("{}/.env", w.repo("envlink"))).unwrap();
        std::fs::write(
            format!("{}/Dockerfile", w.repo("buildok")),
            "FROM scratch\n",
        )
        .unwrap();
        std::fs::create_dir_all(w.repo("big")).unwrap();
        std::fs::write(
            format!("{}/compose.yaml", w.repo("big")),
            "#".repeat(1_048_577),
        )
        .unwrap();
        std::fs::write(w.path("repos/outside.yaml"), compose).unwrap();
        std::fs::create_dir_all(w.repo("linkfile")).unwrap();
        std::os::unix::fs::symlink(
            w.path("repos/outside.yaml"),
            format!("{}/compose.yaml", w.repo("linkfile")),
        )
        .unwrap();
        std::os::unix::fs::symlink("/etc", w.repo("linkrepo")).unwrap();
        std::fs::write(w.path("docker-rules.json"), w.rules().to_string()).unwrap();
        w
    }

    fn path(&self, rel: &str) -> String {
        format!("{}/{rel}", self.d)
    }

    fn repo(&self, name: &str) -> String {
        self.path(&format!("repos/{name}"))
    }

    /// The fake's answers: the first rule whose tokens all appear in argv;
    /// otherwise exit 0 and no output.
    fn rules(&self) -> Value {
        let label = |p: &str| format!("label=com.docker.compose.project={p}");
        let good = format!("{}\n", self.repo("good"));
        let cfg = |p: &str, extra: Value| {
            let mut c = json!({ "name": p, "services": { "web": { "image": "nginx" } } });
            for (k, v) in extra.as_object().unwrap() {
                if k == "web" {
                    c["services"]["web"]
                        .as_object_mut()
                        .unwrap()
                        .extend(v.as_object().unwrap().clone());
                } else {
                    c[k] = v.clone();
                }
            }
            json!({ "has": ["config", p], "stdout": c.to_string() })
        };
        let bind = json!({ "web": { "volumes": [{ "type": "bind", "source": self.path("data"), "target": "/d" }] } });
        json!([
            { "has": ["ps", label("psfail")], "code": 3, "stderr": "daemon down\n" },
            { "has": ["ps", label("slow")], "sleep": 20 },
            { "has": ["ps", label("other")], "stdout": "c9\n" },
            { "has": ["inspect", "c9"], "stdout": "/different\n" },
            { "has": ["ps", label("mine")], "stdout": "c1\n" },
            { "has": ["inspect", "c1"], "stdout": good },
            { "has": ["ps", label("downleft")], "stdout": "c2\n" },
            { "has": ["inspect", "c2"], "stdout": good },
            { "has": ["ps", label("inspectfail")], "stdout": "c3\n" },
            { "has": ["inspect", "c3"], "code": 1 },
            { "has": ["volume", label("volfail")], "code": 2 },
            { "has": ["network", label("netfail")], "code": 4 },
            { "has": ["config", "cfgfail"], "code": 1, "stderr": "bad\n" },
            { "has": ["config", "cfgjson"], "stdout": "not json" },
            { "has": ["config", "cfgnull"], "stdout": "null" },
            cfg("cfgok", json!({
                "web": { "environment": { "A": "x$y" }, "ports": [{ "target": 80, "published": "4300" }] },
                "networks": { "default": { "name": "cfgok_default" } },
            })),
            cfg("cfgport", json!({ "web": { "ports": [{ "target": 80, "published": "8080" }] } })),
            cfg("cfgdyn", json!({ "web": { "ports": [{ "target": 80 }] } })),
            cfg("cfgext", json!({ "volumes": { "data": { "external": true } } })),
            cfg("cfgname", json!({ "networks": { "n": { "name": "other" } } })),
            cfg("cfgdriver", json!({ "networks": { "n": { "driver": "overlay" } } })),
            cfg("cfgsecret", json!({ "secrets": { "s": { "environment": "X" } } })),
            cfg("cfgpriv", json!({ "web": { "privileged": true } })),
            cfg("cfgdevices", json!({ "web": { "deploy": { "resources": { "reservations": { "devices": [{ "driver": "nvidia" }] } } } } })),
            cfg("cfgbind", bind.clone()),
            cfg("cfgbindok", bind),
            cfg("cfgbuild", json!({ "web": { "build": { "context": self.repo("good"), "ssh": ["default"] } } })),
            cfg("cfgbuildfs", json!({ "web": { "build": { "context": self.path("repos/good/nope") } } })),
            json!({ "has": ["config"], "stdout": json!({ "name": "x", "services": { "web": { "image": "nginx" } } }).to_string() }),
            { "has": ["down", "downfail"], "code": 1, "stderr": "stuck\n" },
            { "has": ["--all", "--format", "json"], "stdout": "[{\"Service\":\"web\",\"Health\":\"healthy\"}]\n" },
            { "has": ["--no-color"], "stdout": "web | hi\n" },
            { "has": ["up", "upfail"], "code": 1, "stderr": "no\n" },
            { "has": ["ps", "{{json .}}"], "stdout": "{\"ID\":\"a\",\"Names\":\"web\"}\nnot json\n0\n\r\n{\"ID\":\"b\"}\n" },
            { "has": ["inspect", "theirs"], "stdout": format!("{U2}\n") },
            { "has": ["inspect", "mine1"], "stdout": format!("{U1}\n") },
            { "has": ["inspect", "ghost"], "code": 1 },
            { "has": ["start", "quiet"], "stderr": "warn\n" },
            { "has": ["start"], "stdout": "web\n" },
            { "has": ["stop"], "stdout": " stopped \n" },
            { "has": ["logs", "app"], "stdout": "l1\nl2\n", "stderr": "e1\n" },
            { "has": ["build"], "stdout": "0123456789", "repeat": 600 },
            { "has": ["exec"], "stdout": "  out \n", "stderr": " err\n", "code": 2 },
        ])
    }

    /// Every docker run logged since the last call, and the log cleared.
    fn take_log(&self) -> Vec<Value> {
        let path = self.path("docker-log.jsonl");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(path);
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// World path, snapshot directory and daemon digest masked.
    fn mask(&self, v: &Value) -> Value {
        let text = v
            .to_string()
            .replace(&self.d, "<world>")
            .replace(&daemon(), "<daemon>");
        let snapshot =
            fancy_regex::Regex::new("/tmp/octipus-compose-snapshot-[A-Za-z0-9_]+").unwrap();
        serde_json::from_str(&snapshot.replace_all(&text, "<snapshot>")).unwrap()
    }
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn ops(w: &World) -> Vec<Value> {
    let repos = w.path("repos");
    let ctx = json!({ "projectPath": repos });
    let compose = |project: &str, repo: &str, operation: &str, extra: Value| {
        let mut args = json!({ "operation": operation, "project": project, "cwd": w.repo(repo) });
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({ "tool": "compose_project", "args": args, "ctx": ctx })
    };
    let with = |mut o: Value, key: &str, v: Value| {
        o[key] = v;
        o
    };
    let account = json!({ "authority": "account", "hostServices": true });
    let host_tools = json!({ "authority": "tools", "hostServices": true });
    let none = json!({});
    vec![
        json!({ "tool": "#manifest" }),
        // Argument refusals
        compose("p", "good", "restart", none.clone()),
        compose(
            "p",
            "good",
            "up",
            json!({ "operation": ["up"], "project": "arr" }),
        ),
        compose("Bad", "good", "up", none.clone()),
        compose("p", "good", "up", json!({ "project": 5 })),
        compose("p", "good", "up", json!({ "cwd": "repos/good" })),
        compose("p", "good", "up", json!({ "approvedPorts": [0] })),
        compose("p", "good", "up", json!({ "approvedPorts": [1.5] })),
        compose("p", "good", "up", json!({ "approvedPorts": "80" })),
        compose("p", "good", "up", json!({ "approvedBindPaths": ["rel"] })),
        compose("p", "good", "up", json!({ "timeout": 999 })),
        compose("p", "good", "up", json!({ "timeout": 1000.5 })),
        compose("p", "good", "up", json!({ "timeout": "1000" })),
        compose("p", "good", "up", json!({ "build": "yes" })),
        compose("p", "good", "up", json!({ "build": null })),
        compose("p", "good", "up", json!({ "services": ["-x"] })),
        compose("p", "good", "up", json!({ "services": "web" })),
        compose("p", "good", "down", json!({ "services": ["web"] })),
        compose("p", "good", "status", json!({ "build": true })),
        compose("p", "good", "logs", json!({ "forceRecreate": 1 })),
        with(
            compose("p", "good", "up", none.clone()),
            "isolation",
            json!(true),
        ),
        with(
            with(
                compose("p", "good", "up", none.clone()),
                "isolation",
                json!(true),
            ),
            "ctx",
            json!({ "userId": "u1", "projectPath": repos }),
        ),
        with(
            compose("p", "good", "up", none.clone()),
            "ctx",
            json!({ "userId": "u1" }),
        ),
        // Paths
        compose("p", "good", "up", json!({ "cwd": "/etc" })),
        compose("p", "linkrepo", "up", none.clone()),
        compose("p", "nope", "up", none.clone()),
        compose("p", "good", "up", json!({ "file": "../outside.yaml" })),
        compose("p", "good", "up", json!({ "file": "missing.yaml" })),
        compose("p", "linkfile", "up", none.clone()),
        compose(
            "p",
            "good",
            "up",
            json!({ "cwd": format!("{}/x\u{0}", w.repo("good")) }),
        ),
        // Raw Compose policy
        compose("p", "inc", "up", none.clone()),
        compose("p", "ext", "up", none.clone()),
        compose("p", "interp", "up", none.clone()),
        compose("p", "buildpriv", "up", none.clone()),
        compose("p", "secretfile", "up", none.clone()),
        compose("p", "envmissing", "up", none.clone()),
        compose("envopt", "envoptional", "up", none.clone()),
        compose("p", "buildmissing", "up", none.clone()),
        compose("bok", "buildok", "up", none.clone()),
        compose("p", "bad", "up", none.clone()),
        compose("p", "empty", "up", none.clone()),
        compose("p", "scalar", "up", none.clone()),
        compose("p", "big", "up", none.clone()),
        compose("p", "nullsvc", "up", none.clone()),
        compose("p", "dupe", "up", none.clone()),
        compose("p", "nullbuild", "up", none.clone()),
        compose("alt", "good", "status", json!({ "file": "alt.yml" })),
        // .env
        compose("envok", "envrepo", "status", none.clone()),
        compose("p", "envdir", "up", none.clone()),
        compose("p", "envlink", "up", none.clone()),
        // Project resources and ownership
        compose("psfail", "good", "up", none.clone()),
        compose("other", "good", "up", none.clone()),
        compose("inspectfail", "good", "up", none.clone()),
        compose("volfail", "good", "up", none.clone()),
        compose("netfail", "good", "up", none.clone()),
        compose("cfgfail", "good", "up", none.clone()),
        compose("cfgjson", "good", "up", none.clone()),
        compose("cfgnull", "good", "up", none.clone()),
        compose("taken", "good", "up", none.clone()),
        compose("scoped", "good", "up", none.clone()),
        // A workspace-scoped call: the scope's own reservation is accepted.
        // (Personal WorkspaceFS of a workspace needs the workspace manager,
        // so this runs with account authority, which resolves no workspace.)
        with(
            with(
                compose("scoped", "good", "status", none.clone()),
                "ctx",
                json!({ "workspaceId": W1, "projectPath": repos }),
            ),
            "env",
            account.clone(),
        ),
        // Normalised configuration policy
        compose("cfgport", "good", "up", none.clone()),
        compose("cfgport", "good", "up", json!({ "approvedPorts": [8080] })),
        compose("cfgdyn", "good", "up", json!({ "approvedPorts": [80] })),
        compose("cfgext", "good", "up", none.clone()),
        compose("cfgname", "good", "up", none.clone()),
        compose("cfgdriver", "good", "up", none.clone()),
        compose("cfgsecret", "good", "up", none.clone()),
        compose("cfgpriv", "good", "up", none.clone()),
        compose("cfgdevices", "good", "up", none.clone()),
        compose("cfgbind", "good", "up", none.clone()),
        compose(
            "cfgbindok",
            "good",
            "up",
            json!({ "approvedBindPaths": [w.path("data")] }),
        ),
        compose(
            "cfgbindok",
            "good",
            "up",
            json!({ "approvedBindPaths": [w.path("nope")] }),
        ),
        compose("cfgbuild", "good", "up", none.clone()),
        compose("cfgbuildfs", "good", "up", none.clone()),
        // Lifecycle
        compose("cfgok", "good", "up", json!({ "approvedPorts": [4300] })),
        compose(
            "cfgok",
            "good",
            "status",
            json!({ "approvedPorts": [4300] }),
        ),
        compose("cfgok", "good", "logs", json!({ "approvedPorts": [4300] })),
        compose("cfgok", "good", "down", json!({ "approvedPorts": [4300] })),
        compose(
            "upall",
            "good",
            "up",
            json!({ "build": true, "forceRecreate": true, "services": ["web", "db.1"], "timeout": 61000 }),
        ),
        compose("upfail", "good", "up", json!({ "timeout": 3000 })),
        compose("mine", "good", "status", none.clone()),
        compose("downleft", "good", "down", none.clone()),
        compose("downfail", "good", "down", none.clone()),
        with(
            with(
                compose("hostsvc", "good", "status", none.clone()),
                "isolation",
                json!(true),
            ),
            "env",
            host_tools,
        ),
        // Account authority on a host environment with host services
        with(
            compose("acct", "inc", "up", json!({ "build": true })),
            "env",
            account.clone(),
        ),
        with(
            compose("acct", "inc", "down", none.clone()),
            "env",
            account.clone(),
        ),
        with(
            compose("psfail", "good", "up", none.clone()),
            "env",
            account.clone(),
        ),
        with(
            compose("other", "good", "up", none.clone()),
            "env",
            account.clone(),
        ),
        with(
            compose("taken", "good", "logs", none.clone()),
            "env",
            account.clone(),
        ),
        with(
            compose("mine", "good", "status", none.clone()),
            "env",
            account.clone(),
        ),
        with(
            with(
                compose("p", "good", "up", json!({ "cwd": "/etc" })),
                "env",
                account.clone(),
            ),
            "isolation",
            json!(true),
        ),
        with(compose("p", "nope", "up", none.clone()), "env", account),
        // Containers
        op("list_containers", json!({})),
        op("list_containers", json!({ "show_all": true })),
        with(
            op("list_containers", json!({ "show_all": 0 })),
            "isolation",
            json!(true),
        ),
        with(
            with(op("list_containers", json!({})), "isolation", json!(true)),
            "ctx",
            json!({ "userId": "system" }),
        ),
        with(
            with(op("list_containers", json!({})), "isolation", json!(true)),
            "ctx",
            json!({ "userId": "bob" }),
        ),
        op("start_container", json!({ "container": "web" })),
        op("start_container", json!({ "container": "quiet" })),
        op("start_container", json!({ "container": "a;b" })),
        op("start_container", json!({})),
        with(
            op("start_container", json!({ "container": "theirs" })),
            "isolation",
            json!(true),
        ),
        with(
            op("start_container", json!({ "container": "mine1" })),
            "isolation",
            json!(true),
        ),
        with(
            op("start_container", json!({ "container": "ghost" })),
            "isolation",
            json!(true),
        ),
        op("stop_container", json!({ "container": "web" })),
        op(
            "stop_container",
            json!({ "container": "web", "timeout": 3 }),
        ),
        op(
            "stop_container",
            json!({ "container": "web", "timeout": 0 }),
        ),
        with(
            op("stop_container", json!({ "container": "theirs" })),
            "isolation",
            json!(true),
        ),
        op("container_logs", json!({ "container": "app" })),
        op(
            "container_logs",
            json!({ "container": "app", "tail": 5, "since": "10m" }),
        ),
        op(
            "container_logs",
            json!({ "container": "app", "since": "1m;x" }),
        ),
        op(
            "container_logs",
            json!({ "container": "none", "since": "" }),
        ),
        with(
            op("container_logs", json!({ "container": "mine1" })),
            "isolation",
            json!(true),
        ),
        op("build_image", json!({ "path": ".", "tag": "app:1" })),
        op(
            "build_image",
            json!({ "path": ".", "tag": "app:1", "dockerfile": "D.f" }),
        ),
        op("build_image", json!({ "path": "$(x)", "tag": "app:1" })),
        op(
            "build_image",
            json!({ "path": ".", "tag": "a", "dockerfile": "a|b" }),
        ),
        with(
            op("build_image", json!({ "path": ".", "tag": "a" })),
            "isolation",
            json!(true),
        ),
        op(
            "exec_command",
            json!({ "container": "web", "command": "ls; echo $HOME" }),
        ),
        op("exec_command", json!({ "container": "web" })),
        with(
            op(
                "exec_command",
                json!({ "container": "theirs", "command": "id" }),
            ),
            "isolation",
            json!(true),
        ),
        op("no_such", json!({})),
    ]
}

/// The isolated environment both sides run in.
fn isolated(cmd: &mut Command, w: &World) {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![PathBuf::from(w.path("bin"))];
    paths.extend(std::env::split_paths(&path));
    cmd.env_clear()
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("HOME", w.path("ws"))
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("TMPDIR", "/tmp")
        .env("OCTI_TEST_SECRET", "must-not-reach-docker");
}

fn node(w: &World, url: &str, ops: &[Value]) -> Vec<Value> {
    let root = common::repo();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    isolated(&mut cmd, w);
    let out = cmd
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/docker-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("WORKSPACE_PATH", w.path("ws"))
        .env("DATABASE_URL", url)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "docker peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

/// The Rust side, in a child test process with the isolated environment.
fn rust(w: &World, url: &str, ops: &[Value]) -> Vec<Value> {
    let ops_file = w.path("ops.json");
    let out_file = w.path("answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    isolated(&mut cmd, w);
    let out = cmd
        .args(["--exact", "rust_side", "--nocapture", "--include-ignored"])
        .current_dir(&w.d)
        .env(CHILD, &ops_file)
        .env("OCTIPUS_DOCKER_PARITY_OUT", &out_file)
        .env("OCTIPUS_DOCKER_PARITY_DB", url)
        .env("OCTIPUS_DOCKER_PARITY_WS", w.path("ws"))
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
    serde_json::from_str(&answers).unwrap()
}

fn answer(db: &PgPool, ws: &str, op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    let config = DockerConfig {
        isolation_enforced: op["isolation"] == true,
        workspace: WorkspaceConfig {
            root_path: ws.to_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
    };
    let group = Docker::new(db.clone(), config);
    if tool == "#manifest" {
        return group
            .handlers()
            .iter()
            .map(|h| {
                // Node registers `permissionAction` for compose only.
                let mut m = json!({ "name": h.name, "description": h.description, "parameters": h.parameters });
                if h.permission_action != h.name {
                    m["action"] = json!(h.permission_action);
                }
                m
            })
            .collect();
    }
    let args: Map<String, Value> = op["args"].as_object().cloned().unwrap();
    let action = group
        .handlers()
        .iter()
        .find(|h| h.name == tool)
        .map(|h| group.permission_action(h, &args));
    let Some(action) = action else {
        return json!({ "error": format!("no handler {tool}") });
    };
    let c = &op["ctx"];
    let env = &op["env"];
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: c["userId"].as_str().unwrap_or(U1).into(),
        session_id: "s1".into(),
        role: "coding".into(),
        project_path: c["projectPath"].as_str().map(Into::into),
        workspace_id: c["workspaceId"].as_str().map(Into::into),
        account_authority: env["authority"] == "account",
        host_services: env["hostServices"] == true,
        ..ToolContext::default()
    };
    match call(&group, tool, &args, &ctx) {
        Ok(result) => json!({ "action": action, "result": result }),
        Err(ToolError::NotExecuted(m)) => json!({ "action": action, "notExecuted": m }),
        Err(ToolError::Failed(m)) => json!({ "action": action, "error": m }),
    }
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
    let url = std::env::var("OCTIPUS_DOCKER_PARITY_DB").unwrap();
    let ws = std::env::var("OCTIPUS_DOCKER_PARITY_WS").unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let answers = rt.block_on(async {
        let db = PgPool::connect(&url).await.unwrap();
        tokio::task::spawn_blocking(move || {
            ops.iter()
                .map(|op| answer(&db, &ws, op))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap()
    });
    std::fs::write(
        std::env::var_os("OCTIPUS_DOCKER_PARITY_OUT").unwrap(),
        Value::Array(answers).to_string(),
    )
    .unwrap();
}

/// One seeded database per side, copied from the migrated one.
async fn databases(url: &str, pool: PgPool, w: &World) -> (String, String) {
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let db = PgPool::connect(&url.replace("/octipus", &format!("/{name}")))
            .await
            .unwrap();
        let daemon = daemon();
        for (project, repo, ws) in [
            ("taken", "/elsewhere".to_owned(), None),
            ("scoped", w.repo("good"), Some(W1)),
        ] {
            sqlx::query("INSERT INTO docker_project_owners (identity, repo_path, user_id, workspace_id) VALUES ($1, $2, $3, $4)")
                .bind(format!("{daemon}:{project}"))
                .bind(repo)
                .bind(U1)
                .bind(ws)
                .execute(&db)
                .await
                .unwrap();
        }
        db.close().await;
    }
    admin.close().await;
    (
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

async fn rows(url: &str) -> Value {
    let db = PgPool::connect(url).await.unwrap();
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT concat_ws(' | ', identity, repo_path, user_id, coalesce(workspace_id, '-')) FROM docker_project_owners ORDER BY identity",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    db.close().await;
    json!(rows)
}

/// The secret marker out of the log: Node's isolation `inspect` carries the
/// process environment (the recorded deviation); every Rust run is clean.
fn split_secret(log: Vec<Value>) -> (Vec<Value>, Vec<bool>) {
    log.into_iter()
        .map(|mut e| {
            let secret = e["secret"] == true;
            e.as_object_mut().unwrap().remove("secret");
            (e, secret)
        })
        .unzip()
}

/// One whole run: Node's side (unless `fixture_only`) and Rust's, masked.
async fn run_both(
    fixture_only: bool,
    ops: fn(&World) -> Vec<Value>,
) -> (Option<Value>, Value, Vec<bool>, Vec<Value>) {
    let w = World::new();
    let ops = ops(&w);
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool, &w).await;
    let node_side = if fixture_only {
        None
    } else {
        let answers = node(&w, &node_url, &ops);
        let (log, secrets) = split_secret(w.take_log());
        // The only runs that may see the secret: isolation's inspect.
        for (entry, secret) in log.iter().zip(&secrets) {
            let inspect_label = entry["argv"][0] == "inspect"
                && entry["argv"][2]
                    .as_str()
                    .is_some_and(|f| f.contains("octipus.user_id"));
            assert_eq!(
                *secret, inspect_label,
                "Node secret exposure changed: {entry}"
            );
        }
        Some(w.mask(&json!({ "answers": answers, "docker": log, "rows": rows(&node_url).await })))
    };
    let answers = rust(&w, &rust_url, &ops);
    let (log, secrets) = split_secret(w.take_log());
    let rust_side =
        w.mask(&json!({ "answers": answers, "docker": log, "rows": rows(&rust_url).await }));
    (node_side, rust_side, secrets, ops)
}

fn recorded() -> Value {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/docker.json (record with RECORD_DOCKER_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_same(got: &Value, want: &Value, ops: &[Value], what: &str) {
    let (ga, wa) = (
        got["answers"].as_array().unwrap(),
        want["answers"].as_array().unwrap(),
    );
    assert_eq!(ga.len(), wa.len(), "answer counts differ from {what}");
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(ga[i], wa[i], "op {i} differs from {what}: {op}");
    }
    let (gl, wl) = (
        got["docker"].as_array().unwrap(),
        want["docker"].as_array().unwrap(),
    );
    for (i, (g, x)) in gl.iter().zip(wl).enumerate() {
        assert_eq!(g, x, "docker run {i} differs from {what}");
    }
    assert_eq!(gl.len(), wl.len(), "docker run counts differ from {what}");
    assert_eq!(
        got["rows"], want["rows"],
        "project reservations differ from {what}"
    );
}

/// Facts the recording must show, whatever both sides agree on.
fn assert_semantics(doc: &Value) {
    let docker = doc["docker"].as_array().unwrap();
    // Lifecycle runs on the captured JSON, `$` escaped, private, never the
    // repository file; the source text is captured too.
    let up = docker
        .iter()
        .find(|e| {
            e["argv"].as_array().unwrap().contains(&json!("up"))
                && e["argv"].as_array().unwrap().contains(&json!("cfgok"))
        })
        .expect("cfgok up ran");
    let snapshot = &up["files"]["<snapshot>/compose.json"];
    assert!(snapshot["text"].as_str().unwrap().contains("x$$y"), "{up}");
    assert_eq!(snapshot["mode"], "0o600");
    assert_eq!(up["cwd"], "<world>/repos/good");
    // Down never removes volumes.
    assert!(
        docker
            .iter()
            .all(|e| !e["argv"].as_array().unwrap().contains(&json!("--volumes")))
    );
    // Refused reservations leave the seeded rows; approved ones add theirs.
    let rows = doc["rows"].to_string();
    assert!(rows.contains("<daemon>:taken | /elsewhere"), "{rows}");
    assert!(
        rows.contains("<daemon>:cfgok | <world>/repos/good"),
        "{rows}"
    );
}

/// Node and Rust give equal answers, docker runs and reservations; Node's
/// side is still the fixture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (node_side, rust_side, secrets, ops) = run_both(false, ops).await;
    let node_side = node_side.unwrap();
    assert_same(&rust_side, &node_side, &ops, "Node");
    assert!(
        secrets.iter().all(|s| !s),
        "a Rust docker run saw the secret"
    );
    assert_semantics(&node_side);
    if std::env::var_os("RECORD_DOCKER_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node_side).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node_side,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_, rust_side, secrets, ops) = run_both(true, ops).await;
    let recorded = recorded();
    assert_same(&rust_side, &recorded, &ops, "the fixture");
    assert!(
        secrets.iter().all(|s| !s),
        "a Rust docker run saw the secret"
    );
    assert_semantics(&rust_side);
}

/// Known issue 25: js-yaml 5 keeps `<<` as a plain key, so Node's raw-file
/// guard misses an `extends` (or `env_file`, build path) inside a merged
/// anchor, which `docker compose` then applies. Rust vets the merged form.
fn fixed(w: &World) -> Vec<Value> {
    vec![json!({
        "tool": "compose_project",
        "args": { "operation": "up", "project": "p", "cwd": w.repo("merge") },
        "ctx": { "projectPath": w.path("repos") },
    })]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let live = std::env::var_os("OCTIPUS_DOCKER_PARITY_NODE_DEFECTS").is_some();
    let (node_side, rust_side, _, _) = run_both(!live, fixed).await;
    assert_eq!(
        rust_side["answers"],
        json!([{ "action": "compose", "notExecuted": "Compose extends is unsupported; keep configuration in the approved repository" }])
    );
    assert_eq!(rust_side["docker"], json!([]), "a refused call ran docker");
    if let Some(node_side) = node_side {
        assert_eq!(
            node_side["answers"][0]["result"]["executed"], true,
            "Node no longer shows issue 25"
        );
    }
}

/// A run past the Compose deadline gets SIGTERM (which the docker client
/// proxies to an attached container) and the call fails naming the
/// deadline; the remaining milliseconds are not deterministic, so this is
/// Rust-only.
fn slow(w: &World) -> Vec<Value> {
    vec![json!({
        "tool": "compose_project",
        "args": { "operation": "status", "project": "slow", "cwd": w.repo("good"), "timeout": 1000 },
        "ctx": { "projectPath": w.path("repos") },
    })]
}

/// Exercise each security switch separately: a neighbouring switch must not
/// accidentally mask a missing guard. Fake Compose emits each normalized form.
fn policy_matrix(w: &World) -> Vec<Value> {
    let mut configs = Vec::new();
    for key in [
        "runtime",
        "gpus",
        "device_cgroup_rules",
        "userns_mode",
        "cgroup",
        "cgroup_parent",
        "security_opt",
        "privileged",
        "network_mode",
        "pid",
        "ipc",
        "devices",
        "cap_add",
        "volumes_from",
        "container_name",
        "use_api_socket",
        "develop",
        "provider",
        "post_start",
        "pre_stop",
    ] {
        configs.push(json!({ "services": { "web": { key: true } } }));
    }
    configs.push(json!({ "services": { "web": {
        "deploy": { "resources": { "reservations": { "devices": [] } } }
    } } }));
    for kind in ["volumes", "networks", "secrets", "configs"] {
        for resource in [
            json!({ "external": true }),
            json!({ "driver_opts": {} }),
            json!({ "driver": "overlay" }),
            json!({ "name": "foreign_resource" }),
            json!({ "file": "secret.txt" }),
            json!({ "environment": "HOST_VALUE" }),
        ] {
            configs.push(json!({ kind: { "resource": resource } }));
        }
    }
    for (key, value) in [
        ("privileged", json!(true)),
        ("network", json!("host")),
        ("entitlements", json!([])),
        ("ssh", json!([])),
        ("secrets", json!([])),
        ("additional_contexts", json!({})),
    ] {
        configs.push(json!({ "services": { "web": { "build": { key: value } } } }));
    }
    for published in [
        Value::Null,
        json!(""),
        json!("80-81"),
        json!("80/tcp"),
        json!(-1),
    ] {
        configs.push(json!({ "services": { "web": { "ports": [{ "published": published }] } } }));
    }
    let mut rules = w.rules().as_array().unwrap().clone();
    let mut ops = Vec::new();
    for (i, config) in configs.into_iter().enumerate() {
        let project = format!("policy{i}");
        let mut config = config.as_object().unwrap().clone();
        config.insert("name".into(), json!(project));
        rules.insert(0, json!({ "has": ["config", project], "stdout": config }));
        // The fake emits strings, like the real CLI, not JSON values.
        rules[0]["stdout"] = json!(rules[0]["stdout"].to_string());
        ops.push(json!({
            "tool": "compose_project",
            "args": { "operation": "up", "project": project, "cwd": w.repo("good") },
            "ctx": { "projectPath": w.path("repos") },
        }));
    }
    std::fs::write(w.path("docker-rules.json"), json!(rules).to_string()).unwrap();
    ops
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_normalized_policy_switch_refuses_before_execution() {
    let (node_side, rust_side, secrets, ops) = run_both(false, policy_matrix).await;
    assert_eq!(ops.len(), 56);
    assert_same(&rust_side, &node_side.unwrap(), &ops, "Node policy matrix");
    for (op, answer) in ops.iter().zip(rust_side["answers"].as_array().unwrap()) {
        assert!(
            answer["notExecuted"].is_string(),
            "policy did not refuse: {op}: {answer}"
        );
    }
    for entry in rust_side["docker"].as_array().unwrap() {
        assert!(
            !entry["argv"].as_array().unwrap().contains(&json!("up")),
            "refused policy ran up: {entry}"
        );
    }
    assert!(secrets.iter().all(|secret| !secret));
}

fn merged_sources(w: &World) -> Vec<Value> {
    [
        "env_file: ../outside.yaml",
        "build: {context: ..}",
        "build: {context: '.', dockerfile: '${HOME}/Dockerfile'}",
    ]
    .iter()
    .enumerate()
    .map(|(i, source)| {
        let repo = w.repo(&format!("merged-source-{i}"));
        std::fs::create_dir(&repo).unwrap();
        std::fs::write(
            format!("{repo}/compose.yaml"),
            format!(
                "x-base: &base\n  {source}\nservices:\n  web:\n    <<: *base\n    image: nginx\n"
            ),
        )
        .unwrap();
        json!({
            "tool": "compose_project",
            "args": { "operation": "up", "project": format!("merged{i}"), "cwd": repo },
            "ctx": { "projectPath": w.path("repos") },
        })
    })
    .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merged_file_sources_cannot_escape_raw_policy() {
    let live = std::env::var_os("OCTIPUS_DOCKER_PARITY_NODE_DEFECTS").is_some();
    let (node_side, rust_side, _, _) = run_both(!live, merged_sources).await;
    for (i, answer) in rust_side["answers"].as_array().unwrap().iter().enumerate() {
        let expected = if i == 2 {
            "Compose file and build paths must be literal repository paths; environment interpolation in these paths is unsupported"
        } else {
            "Compose host files must resolve inside the approved repository"
        };
        assert_eq!(
            answer,
            &json!({ "action": "compose", "notExecuted": expected })
        );
    }
    assert_eq!(rust_side["docker"], json!([]), "raw refusal ran docker");
    if let Some(node_side) = node_side {
        for answer in node_side["answers"].as_array().unwrap() {
            assert_eq!(answer["result"]["executed"], true, "Node issue 25 changed");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn docker_runs_past_their_deadline_are_terminated() {
    let w = World::new();
    let ops = slow(&w);
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool, &w).await;
    // Time only the Rust call: database setup alone took minutes under a
    // loaded workspace gate (9dda6e78). The bound catches a call that hangs
    // after its deadline; SIGTERM itself is proven by the fake's log.
    let started = std::time::Instant::now();
    let answers = rust(&w, &rust_url, &ops);
    let elapsed = started.elapsed();
    let (log, _) = split_secret(w.take_log());
    let rust_side = w.mask(&json!({ "answers": answers, "docker": log }));
    let error = rust_side["answers"][0]["error"].as_str().unwrap();
    let ms = error
        .strip_prefix("Docker command timed out after ")
        .and_then(|e| e.strip_suffix("ms: docker --host"))
        .unwrap_or_else(|| panic!("{error}"));
    assert!(ms.parse::<u64>().unwrap() <= 1000, "{error}");
    let log = rust_side["docker"].as_array().unwrap();
    assert!(
        log.iter().any(|e| e["terminated"].is_array()),
        "the fake saw no SIGTERM: {log:?}"
    );
    assert!(elapsed < std::time::Duration::from_mins(1), "{elapsed:?}");
}
