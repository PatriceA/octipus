//! Scorer host parity: `parseScorers`, `commandScorerShapeError`,
//! `requoteSplitPath`, `scorerEnvironmentError` and the gate's
//! `file_exists` / `command_exit_zero` checks answered by Node's real
//! scorer module (tests/scorer-host-peer.ts, with the real permission check,
//! flow guard and approval route) and by [`octipus_tools::scorers`] over the
//! same seeded database and the same tree; the answers must be equal.
//!
//! Covered: every `parseScorers` refusal and normalisation, command shapes
//! (shell strings behind wrappers, builtins, metacharacters), the path
//! re-quote, directory switches before and after the spawn, `file_exists`
//! in the workspace, the project, outside and without a workspace, and
//! `command_exit_zero` passing, failing with output, timing out, cancelled
//! before and during the run, refused by capability, shape, policy,
//! permission (ASK, DENY, no user) and the flow guard (a stored secret, a
//! group thread holding private data and outsider text, an e-mail run that
//! read private data, a taint the child's own turn gained after an earlier
//! gate passed), a missing binary, a missing workspace, a spent gate budget
//! and `any_of`.
//!
//! `fixtures/scorer-host.json` is Node's answer (`RECORD_SCORER_HOST_FIXTURE=1`)
//! so the check outlives src/. Needs Docker (label `octipus-rust-test=1`,
//! removed on drop); the live comparison also needs `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use octipus_agent::swarm::{Scorable, Scorer, ScorerContext, run_scorers};
use octipus_tools::middleware::Caller;
use octipus_tools::permissions::Rules;
use octipus_tools::scorers::{
    EnvironmentCheck, ScorerScope, ScorerSettings, ToolScorerHost, command_scorer_shape_error,
    parse_scorers, requote_split_path, scorer_environment_error,
};
use octipus_tools::shell::ShellConfig;
use octipus_tools::shell::sandbox::SandboxMode;
use octipus_tools::{ToolContext, WorkspaceConfig};
use serde_json::{Value, json};
use sqlx::PgPool;

const ALLOWED: &str = "11111111-1111-4111-8111-111111111111";
const ASKED: &str = "22222222-2222-4222-8222-222222222222";
const DENIED: &str = "33333333-3333-4333-8333-333333333333";
const TAINTED: &str = "55555555-5555-4555-8555-555555555555";
/// Private data and untrusted text, in a group thread (the root turn's
/// `markSharedAudience` persisted the transcript taint).
const GROUP: &str = "66666666-6666-4666-8666-666666666666";
/// Private data read in a run that came in by e-mail.
const EMAILED: &str = "77777777-7777-4777-8777-777777777777";
/// Clean until the child's own turn reads credentials (`observeFlow`).
const LIVE: &str = "88888888-8888-4888-8888-888888888888";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}'),
  ('33333333-3333-4333-8333-333333333333', 'u3', '{}');
INSERT INTO skill_permissions (id, user_id, skill_id, action, level, conditions, expires_at) VALUES
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', '11111111-1111-4111-8111-111111111111', 'shell', 'execute', 'ALLOW', '[]', NULL),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb', '33333333-3333-4333-8333-333333333333', 'shell', 'execute', 'DENY', '[]', NULL);
INSERT INTO sessions (id, user_id, channel_type, channel_id, flow_label) VALUES
  ('55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111', 'webchat', 'scorer-1', '{"secret": "filesystem:read"}'),
  ('66666666-6666-4666-8666-666666666666', '11111111-1111-4111-8111-111111111111', 'webchat', 'scorer-2', '{"private": "data:query", "suspicious": "group-channel:transcript"}'),
  ('77777777-7777-4777-8777-777777777777', '11111111-1111-4111-8111-111111111111', 'email', 'scorer-3', '{"private": "mail:read"}'),
  ('88888888-8888-4888-8888-888888888888', '11111111-1111-4111-8111-111111111111', 'webchat', 'scorer-4', NULL);
UPDATE sessions SET group_channel_id = gen_random_uuid() WHERE id = '66666666-6666-4666-8666-666666666666';
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scorer-host.json")
}

