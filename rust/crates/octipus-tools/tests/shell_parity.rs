//! Shell policy: `fixtures/shell.jsonl` holds one `{ op, answer }` per line,
//! the inputs the old TypeScript backend's shell suites handed to the content
//! policy, the segmenter, the owned-temp proof and the exit-code interpreter,
//! with its answers. This crate must give the same ones.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use octipus_models::js::number;
use octipus_tools::ToolError;
use octipus_tools::shell::{
    self, SandboxOptions, browser_runtime_mounts, command_policy_violation,
    effective_shell_timeout, interpret_exit, match_destructive_command, match_elevated_command,
    owned_temp::without_owned_temp_cleanup, permission_action, prepare_background, prepare_command,
    resolve_allow_network, shell_command_segments, tokenize_safe, with_host_services,
};
use serde_json::{Map, Value, json};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/shell.jsonl")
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

fn recorded() -> Vec<(Value, Value)> {
    std::fs::read_to_string(fixture())
        .unwrap()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (v["op"].clone(), v["answer"].clone())
        })
        .collect()
}

/// The crate against the recorded fixture, which covers every function.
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

/// Host services: every option but this host's own browser runtimes, which
/// `shell_boundaries.rs` checks.
#[test]
fn host_services_match_the_recorded_answers() {
    let recorded: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(fixture().with_file_name("shell-host-services.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(recorded.len(), 5);
    let mounts = browser_runtime_mounts().unwrap();
    let default_path =
        rust(&json!({ "hostServices": [{}, {}] }))["env"]["PLAYWRIGHT_BROWSERS_PATH"].clone();
    for entry in &recorded {
        let mut got = rust(&entry["op"]);
        got["extraReadOnly"]
            .as_array_mut()
            .unwrap()
            .retain(|m| !mounts.iter().any(|x| m == x));
        let path = &mut got["env"]["PLAYWRIGHT_BROWSERS_PATH"];
        if *path == default_path {
            *path = json!("<browsers>");
        }
        assert_eq!(got, entry["answer"], "{}", entry["op"]);
    }
}
