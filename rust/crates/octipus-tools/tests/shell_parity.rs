//! Shell policy parity: every input Node's own shell suites
//! (src/tools/shell/*.test.ts) hand to the content policy, the segmenter,
//! the owned-temp proof and the exit-code interpreter is answered by Node
//! (tests/shell-peer.ts) and by this crate; the answers must be equal.
//!
//! The corpus is recorded by running those suites with
//! tests/shell-corpus-setup.ts (`RECORD_SHELL_FIXTURE=1`), so it grows with
//! Node's tests. `fixtures/shell.jsonl` holds one `{ op, answer }` per line;
//! the fixture test keeps the check alive once src/ is gone, the live test
//! needs the repository's `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use octipus_models::js::number;
use octipus_tools::ToolError;
use octipus_tools::shell::{
    self, SandboxOptions, command_policy_violation, effective_shell_timeout, interpret_exit,
    match_destructive_command, match_elevated_command, owned_temp::without_owned_temp_cleanup,
    permission_action, prepare_background, prepare_command, resolve_allow_network,
    shell_command_segments, tokenize_safe, with_host_services,
};
use serde_json::{Map, Value, json};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/shell.jsonl")
}

fn have_node() -> bool {
    node_reference().join("node_modules/.bin/tsx").exists()
}

/// The pre-spawn refusal; a prepared command meets Node's cwd refusal next.
fn refusal(prepared: Result<shell::Prepared, ToolError>) -> Value {
    match prepared {
        Ok(_) => {
            json!({ "notExecuted": "Working directory is outside approved workspace directories" })
        }
        Err(ToolError::NotExecuted(m)) => json!({ "notExecuted": m }),
        Err(ToolError::Failed(m)) => json!({ "error": m }),
    }
}

fn strings(v: &Value) -> Option<Vec<String>> {
    v.as_array().map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

fn options(v: &Value) -> SandboxOptions {
    SandboxOptions {
        unsafe_shell: v["unsafe"] == json!(true),
        allow_network: v["allowNetwork"].as_bool(),
        allow_host_usb: v["allowHostUsb"].as_bool(),
        extra_read_write: strings(&v["extraReadWrite"]),
        extra_read_only: strings(&v["extraReadOnly"]),
        env: v["env"].as_object().map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect::<BTreeMap<_, _>>()
        }),
    }
}

fn options_json(o: &SandboxOptions) -> Value {
    let mut m = Map::new();
    if let Some(v) = o.allow_network {
        m.insert("allowNetwork".into(), json!(v));
    }
    if let Some(v) = o.allow_host_usb {
        m.insert("allowHostUsb".into(), json!(v));
    }
    if let Some(v) = &o.extra_read_write {
        m.insert("extraReadWrite".into(), json!(v));
    }
    if let Some(v) = &o.extra_read_only {
        m.insert("extraReadOnly".into(), json!(v));
    }
    if let Some(v) = &o.env {
        m.insert("env".into(), json!(v));
    }
    Value::Object(m)
}

fn rust(op: &Value) -> Value {
    if let Some(c) = op["command"].as_str() {
        return json!({
            "tokenize": tokenize_safe(c),
            "segments": shell_command_segments(c, None),
            "violation": command_policy_violation(c),
            "elevated": match_elevated_command(c),
            "destructive": match_destructive_command(c),
            "action": permission_action(c),
            "exec": refusal(prepare_command(c, "/", false)),
            "background": refusal(prepare_background(c, "/", false)),
        });
    }
    if let Some(s) = op["source"].as_str() {
        return json!(without_owned_temp_cleanup(s));
    }
    if let Some(e) = op["exit"].as_array() {
        let code = e[1].as_i64().unwrap();
        return interpret_exit(
            e[0].as_str().unwrap(),
            code,
            e.get(2).and_then(Value::as_str).unwrap_or_default(),
        )
        .to_json();
    }
    if let Some(t) = op["timeout"].as_array() {
        let requested = t.first().filter(|v| !v.is_null());
        return number(effective_shell_timeout(
            requested,
            t.get(1).and_then(Value::as_object),
        ));
    }
    if op.get("network").is_some() {
        return json!(resolve_allow_network(&options(&op["network"])));
    }
    if let Some(h) = op["hostServices"].as_array() {
        let out = with_host_services(h[0].as_object(), options(&h[1])).unwrap();
        return options_json(&out);
    }
    panic!("unknown op {op}");
}