/// The tree both sides check: a workspace, a project, a file outside both
/// and a path with a space in it. It sits in a private parent so that
/// `unbind` rewriting the parent to `{P}` never touches a shared prefix
/// such as `/tmp` in the fixed literals the ops carry.
fn world() -> (tempfile::TempDir, PathBuf) {
    let parent = tempfile::Builder::new()
        .prefix("scorer host ")
        .tempdir()
        .unwrap();
    let dir = parent.path().join("world");
    let w = |rel: &str| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x\n").unwrap();
    };
    for rel in [
        "ws/report.md",
        "ws/sub dir/t.txt",
        "proj/pkg.txt",
        "outside.txt",
        "Github Rep/proj/t.txt",
    ] {
        w(rel);
    }
    (parent, dir)
}

fn gate(scorers: Value, ctx: Value) -> Value {
    json!({ "gate": { "scorers": scorers, "ctx": ctx } })
}

fn cmd(command: &str) -> Value {
    json!([{ "kind": "command_exit_zero", "command": command }])
}

fn file(path: &str) -> Value {
    json!([{ "kind": "file_exists", "path": path }])
}

fn ops() -> Vec<Value> {
    let ws = json!({ "userId": ALLOWED, "workspaceRoot": "{W}/ws", "canRunCommands": true });
    let with = |extra: Value| {
        let mut c = ws.clone();
        for (k, v) in extra.as_object().unwrap() {
            c[k] = v.clone();
        }
        c
    };
    let mut ops = vec![json!({ "parseAbsent": true }), json!({ "parse": null })];
    for raw in [
        json!({}),
        json!("x"),
        json!([1]),
        json!([null]),
        json!([[]]),
        json!([{}]),
        json!([{ "kind": 3 }]),
        json!([{ "kind": ["a", null] }]),
        json!([{ "kind": { "x": 1 } }]),
        json!([{ "kind": "nope" }]),
        json!(vec![json!({ "kind": "non_empty" }); 21]),
        json!(vec![json!({ "kind": "non_empty" }); 20]),
        json!([{ "kind": "contains", "value": "" }]),
        json!([{ "kind": "contains", "value": "ok", "on": "notes" }]),
        json!([{ "kind": "contains", "value": "ok", "on": "other" }]),
        json!([{ "kind": "regex", "pattern": "a+" , "flags": "i" }]),
        json!([{ "kind": "regex", "pattern": "a+", "flags": null }]),
        json!([{ "kind": "regex", "pattern": "(a+)+$" }]),
        json!([{ "kind": "regex", "pattern": "é".repeat(201) }]),
        json!([{ "kind": "regex", "pattern": "😀".repeat(101) }]),
        json!([{ "kind": "regex", "pattern": "a".repeat(200) }]),
        json!([{ "kind": "regex" }]),
        json!([{ "kind": "json" }]),
        json!([{ "kind": "json", "requiredKeys": [], "object": false }]),
        json!([{ "kind": "json", "requiredKeys": ["a", "b"], "object": true }]),
        json!([{ "kind": "json", "requiredKeys": ["a", 1] }]),
        json!([{ "kind": "json", "object": "yes" }]),
        json!([{ "kind": "file_exists", "path": "" }]),
        json!([{ "kind": "file_exists", "path": "a.md" }]),
        json!([{ "kind": "side_effect" }]),
        json!([{ "kind": "side_effect", "requireWorkingTools": false }]),
        json!([{ "kind": "side_effect", "minFilesChanged": 1.0, "maxToolErrors": 0 }]),
        json!([{ "kind": "side_effect", "minCommandsRun": -1 }]),
        json!([{ "kind": "side_effect", "minCommandsRun": 1.5 }]),
        json!([{ "kind": "side_effect", "minCommandsRun": null }]),
        json!([{ "kind": "side_effect", "requireWorkingTools": 1 }]),
        json!([{ "kind": "side_effect", "requireWorkingTools": true }]),
        json!([{ "kind": "command_exit_zero", "command": "   " }]),
        json!([{ "kind": "command_exit_zero", "command": "  npm test  " }]),
        json!([{ "kind": "command_exit_zero", "command": format!("echo {}", "a".repeat(496)) }]),
        json!([{ "kind": "command_exit_zero", "command": "npm test", "timeoutMs": 0 }]),
        json!([{ "kind": "command_exit_zero", "command": "npm test", "timeoutMs": 999 }]),
        json!([{ "kind": "command_exit_zero", "command": "npm test", "timeoutMs": 1000 }]),
        json!([{ "kind": "command_exit_zero", "command": "npm test", "timeoutMs": 600_001 }]),
        json!([{ "kind": "command_exit_zero", "command": "npm test", "timeoutMs": "5" }]),
        json!([{ "kind": "command_exit_zero", "command": "cd x && npm test" }]),
        json!([{ "kind": "command_exit_zero", "command": "cd x" }]),
        json!([{ "kind": "any_of", "scorers": [{ "kind": "non_empty" }] }]),
        json!([{ "kind": "any_of", "scorers": "x" }]),
        json!([{ "kind": "any_of", "scorers": [{ "kind": "non_empty" }, { "kind": "file_exists", "path": "r.md" }] }]),
        json!([{ "kind": "any_of", "scorers": [{ "kind": "non_empty" }, { "kind": "any_of", "scorers": [] }] }]),
        json!([{ "kind": "any_of", "scorers": [{ "kind": "non_empty" }, { "kind": "bad" }] }]),
        json!([{ "kind": "non_empty" }, { "kind": "contains" }]),
    ] {
        ops.push(json!({ "parse": raw }));
    }
    for c in [
        "npm test",
        "pytest -q",
        "python3 -m unittest discover",
        "cargo test --all",
        "npx tsc --noEmit",
        "make check",
        "cd /tmp",
        "export X=1",
        ". ./env.sh",
        "cd /home/me/project && python3 -m unittest discover",
        "npm test && npm run lint",
        "pytest | tee out.txt",
        "python3 -m unittest; echo done",
        "echo $(whoami)",
        "npm test > results.txt",
        "sh -c \"npm test\"",
        "bash -c \"pytest\"",
        "\"sh\" -c id",
        "env sh -c id",
        "timeout 60 sh -c id",
        "/usr/bin/env bash -c id",
        "sh -xc id",
        "sh script.sh",
        "env sh script.sh",
        "env -S \"sh -c id\"",
        "env --split-string \"bash -c id\"",
        "pytest -k sh",
        "pytest -k fish -c pytest.ini",
        "pytest packages/dash -s",
        "npm test -- -t \"bash script handling\"",
        "pytest -k \"sh or bash\"",
        "taskset 1 dash -c id",
        "C:\\bin\\bash.exe -c id",
        "",
        "   ",
    ] {
        ops.push(json!({ "shape": c }));
    }
    for (c, cwd) in [
        ("python3 {W}/Github Rep/proj/t.txt", "{W}"),
        ("cat Github Rep/proj/t.txt", "{W}"),
        ("cat ws/sub dir/t.txt -n", "{W}"),
        ("cat 'Github Rep/proj/t.txt'", "{W}"),
        ("cat {W}/nowhere at all", "{W}"),
        ("cat ws", "{W}"),
    ] {
        ops.push(json!({ "requote": [c, cwd] }));
    }
    for (c, before) in [
        ("npm --prefix ws test", true),
        ("npm --prefix ws test", false),
        ("npm --prefix ../missing test", true),
        ("git -C ws -C nested status", false),
        ("make --directory=proj check", false),
        ("make --directory=../gone check", true),
        ("pnpm -Cgone test", false),
        ("yarn --cwd", false),
        ("npm test -- --prefix gone", false),
    ] {
        ops.push(json!({ "env": { "scorers": cmd(c), "cwd": "{W}", "beforeSpawn": before } }));
    }
    ops.push(json!({ "env": { "scorers": [{ "kind": "any_of", "scorers": [
        { "kind": "command_exit_zero", "command": "npm --prefix gone1 test" },
        { "kind": "command_exit_zero", "command": "npm --prefix gone2 test" }] }], "cwd": "{W}" } }));
    ops.push(
        json!({ "env": { "scorers": [{ "kind": "any_of", "scorers": [
        { "kind": "command_exit_zero", "command": "npm --prefix gone1 test" },
        { "kind": "command_exit_zero", "command": "npm --prefix ws test" }] }], "cwd": "{W}" } }),
    );

    // file_exists
    for (path, ctx) in [
        ("report.md", ws.clone()),
        ("sub dir/t.txt", ws.clone()),
        ("missing.md", ws.clone()),
        ("../outside.txt", ws.clone()),
        ("/etc/passwd", ws.clone()),
        ("/tmp/assistant-x/none", ws.clone()),
        ("pkg.txt", with(json!({ "projectPath": "{W}/proj" }))),
        ("report.md", with(json!({ "projectPath": "{W}/proj" }))),
        ("report.md", with(json!({ "projectPath": "{W}/gone" }))),
        ("report.md", json!({ "userId": ALLOWED })),
    ] {
        ops.push(gate(file(path), ctx));
    }
    // command_exit_zero
    for (c, ctx) in [
        ("true", ws.clone()),
        ("false", ws.clone()),
        ("ls report.md", ws.clone()),
        ("grep -c zzz report.md", ws.clone()),
        ("ls pkg.txt", with(json!({ "projectPath": "{W}/proj" }))),
        ("ls pkg.txt", with(json!({ "cwd": "{W}/proj" }))),
        ("cat {W}/Github Rep/proj/t.txt", ws.clone()),
        ("no-such-binary-xyz", ws.clone()),
        ("./missing.sh", ws.clone()),
        ("true", with(json!({ "canRunCommands": false }))),
        ("sh -c true", ws.clone()),
        ("env bash -c true", ws.clone()),
        ("rm -rf /", ws.clone()),
        ("sudo true", ws.clone()),
        ("true", with(json!({ "userId": ASKED }))),
        ("true", with(json!({ "userId": DENIED }))),
        ("true", with(json!({ "userId": "" }))),
        ("true", json!({ "userId": ALLOWED, "canRunCommands": true })),
        ("true", with(json!({ "workspaceRoot": "{W}/gone" }))),
        (
            "curl -s http://127.0.0.1:9",
            with(json!({ "sessionId": TAINTED })),
        ),
        ("true", with(json!({ "sessionId": TAINTED }))),
        ("curl --version", with(json!({ "sessionId": GROUP }))),
        (
            "curl --version",
            with(json!({ "sessionId": EMAILED, "channel": "email" })),
        ),
        (
            "true",
            with(json!({ "sessionId": EMAILED, "channel": "email" })),
        ),
        ("git -C /nonexistent-scorer-dir status", ws.clone()),
        ("npm test && true", ws.clone()),
    ] {
        ops.push(gate(cmd(c), ctx));
    }
    ops.push(json!({ "gate": { "scorers": [{ "kind": "command_exit_zero", "command": "sleep 5", "timeoutMs": 1000 }], "ctx": ws } }));
    ops.push(json!({ "gate": { "scorers": cmd("sleep 5"), "ctx": ws, "cancelAfterMs": 400 } }));
    ops.push(json!({ "gate": { "scorers": [{ "kind": "file_exists", "path": "missing.md" }, { "kind": "command_exit_zero", "command": "true" }], "ctx": ws, "cancelAfterMs": 0 } }));
    ops.push(json!({ "gate": { "scorers": cmd("true"), "ctx": ws, "deadlineMs": 600 } }));
    ops.push(json!({ "gate": { "scorers": cmd("true"), "ctx": ws, "deadlineMs": 0 } }));
    // Live taint: the same session passes, then the child's own turn reads
    // credentials and the next gate's egress asks (both sides start clean:
    // the other side's run already wrote the label through).
    let live = with(json!({ "sessionId": LIVE }));
    ops.push(
        json!({ "sql": format!("UPDATE sessions SET flow_label = NULL WHERE id = '{LIVE}'") }),
    );
    ops.push(gate(cmd("curl --version"), live.clone()));
    ops.push(
        json!({ "observe": { "sessionId": LIVE, "toolId": "filesystem", "action": "read_file",
                                  "args": { "path": "{W}/ws/.env" } } }),
    );
    ops.push(gate(cmd("curl --version"), live.clone()));
    ops.push(gate(cmd("true"), live));
    ops.push(gate(
        json!([{ "kind": "any_of", "scorers": [
            { "kind": "command_exit_zero", "command": "false" },
            { "kind": "file_exists", "path": "report.md" }] }]),
        ws.clone(),
    ));
    ops.push(gate(
        json!([{ "kind": "any_of", "scorers": [
            { "kind": "command_exit_zero", "command": "sh -c true" },
            { "kind": "command_exit_zero", "command": "false" }] }]),
        ws,
    ));
    ops
}

