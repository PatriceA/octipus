//! CLI agent worker parity: each scenario's launch is built, run against the
//! fake vendor CLI (`tests/fake-cli.sh`, installed as `claude`, `codex` and
//! `agy`) and its stream parsed, once through Node (`tests/cli-agent-peer.ts`:
//! Node's own `CLIArgumentBuilder` and `CLIOutputParser`) and once through
//! [`octipus_tools::cli_agent`]. The traces must be equal: argv, stdin,
//! environment, the MCP bridge config and runtime files the launch wrote, the
//! fake CLI's view (argv, cwd, env, stdin incl. permission answers), every
//! emission and callback in order, side-effect counters and the outcome.
//!
//! Paths are normalised (`<ROOT>`, `<NODE>`, `<ENTRY>`, Antigravity's random
//! home and state id). `fixtures/cli-agent.json` is Node's normalised trace,
//! recorded with `RECORD_CLI_AGENT_FIXTURE=1`, so the check outlives src/.
//! The live comparison needs the repository's `node_modules` and a built
//! `mcp-server/dist`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use octipus_tools::cli_agent::{
    BuildEnv, BuildRequest, CliConnection, CliOutputParser, CliSettings, McpLaunch, PermissionFn,
    Resume, RunResult, RunSpec, build, run_cli,
};
use regex::Regex;
use serde_json::{Value, json};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-agent.json")
}

fn lines(v: &[&str]) -> Value {
    json!(v)
}

const INIT_OK: &str = r#"{"event":"init","conversation_id":"conv-1","init":{"agent":"octipus-managed","cwd":"__CWD__"}}"#;