/// Ops beyond the recorded corpus: the timeout floor, the network grant and
/// host services (src/tools/shell/timeout-floor.test.ts,
/// sandbox-network.test.ts) call index.ts / local-operations.ts exports the
/// recorder does not wrap.
fn fixed_ops() -> Vec<Value> {
    let p = json!({ "pipelineId": "p" });
    let mut ops = vec![
        json!({ "timeout": [null, null] }),
        json!({ "timeout": [5000, {}] }),
        json!({ "timeout": [60000, p] }),
        json!({ "timeout": [null, p] }),
        json!({ "timeout": [3_600_000, p] }),
        json!({ "timeout": [-5, null] }),
        json!({ "timeout": [0, p] }),
        json!({ "timeout": ["60000", null] }),
        json!({ "timeout": [1.5, { "pipelineId": 7 }] }),
    ];
    for network in [
        json!({}),
        json!({ "allowNetwork": true }),
        json!({ "unsafe": true }),
        json!({ "unsafe": true, "allowNetwork": true }),
        json!({ "unsafe": false, "allowNetwork": true }),
        json!({ "unsafe": true, "allowNetwork": false }),
    ] {
        ops.push(json!({ "network": network }));
    }
    for (metadata, options) in [
        (
            json!({ "pipelineId": "p" }),
            json!({ "allowNetwork": false }),
        ),
        (json!({}), json!({})),
        (
            json!({ "hostServices": true }),
            json!({ "allowNetwork": false, "extraReadWrite": ["/home/tool"] }),
        ),
        (
            json!({ "hostServices": "yes" }),
            json!({ "env": { "PLAYWRIGHT_BROWSERS_PATH": "/opt/pw" } }),
        ),
        (
            json!({ "hostServices": true }),
            json!({ "extraReadOnly": ["/ro"], "env": { "A": "1" } }),
        ),
    ] {
        ops.push(json!({ "hostServices": [metadata, options] }));
    }
    // Node's suites leave some listed names unexercised (`killall`): every
    // elevated, blocked and destructive name in each position the policy
    // distinguishes, plus a few JavaScript-whitespace edges.
    let names = shell::policy::ELEVATED_COMMANDS
        .iter()
        .chain(shell::policy::BLOCKED_COMMANDS)
        .map(|n| n.trim())
        .chain([
            "rm -rf",
            "shred",
            "truncate -s0",
            "dd of=/x",
            "rsync --delete a b",
            "git reset --hard",
        ]);
    for name in names {
        for template in [
            "{} x",
            "timeout 5 {} x",
            "env A=1 nice -n -5 {} x",
            "echo {}",
            "/usr/bin/{} -h",
            "{}.sh",
            "{}-stale.sh run",
            "sh -c '{} x'",
            "find . -exec {} {{}} ;",
            "true && '{}' y",
            "npm run {}",
        ] {
            ops.push(json!({ "command": template.replace("{}", name).replace("{{}}", "{}") }));
        }
    }
    for command in [
        "sudo\u{a0}id",
        "ls\u{feff}; rm -rf /",
        "echo\u{2028}halt",
        "cat <<'E'\nrm -rf /\nE\n",
    ] {
        ops.push(json!({ "command": command }));
    }
    // Deep but valid inline source before an owned-temp cleanup: Node
    // proves it (serde_json's 128-level default once made Rust refuse).
    let cleanup = "const fs=require('node:fs');const d=fs.mkdtempSync('/tmp/p-');try{}finally{fs.rmSync(d,{recursive:true,force:true})}";
    for prefix in [
        format!("const x={};", vec!["1"; 200].join("+")),
        format!("const x={};", vec!["1"; 2_000].join("+")),
        format!("const x={}1{};", "(".repeat(200), ")".repeat(200)),
    ] {
        ops.push(json!({ "source": format!("{prefix}{cleanup}") }));
    }
    let sum = vec!["1"; 200].join("+");
    ops.push(json!({ "command": format!("node -e \"const x={sum};{cleanup}\"") }));
    ops
}

/// Host-services answers read this host's browser cache, so they are only
/// compared live, never against the committed fixture.
fn host_dependent(op: &Value) -> bool {
    op.get("hostServices").is_some()
}