/// `{W}` → the world, in the op text.
fn bind(ops: &[Value], world: &Path) -> Vec<Value> {
    let w = world.to_str().unwrap();
    let text = Value::Array(ops.to_vec())
        .to_string()
        .replace("{W}", &w.replace('\\', "\\\\"));
    serde_json::from_str::<Vec<Value>>(&text).unwrap()
}

/// The world → `{W}` (its parent → `{P}`), and the gate budget left (a clock reading) → `N`.
fn unbind(answers: Vec<Value>, world: &Path) -> Vec<Value> {
    let text = Value::Array(answers)
        .to_string()
        .replace(world.to_str().unwrap(), "{W}")
        .replace(world.parent().unwrap().to_str().unwrap(), "{P}");
    let re = regress::Regex::new(r"had \d+ms of its budget").unwrap();
    let mut out = String::new();
    let mut last = 0;
    for m in re.find_iter(&text) {
        out.push_str(&text[last..m.start()]);
        out.push_str("had Nms of its budget");
        last = m.end();
    }
    out.push_str(&text[last..]);
    serde_json::from_str(&out).unwrap()
}

fn node(url: &str, ops: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ops.json");
    std::fs::write(&file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/scorer-host-peer.ts"))
        .arg(&file)
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url);
    // Both sides create the personal build caches under the same home, and
    // their commands speak the same locale.
    for name in [
        "HOME",
        "XDG_CACHE_HOME",
        "PLAYWRIGHT_BROWSERS_PATH",
        "LANG",
        "LC_ALL",
        "LC_MESSAGES",
        "LANGUAGE",
    ] {
        if let Some(v) = std::env::var_os(name) {
            cmd.env(name, v);
        }
    }
    let out = cmd
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "scorer host peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn settings() -> ScorerSettings {
    ScorerSettings {
        shell: ShellConfig {
            workspace: WorkspaceConfig {
                root_path: String::new(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
            sandbox_mode: SandboxMode::Off,
            ssh_agent: false,
            cli_runtimes: Vec::new(),
        },
        flow_guard: true,
    }
}

fn s(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

async fn gate_answer(db: &PgPool, g: &Value) -> Value {
    let c = &g["ctx"];
    let user = s(&c["userId"]).unwrap_or_default();
    let session = s(&c["sessionId"]).unwrap_or_default();
    let scope = ScorerScope {
        caller: Caller {
            agent_id: format!(
                "scorer-{}",
                if session.is_empty() { "gate" } else { &session }
            ),
            user_id: user.clone(),
            session_id: session.clone(),
            role: "general".into(),
            attended: Some(false),
            trigger: "user".into(),
            ..Caller::default()
        },
        ctx: ToolContext {
            user_id: user,
            session_id: session,
            role: "general".into(),
            project_path: s(&c["projectPath"]),
            ..ToolContext::default()
        },
        workspace_root: s(&c["workspaceRoot"]),
        can_run_commands: c["canRunCommands"] == json!(true),
        host_services: false,
        cwd: s(&c["cwd"]),
        tree_root: None,
        email: c["channel"] == json!("email"),
    };
    let abort = Arc::new(AtomicBool::new(false));
    match g["cancelAfterMs"].as_u64() {
        Some(0) => abort.store(true, Ordering::SeqCst),
        Some(ms) => {
            let a = Arc::clone(&abort);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(ms));
                a.store(true, Ordering::SeqCst);
            });
        }
        None => {}
    }
    let host = ToolScorerHost::new(db.clone(), Rules::defaults(), settings(), scope, abort);
    let scorers: Vec<Scorer> = serde_json::from_value(g["scorers"].clone()).unwrap();
    let outcome = run_scorers(
        &scorers,
        Scorable {
            output: Some("done"),
            notes: Some(""),
            receipt: None,
        },
        ScorerContext {
            files_touched: None,
            deadline: g["deadlineMs"]
                .as_u64()
                .map(|ms| Instant::now() + Duration::from_millis(ms)),
            host: Some(&host),
        },
    )
    .await;
    serde_json::to_value(outcome).unwrap()
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let mut answers = Vec::new();
    for op in ops {
        answers.push(if op.get("parseAbsent").is_some() {
            parsed(parse_scorers(None))
        } else if let Some(raw) = op.get("parse") {
            parsed(parse_scorers(Some(raw)))
        } else if let Some(c) = op["shape"].as_str() {
            json!(command_scorer_shape_error(c))
        } else if let Some(r) = op["requote"].as_array() {
            json!(requote_split_path(
                r[0].as_str().unwrap(),
                r[1].as_str().unwrap()
            ))
        } else if let Some(e) = op.get("env") {
            let scorers: Vec<Scorer> = serde_json::from_value(e["scorers"].clone()).unwrap();
            let check = EnvironmentCheck {
                before_spawn: e["beforeSpawn"] == json!(true),
                sandbox_mode: SandboxMode::Off,
                deadline: Instant::now() + Duration::from_secs(10),
                abort: None,
            };
            json!(scorer_environment_error(&scorers, e["cwd"].as_str().unwrap(), &check).await)
        } else if let Some(sql) = op["sql"].as_str() {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
                .execute(db)
                .await
                .unwrap();
            Value::Null
        } else if let Some(o) = op.get("observe") {
            octipus_tools::flow_guard::observe(
                db,
                o["sessionId"].as_str().unwrap(),
                o["toolId"].as_str().unwrap(),
                o["action"].as_str().unwrap(),
                o["args"].as_object(),
            )
            .await;
            Value::Null
        } else {
            gate_answer(db, &op["gate"]).await
        });
    }
    answers
}