fn scenarios() -> Vec<Value> {
    let bridge = json!({ "url": "http://127.0.0.1:4555", "key": "cap-key", "planMode": false,
        "maxIterations": 7, "conversationId": "conv-a" });
    vec![
        json!({ "name": "claude-basic", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "fix the bug", "systemMessages": ["sys A", "sys B"],
            "settings": { "permissionMode": "full", "model": "opus", "maxBudgetUsd": 1.5, "allowedTools": ["Read", "Grep"],
                "extraArgs": ["--disallowedTools", "WebFetch,Task", "--foo", "--disallowed-tools=Glob"], "effort": "high" },
            "script": lines(&[
                r#"{"type":"system","subtype":"init","session_id":"s-1","model":"claude-x"}"#,
                r#"{"type":"assistant","message":{"id":"m1","model":"claude-x","content":[{"type":"text","text":"Writing now."},{"type":"tool_use","id":"t1","name":"Write","input":{"file_path":"src/a.txt","content":"one\ntwo"}}],"usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":3}}}"#,
                r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Writing now."},{"type":"tool_use","id":"t1","name":"Write","input":{}}],"usage":{"input_tokens":10,"cache_read_input_tokens":5,"output_tokens":7}}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"ok"},{"type":"image"}]}]}}"#,
                r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"tool_use","id":"t2","name":"MultiEdit","input":{"file_path":"/abs/b.rs","edits":[{"old_string":"a","new_string":"b"},{"old_string":"c","new_string":"d"}]}},{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"sed -i 's/x/y/' ../c.txt"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"done"},{"type":"tool_result","tool_use_id":"t9","content":"orphan","is_error":true}]}}"#,
                r#"{"type":"result","subtype":"success","result":"All fixed.","session_id":"s-1","num_turns":2,"duration_ms":1234,"total_cost_usd":0.25,"usage":{"input_tokens":20,"output_tokens":9,"cache_read_input_tokens":5,"cache_creation_input_tokens":4},"modelUsage":{"claude-x":{"contextWindow":200000}}}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "claude-bridge", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "use the tools", "systemMessages": ["stable part"], "agentId": "agent-7",
            "settings": { "extraArgs": ["--effort", "low"] },
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-key", "planMode": false, "maxIterations": 7,
                "conversationId": "conv-a", "images": [{ "path": "/w/p.png", "mimeType": "image/png", "data": "aGk=" }] },
            "resume": { "id": "sess-1", "isFirstRun": true },
            "bridged": ["mcp__octipus__notes"],
            "permission": { "type": "control_response", "response": { "subtype": "success", "request_id": "r1", "response": { "behavior": "allow" } } },
            "script": lines(&[
                "@read",
                r#"{"type":"system","subtype":"init","session_id":"sess-1"}"#,
                r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"}}}"#,
                "@read",
                r#"{"type":"assistant","message":{"id":"b1","content":[{"type":"text","text":"Starting."},{"type":"tool_use","id":"bg","name":"Bash","input":{"command":"sleep 100","run_in_background":true,"description":"long job"}},{"type":"tool_use","id":"n1","name":"mcp__octipus__notes","input":{}}]}}"#,
                r#"{"type":"system","subtype":"task_started","task_id":"k1","tool_use_id":"bg"}"#,
                r#"{"type":"assistant","message":{"id":"b2","content":[{"type":"tool_use","id":"ag","name":"Agent","input":{"run_in_background":true,"description":"helper"}}]}}"#,
                r#"{"type":"system","subtype":"task_notification","task_id":"k1"}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"n1","content":"saved"}]}}"#,
                r#"{"type":"result","subtype":"success","result":"Done.","num_turns":2}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "claude-resume-failure", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "next turn", "systemMessages": ["stable", "head\n\nCURRENT DATE/TIME: 2026-11-29"],
            "settings": { "permissionMode": "plan", "mcpConfigPath": "/etc/mcp.json" },
            "resume": { "id": "sess-2", "isFirstRun": false },
            "script": lines(&[
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hmm"}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hmm"}]}}"#,
                r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":"stopped at API_KEY=sk-abcdefghijklmnop","errors":["curl --token abc", 7],"num_turns":3}"#,
                "@stderr boom",
                "@exit 1",
            ]) }),
        json!({ "name": "claude-space-permission-error", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "space work", "systemMessages": [], "agentId": "agent-8",
            "settings": { "allowedTools": ["Bash"], "permissionMode": "full" },
            "connection": { "url": "http://127.0.0.1:4555", "key": "k", "space": true, "planMode": false },
            "permissionError": "approval service down",
            "script": lines(&[
                "@read",
                r#"{"type":"system","subtype":"init","session_id":"s"}"#,
                r#"{"type":"control_request","request_id":"r2","request":{"subtype":"can_use_tool","tool_name":"Write","input":{}}}"#,
                "@hang",
            ]) }),
        json!({ "name": "claude-non-json", "adapter": "Claude Code", "displayName": "Claude Code (z.ai GLM)",
            "prompt": "x", "systemMessages": [], "settings": {},
            // `null` resets Node's count before it throws, so the sixth line warns.
            "script": lines(&["banner 1", "banner 2", "null", "", "banner 3", "{oops", "banner 5", "banner 6", "banner 7", "42", "banner 8", "@raw trailing words", "@exit 0"]) }),
        json!({ "name": "claude-exit-code", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "x", "systemMessages": [], "settings": {},
            "script": lines(&[
                "@stderr WARNING: --dangerously-bypass-hook-trust is enabled. Enabled hooks may run without review for this invocation.",
                "@stderr fatal: not logged in", "@exit 3"]) }),
        json!({ "name": "codex-basic", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "short task", "systemMessages": [],
            "settings": { "model": "gpt-5", "effort": "high", "permissionMode": "safe", "extraArgs": ["--strict-config"] },
            "script": lines(&[
                r#"{"type":"thread.started","thread_id":"th-1"}"#,
                r#"{"type":"turn.started"}"#,
                r#"{"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"Plan: write file."}}"#,
                r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"bash -lc 'cat > out.txt'"}}"#,
                r#"{"type":"item.completed","item":{"id":"i1","type":"command_execution","command":"bash -lc 'cat > out.txt'","aggregated_output":"","exit_code":0}}"#,
                r#"{"type":"item.completed","item":{"id":"i2","type":"command_execution","command":"/bin/zsh -lc 'rg foo src'","aggregated_output":"no match","exit_code":1}}"#,
                r#"{"type":"item.completed","item":{"id":"i3","type":"file_change","changes":[{"path":"a.rs","kind":"add"},{"path":"/x/b.rs","kind":"update"},{"kind":"delete"}],"status":"completed"}}"#,
                r#"{"type":"item.started","item":{"id":"i4","type":"mcp_tool_call","server":"octipus_run","tool":"notes__read","arguments":{"id":1}}}"#,
                r#"{"type":"item.completed","item":{"id":"i4","type":"mcp_tool_call","server":"octipus_run","tool":"notes__read","status":"failed"}}"#,
                r#"{"type":"item.completed","item":{"id":"i5","type":"web_search","query":"rust regress crate"}}"#,
                r#"{"type":"item.completed","item":{"id":"i6","type":"reasoning","text":"thinking..."}}"#,
                r#"{"type":"item.completed","item":{"id":"i7","type":"agent_message","text":"Finished."}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":12}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":5,"cached_input_tokens":9,"output_tokens":1}}"#,
                r#"{"type":"error","message":"WARNING: --dangerously-bypass-hook-trust is enabled. Enabled hooks may run without review for this invocation."}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "codex-bridge-resume", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "line one\nline two", "systemMessages": [],
            "systemPrompt": "You are helpful.\n\nCURRENT DATE/TIME: today",
            "settings": { "model": "o4" },
            "connection": { "url": "http://127.0.0.1:4555", "key": "k", "planMode": false, "conversationId": "conv-b",
                "codexMcpServers": [{ "name": "github" }, { "name": "my \"odd\" one" }],
                "writableRuntimePaths": ["/rt/a", "/rt/b"], "images": [{ "path": "/w/i.png", "mimeType": "image/png", "data": "eA==" }] },
            "resume": { "id": "th-9", "isFirstRun": false },
            "script": lines(&[
                r#"{"type":"turn.started"}"#,
                r#"{"type":"item.completed","item":{"id":"e1","type":"error","message":"model unavailable"}}"#,
                r#"{"type":"turn.failed","error":{"message":"turn crashed"}}"#,
                "@exit 1",
            ]) }),
        json!({ "name": "codex-unscoped-refusal", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false }, "script": [] }),
        json!({ "name": "codex-bad-permission", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "x", "systemMessages": [], "settings": { "permissionMode": "bypassPermissions" }, "script": [] }),
        json!({ "name": "codex-bad-extra-args", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "x", "systemMessages": [], "settings": { "extraArgs": ["--sandbox", "danger-full-access"] },
            "connection": { "url": "u", "key": "k", "planMode": false, "codexMcpServers": [] }, "script": [] }),
        json!({ "name": "codex-timeout", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "wait", "systemMessages": [], "settings": {}, "timeoutMs": 400,
            "script": lines(&[r#"{"type":"turn.started"}"#, "@hang"]) }),
        json!({ "name": "agy-ok", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "do it", "systemMessages": [], "systemPrompt": "Be careful.",
            "settings": { "effort": "low", "model": "gemini-3", "extraArgs": ["--disable-slash-commands"], "inheritApiKeys": true },
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap", "planMode": false, "workingDirectory": "<WORK>" },
            "octipusToolsOnly": true,
            "script": lines(&[
                INIT_OK,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_index":0,"step_type":"agent_response","state":"RUNNING","text_delta":"Look"}}"#,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_index":0,"step_type":"agent_response","state":"RUNNING","text_delta":"ing."}}"#,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_index":0,"step_type":"agent_response","state":"DONE","usage":{"input_tokens":50,"output_tokens":5,"cache_read_tokens":80}}}"#,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_index":1,"step_type":"tool","tool_name":"call_mcp_tool","state":"RUNNING","tool_info":{"parameters":{"ServerName":"octipus","ToolName":"notes__read","Arguments":{"id":2}}}}}"#,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_index":1,"step_type":"tool","tool_name":"call_mcp_tool","state":"DONE","tool_info":{"parameters":{"ServerName":"octipus","ToolName":"notes__read"},"output":{"ok":true,"n":[1,2]}}}}"#,
                r#"{"event":"result","result":{"status":"SUCCESS","conversation_id":"conv-1","num_turns":1,"response":"Done it.","usage":{"input_tokens":70,"output_tokens":9,"cache_read_tokens":20}}}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "agy-isolation-breach", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": ["instr"], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "workingDirectory": "<WORK>" },
            "octipusToolsOnly": true,
            "script": lines(&[INIT_OK,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_type":"agent_response"}}"#,
                r#"{"event":"step_update","step_update":{"conversation_id":"conv-1","step_index":0,"step_type":"tool","tool_name":"run_command","state":"RUNNING"}}"#,
                "@hang"]) }),
        json!({ "name": "agy-resume-wrong-conversation", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "workingDirectory": "<WORK>" },
            "resume": { "id": "conv-9", "isFirstRun": false }, "expectedConversation": "conv-9",
            "octipusToolsOnly": true, "script": lines(&[INIT_OK, "@hang"]) }),
        json!({ "name": "agy-startup-failure", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "workingDirectory": "<WORK>" },
            "octipusToolsOnly": true,
            "script": lines(&[r#"{"event":"result","result":{"status":"AUTH_FAILED","error":"login with --api-key=sk-abcdefghijklmnop"}}"#, "@hang"]) }),
        json!({ "name": "agy-wrong-agent", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "workingDirectory": "<WORK>" },
            "octipusToolsOnly": true,
            "script": lines(&[r#"{"event":"init","conversation_id":"conv-1","init":{"agent":"default","cwd":"__CWD__"}}"#, "@hang"]) }),
        json!({ "name": "agy-no-terminal", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "workingDirectory": "<WORK>" },
            "octipusToolsOnly": true, "script": lines(&[INIT_OK, "@exit 0"]) }),
        json!({ "name": "agy-space-refusal", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "space": true }, "script": [] }),
        json!({ "name": "agy-without-bridge", "adapter": "Antigravity", "displayName": "Antigravity",
            "prompt": "x", "systemMessages": [], "settings": {}, "script": [] }),
        json!({ "name": "claude-personal-plan", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "plan", "systemMessages": ["s"], "agentId": "agent-9",
            "settings": { "permissionMode": "full", "extraArgs": ["--no-chrome"] },
            "connection": bridge.as_object().unwrap().clone().into_iter()
                .chain([("personal".to_owned(), json!(true)), ("planMode".to_owned(), json!(true))]).collect::<serde_json::Map<_, _>>(),
            "script": lines(&["@read", r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#, "@exit 0"]) }),
    ]
}

/// The fake CLI installed under each vendor binary name.
fn fake_bin(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-cli.sh");
    for name in ["claude", "codex", "agy"] {
        std::os::unix::fs::symlink(&script, bin.join(name)).unwrap();
    }
    bin
}

fn snapshot(base: &Path, dir: &Path, root: &str, out: &mut Vec<Value>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
    names.sort();
    for name in names {
        let full = dir.join(&name);
        let meta = fs::symlink_metadata(&full).unwrap();
        let path = full
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if meta.file_type().is_symlink() {
            out.push(json!({ "path": path, "link": fs::read_link(&full).unwrap(), "root": root }));
            continue;
        }
        let mode = format!("{:o}", meta.mode() & 0o777);
        if meta.is_dir() {
            out.push(json!({ "path": path, "mode": mode, "dir": true, "root": root }));
            snapshot(base, &full, root, out);
        } else {
            out.push(json!({ "path": path, "mode": mode, "content": fs::read_to_string(&full).unwrap(), "root": root }));
        }
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|_| "<missing>".into())
}

async fn rust_scenario(root: &Path, bin: &Path, s: &Value) -> Value {
    let name = s["name"].as_str().unwrap();
    let dir = root.join(name);
    // One TMPDIR for every scenario, as in a real server (see the peer).
    let tmp = root.join("tmp");
    let [home, work, out] = ["home", "work", "out"].map(|d| dir.join(d));
    for d in [&tmp, &home, &work, &out] {
        fs::create_dir_all(d).unwrap();
    }
    let script = dir.join("script.txt");
    let script_lines: Vec<&str> = s["script"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.as_str().unwrap())
        .collect();
    fs::write(&script, script_lines.join("\n") + "\n").unwrap();
    let settings: CliSettings = serde_json::from_value(s["settings"].clone()).unwrap();
    let mut connection: Option<CliConnection> = s
        .get("connection")
        .map(|c| serde_json::from_value(c.clone()).unwrap());
    if let Some(c) = connection
        .as_mut()
        .filter(|c| c.working_directory.as_deref() == Some("<WORK>"))
    {
        c.working_directory = Some(work.to_string_lossy().into_owned());
    }
    let resume: Option<Resume> = s
        .get("resume")
        .map(|r| serde_json::from_value(r.clone()).unwrap());
    let system_messages: Vec<String> = serde_json::from_value(s["systemMessages"].clone()).unwrap();
    let no_var = |_: &str| None;
    let env = BuildEnv {
        tmp_dir: tmp.clone(),
        home: home.clone(),
        mcp: McpLaunch {
            command: "<NODE>".into(),
            args: vec!["<ENTRY>".into()],
        },
        var: &no_var,
    };
    let adapter = s["adapter"].as_str().unwrap();
    let built = build(
        &env,
        BuildRequest {
            tool_name: adapter,
            prompt: s["prompt"].as_str().unwrap().to_owned(),
            settings: &settings,
            system_messages: &system_messages,
            system_prompt: s.get("systemPrompt").and_then(Value::as_str),
            agent_id: s.get("agentId").and_then(Value::as_str),
            connection: connection.as_ref(),
            resume: resume.as_ref(),
        },
    );
    let built = match built {
        Ok(b) => b,
        Err(e) => return json!({ "name": name, "buildError": e }),
    };
    let mut files = Vec::new();
    snapshot(&tmp, &tmp, "tmp", &mut files);
    snapshot(&home, &home, "home", &mut files);
    let bridged: Vec<String> = s
        .get("bridged")
        .map(|b| serde_json::from_value(b.clone()).unwrap())
        .unwrap_or_default();
    let mut parser =
        CliOutputParser::new(&work).with_bridged_tools(move |n| bridged.iter().any(|b| b == n));
    let permission: Option<PermissionFn> =
        if let Some(e) = s.get("permissionError").and_then(Value::as_str) {
            let e = e.to_owned();
            Some(Arc::new(move |_| {
                let e = e.clone();
                Box::pin(async move { Err(e) })
            }))
        } else {
            s.get("permission").cloned().map(|answer| -> PermissionFn {
                Arc::new(move |_| {
                    let a = answer.clone();
                    Box::pin(async move { Ok(a) })
                })
            })
        };
    let spec = RunSpec {
        adapter: adapter.into(),
        display_name: s["displayName"].as_str().unwrap().into(),
        built: built.clone(),
        base_env: vec![
            ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
            ("FAKE_CLI_OUT".into(), out.to_string_lossy().into_owned()),
            (
                "FAKE_CLI_SCRIPT".into(),
                script.to_string_lossy().into_owned(),
            ),
        ],
        workspace_cwd: work.clone(),
        octipus_tools_only: s.get("octipusToolsOnly") == Some(&json!(true)),
        expected_conversation: s
            .get("expectedConversation")
            .and_then(Value::as_str)
            .map(str::to_owned),
        timeout: s
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .map(Duration::from_millis),
        mask: Vec::new(),
    };
    let mut signals = Vec::new();
    let outcome = run_cli(&spec, &mut parser, permission, |sig| {
        signals.push(sig.to_trace());
    })
    .await
    .unwrap();
    let outcome_json = match &outcome.result {
        RunResult::Completed(t) => json!({ "completed": t }),
        RunResult::Failed(m) => json!({ "failed": m }),
        RunResult::Stopped { reason, text } => {
            json!({ "stopped": { "reason": reason, "text": text } })
        }
    };
    let argv = read(&out.join("argv"));
    let mut argv: Vec<&str> = argv.split('\0').collect();
    argv.pop();
    json!({
        "name": name,
        "built": {
            "binary": built.binary, "args": built.args, "stdinPrompt": built.stdin_prompt,
            "keepStdinOpen": built.keep_stdin_open,
            "env": built.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "cwd": built.cwd, "cleanupPaths": built.cleanup_paths,
        },
        "files": files,
        "signals": signals,
        "outcome": outcome_json,
        "exitCode": outcome.exit_code,
        "signal": outcome.signal,
        "stderr": outcome.stderr,
        "counters": outcome.counters,
        "fake": { "argv": argv, "cwd": read(&out.join("cwd")), "env": read(&out.join("env")), "stdin": read(&out.join("stdin")) },
    })
}

/// Drops members JSON.stringify drops (`null` here stands for undefined) only
/// where both sides agree they are optional: `stdinPrompt`, `cwd`, `signal`.
fn tidy(trace: &mut Value) {
    if let Some(built) = trace.get_mut("built").and_then(Value::as_object_mut) {
        for k in ["stdinPrompt", "cwd"] {
            if built.get(k) == Some(&Value::Null) {
                built.remove(k);
            }
        }
    }
    if let Some(t) = trace.as_object_mut()
        && t.get("signal") == Some(&Value::Null)
    {
        t.remove("signal");
    }
}

static RANDOM: LazyLock<[(Regex, &str); 2]> = LazyLock::new(|| {
    [
        (
            Regex::new(r"octipus-cli/agy-[A-Za-z0-9]{6}").unwrap(),
            "octipus-cli/agy-<rand>",
        ),
        (
            Regex::new(r"antigravity/[0-9a-f]{64}").unwrap(),
            "antigravity/<id>",
        ),
    ]
});

/// Replaces run-specific strings everywhere in `v`.
fn normalise(v: &mut Value, subs: &[(String, &str)]) {
    match v {
        Value::String(s) => {
            for (from, to) in subs {
                if !from.is_empty() {
                    *s = s.replace(from.as_str(), to);
                }
            }
            for (re, to) in RANDOM.iter() {
                *s = re.replace_all(s, *to).into_owned();
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|e| normalise(e, subs)),
        Value::Object(o) => {
            let entries: Vec<(String, Value)> = std::mem::take(o).into_iter().collect();
            for (k, mut val) in entries {
                normalise(&mut val, subs);
                o.insert(k, val);
            }
        }
        _ => {}
    }
}

fn temp_root() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    (dir, root)
}

async fn rust_traces() -> Vec<Value> {
    let (_guard, root) = temp_root();
    let bin = fake_bin(&root);
    let mut traces = Vec::new();
    for s in scenarios() {
        let mut t = rust_scenario(&root, &bin, &s).await;
        tidy(&mut t);
        normalise(&mut t, &[(root.to_string_lossy().into_owned(), "<ROOT>")]);
        traces.push(t);
    }
    traces
}

fn node_traces() -> Vec<Value> {
    let (_guard, root) = temp_root();
    let bin = fake_bin(&root);
    let repo = fs::canonicalize(repo()).unwrap();
    let input = json!({ "root": root, "fakeBin": bin, "scenarios": scenarios() });
    let out = Command::new(repo.join("node_modules/.bin/tsx"))
        .arg(repo.join("rust/crates/octipus-tools/tests/cli-agent-peer.ts"))
        .arg(input.to_string())
        .current_dir(&repo)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", root.join("node-home"))
        .env("TMPDIR", root.join("node-tmp"))
        .env("TSX_TSCONFIG_PATH", repo.join("tsconfig.json"))
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "peer failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text.lines().last().unwrap();
    let report: Value = serde_json::from_str(line).unwrap();
    let subs = [
        (report["entry"].as_str().unwrap().to_owned(), "<ENTRY>"),
        (report["node"].as_str().unwrap().to_owned(), "<NODE>"),
        (root.to_string_lossy().into_owned(), "<ROOT>"),
    ];
    report["traces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let mut t = t.clone();
            tidy(&mut t);
            normalise(&mut t, &subs);
            t
        })
        .collect()
}

fn recorded() -> Vec<Value> {
    let text = fs::read_to_string(fixture())
        .expect("fixtures/cli-agent.json (record with RECORD_CLI_AGENT_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_same(expected: &[Value], got: &[Value], what: &str) {
    assert_eq!(expected.len(), got.len(), "{what}: scenario count");
    for (e, g) in expected.iter().zip(got) {
        assert_eq!(
            e,
            g,
            "{what}: scenario {} differs\nexpected: {}\n     got: {}",
            e["name"],
            serde_json::to_string_pretty(e).unwrap(),
            serde_json::to_string_pretty(g).unwrap()
        );
    }
}

/// Node and Rust give equal traces; Node's trace is still the fixture.
#[tokio::test(flavor = "multi_thread")]
async fn rust_matches_node() {
    let from_node = node_traces();
    if std::env::var_os("RECORD_CLI_AGENT_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        fs::write(fixture(), text).unwrap();
    }
    let from_rust = rust_traces().await;
    assert_same(&from_node, &from_rust, "live Node");
    assert_same(&recorded(), &from_node, "fixture is stale against Node");
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_matches_the_recorded_fixture() {
    assert_same(&recorded(), &rust_traces().await, "recorded fixture");
}

/// Every behaviour the scenarios are meant to pin shows up in the fixture.
#[test]
fn fixture_is_not_degenerate() {
    let text = Value::Array(recorded()).to_string();
    for needle in [
        "file_change",
        "cli_tool_result",
        "onCommentary",
        "onTokenUsage",
        "onTurnCount",
        "onVendorSession",
        "control_response",
        "background task(s) still running",
        "non-JSON output",
        "timed out after 400ms",
        "did not load the isolated Octipus agent",
        "attempted a tool outside the scoped Octipus server",
        "exited without a terminal result",
        "CLI permission protocol failed",
        "exited with code 3",
        "hit the max-turns limit (3 turns)",
        "mcp-config-agent-7.json",
        "octipus_run_",
        "claude-space.json",
        "octipus-managed.md",
        "\"buildError\"",
        "SIGTERM",
        "Antigravity failed: login with --api-key=[REDACTED]",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

#[test]
fn shell_guard_is_refused_not_ignored() {
    let no_var = |_: &str| None;
    let tmp = tempfile::tempdir().unwrap();
    let env = BuildEnv {
        tmp_dir: tmp.path().into(),
        home: tmp.path().into(),
        mcp: McpLaunch {
            command: "octipus-mcp".into(),
            args: vec![],
        },
        var: &no_var,
    };
    let connection = CliConnection {
        shell_guard: true,
        ..CliConnection::default()
    };
    let err = build(
        &env,
        BuildRequest {
            tool_name: "Claude Code",
            prompt: "x".into(),
            settings: &CliSettings::default(),
            system_messages: &[],
            system_prompt: None,
            agent_id: None,
            connection: Some(&connection),
            resume: None,
        },
    )
    .unwrap_err();
    assert!(err.contains("shell guard"), "{err}");
}