/// Runs Node's shell suites with the recorder and turns the inputs into
/// ops, first-seen order.
fn record_corpus() -> Vec<Value> {
    let root = node_reference();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("corpus.jsonl");
    // Exit status ignored: suites that need bubblewrap fail on hosts
    // without it, after recording what they reached.
    let _ = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/shell-corpus.vitest.config.ts",
        ])
        .current_dir(&root)
        .env("SHELL_CORPUS_OUT", &out)
        .output()
        .unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let mut ops = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |op: Value, ops: &mut Vec<Value>| {
        if seen.insert(op.to_string()) {
            ops.push(op);
        }
    };
    for line in text.lines() {
        let entry: Value = serde_json::from_str(line).unwrap();
        let args = entry["args"].as_array().unwrap();
        match entry["fn"].as_str().unwrap() {
            "withoutOwnedTempCleanup" => push(json!({ "source": args[0] }), &mut ops),
            "interpretExit" => {
                push(json!({ "exit": args }), &mut ops);
                push(json!({ "command": args[0] }), &mut ops);
            }
            _ => {
                if args[0].is_string() {
                    push(json!({ "command": args[0] }), &mut ops);
                }
            }
        }
    }
    for op in fixed_ops() {
        push(op, &mut ops);
    }
    ops
}

fn node(ops: &[Value]) -> Vec<Value> {
    let root = node_reference();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ops.json");
    std::fs::write(&file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/shell-peer.ts"))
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
        .env("LOG_LEVEL", "fatal");
    // The browser cache is read by both sides: Node sees this process's view.
    for name in ["HOME", "XDG_CACHE_HOME", "PLAYWRIGHT_BROWSERS_PATH"] {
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
        "shell peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<(Value, Value)> {
    std::fs::read_to_string(fixture())
        .expect("fixtures/shell.jsonl (record with RECORD_SHELL_FIXTURE=1)")
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (v["op"].clone(), v["answer"].clone())
        })
        .collect()
}

/// Node (live) and Rust give equal answers for the whole corpus, and Node
/// still answers as recorded.
#[test]
fn rust_matches_node() {
    if !have_node() {
        eprintln!("skipped: node_modules not installed; the fixture test still runs");
        return;
    }
    let record = std::env::var_os("RECORD_SHELL_FIXTURE").is_some();
    let ops: Vec<Value> = if record {
        record_corpus()
    } else {
        recorded()
            .into_iter()
            .map(|(op, _)| op)
            .chain(fixed_ops())
            .collect()
    };
    let ops: Vec<Value> = {
        let mut seen = std::collections::HashSet::new();
        ops.into_iter()
            .filter(|o| seen.insert(o.to_string()))
            .collect()
    };
    let from_node = node(&ops);
    assert_eq!(from_node.len(), ops.len());
    let mut differing = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let mine = rust(op);
        if mine != from_node[i] {
            differing.push(format!("{op}\n  node: {}\n  rust: {mine}", from_node[i]));
        }
    }
    assert!(
        differing.is_empty(),
        "{} ops differ:\n{}",
        differing.len(),
        differing.join("\n")
    );
    if record {
        let mut text = String::new();
        for (op, answer) in ops
            .iter()
            .zip(&from_node)
            .filter(|(op, _)| !host_dependent(op))
        {
            text.push_str(&json!({ "op": op, "answer": answer }).to_string());
            text.push('\n');
        }
        std::fs::write(fixture(), text).unwrap();
    }
    let recorded = recorded();
    let live: Vec<(Value, Value)> = ops
        .iter()
        .cloned()
        .zip(from_node)
        .filter(|(op, _)| !host_dependent(op))
        .collect();
    assert_eq!(live, recorded, "Node moved away from the recorded fixture");
}

/// The crate alone against the recorded fixture (survives phase 6), and
/// the fixture still covers every recorded function.
#[test]
fn rust_matches_recorded_fixture() {
    let recorded = recorded();
    let count = |key: &str| {
        recorded
            .iter()
            .filter(|(op, _)| op.get(key).is_some())
            .count()
    };
    assert!(count("command") >= 400, "commands: {}", count("command"));
    assert!(
        count("source") >= 10,
        "owned-temp sources: {}",
        count("source")
    );
    assert!(count("exit") >= 20, "exit codes: {}", count("exit"));
    assert!(count("timeout") >= 5 && count("network") >= 6);
    for (op, answer) in &recorded {
        assert_eq!(
            &rust(op),
            answer,
            "differs from Node's recorded answer: {op}"
        );
    }
}