fn parsed(r: Result<Vec<Scorer>, String>) -> Value {
    match r {
        Ok(s) => json!({ "scorers": s }),
        Err(e) => json!({ "error": e }),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    sqlx::raw_sql(SEED).execute(&pool).await.unwrap();
    let (_parent, world) = world();
    let ops = bind(&ops(), &world);
    let ours = unbind(rust(&pool, &ops).await, &world);
    assert_eq!(ours.len(), ops.len());
    let have_node = common::node_reference()
        .join("node_modules/.bin/tsx")
        .exists();
    let recording = std::env::var_os("RECORD_SCORER_HOST_FIXTURE").is_some();
    if !recording {
        // The recorded answers hold once src/ is gone.
        let recorded: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(fixture()).unwrap()).unwrap();
        assert_eq!(
            ours, recorded,
            "Rust differs from the recorded Node answers"
        );
    }
    let expected: Vec<Value> = if have_node {
        let theirs = unbind(node(&url, &ops), &world);
        if recording {
            std::fs::write(
                fixture(),
                serde_json::to_string_pretty(&theirs).unwrap() + "\n",
            )
            .unwrap();
        }
        theirs
    } else {
        serde_json::from_str(&std::fs::read_to_string(fixture()).unwrap()).unwrap()
    };
    let generic = unbind(ops.clone(), &world);
    for (i, (a, b)) in ours.iter().zip(&expected).enumerate() {
        assert_eq!(a, b, "op {i} differs from Node: {}", generic[i]);
    }
    assert_eq!(ours.len(), expected.len());
    pool.close().await;
}
