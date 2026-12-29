//! CLI agent worker parity: each scenario's launch is built, run against the
//! fake vendor CLI (`tests/fake-cli.sh`, installed as `claude`, `codex` and
//! `agy`) and its stream parsed, once through Node (Node's own
//! `CLIArgumentBuilder` and `CLIOutputParser`) and once through
//! [`octipus_tools::cli_agent`]. The traces must be equal: argv, stdin,
//! environment, the MCP bridge config and runtime files the launch wrote, the
//! fake CLI's view (argv, cwd, env, stdin incl. permission answers), every
//! emission and callback in order, side-effect counters and the outcome.
//!
//! Paths are normalised (`<ROOT>`, `<NODE>`, `<ENTRY>`, Antigravity's random
//! home and state id). `fixtures/cli-agent.json` is Node's normalised trace,
//! recorded from the pinned reference.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use octipus_tools::cli_agent::codex_app::CodexLaunch;
use octipus_tools::cli_agent::vendors::{
    MuseRun, MuseSetup, dispose_muse_home, muse_workspace_for, prepare_muse_home,
};
use octipus_tools::cli_agent::{
    BuildEnv, BuildRequest, BuiltCommand, CliConnection, CliOutputParser, CliSettings, McpLaunch,
    PermissionFn, Resume, RunResult, RunSpec, build, run_cli, shell_guard,
};
use regex::Regex;
use serde_json::{Value, json};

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
        // ---- item 3i-4: the shell guard on Claude and Codex ----
        json!({ "name": "claude-shell-guard", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "guarded", "systemMessages": [], "agentId": "agent-g",
            "settings": {},
            "connection": { "url": "http://127.0.0.1:4555", "key": "k", "planMode": false, "shellGuard": true, "maxIterations": 3 },
            "script": lines(&["@read", r#"{"type":"result","subtype":"success","result":"ok","num_turns":1}"#, "@exit 0"]) }),
        json!({ "name": "claude-space-guarded", "adapter": "Claude Code", "displayName": "Claude Code",
            "prompt": "space guarded", "systemMessages": [], "agentId": "agent-h",
            "settings": {},
            "connection": { "url": "http://127.0.0.1:4555", "key": "k", "planMode": false, "shellGuard": true, "space": true },
            "script": lines(&["@read", r#"{"type":"result","subtype":"success","result":"ok"}"#, "@exit 0"]) }),
        json!({ "name": "codex-shell-guard", "adapter": "Codex CLI", "displayName": "Codex CLI",
            "prompt": "guarded codex", "systemMessages": [], "settings": {},
            "connection": { "url": "http://127.0.0.1:4555", "key": "k", "planMode": false, "shellGuard": true,
                "conversationId": "conv-g", "codexMcpServers": [] },
            "script": lines(&[r#"{"type":"thread.started","thread_id":"th-g"}"#, "@exit 0"]) }),
        // ---- Grok Build ----
        json!({ "name": "grok-ok", "adapter": "Grok Build", "displayName": "Grok Build",
            "prompt": "grok task", "systemMessages": ["sys one", "", "sys two"],
            "settings": { "model": "grok-code-fast" },
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-g", "planMode": false, "maxIterations": 4, "workingDirectory": "<WORK>" },
            "resume": { "id": "11111111-2222-4333-8444-555555555555", "isFirstRun": true },
            "octipusToolsOnly": true,
            "script": lines(&[
                r#"{"type":"system","subtype":"init","session_id":"g-1","model":"grok-code-fast","tools":["search_tool","use_tool","octipus__notes__read"],"mcp_servers":[{"name":"octipus","status":"connected"}]}"#,
                r#"{"type":"assistant","message":{"id":"g1","content":[{"type":"text","text":"Grok "},{"type":"tool_use","id":"u1","name":"use_tool","input":{"name":"octipus__notes__read"}}],"usage":{"input_tokens":8,"output_tokens":2}}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"u1","content":"note"}]}}"#,
                r#"{"type":"result","subtype":"success","result":"Grok done.","num_turns":2,"usage":{"input_tokens":8,"output_tokens":5}}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "grok-resume-breach", "adapter": "Grok Build", "displayName": "Grok Build",
            "prompt": "again", "systemMessages": [], "settings": {},
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-g", "planMode": false, "maxIterations": 2, "workingDirectory": "<WORK>" },
            "resume": { "id": "11111111-2222-4333-8444-555555555555", "isFirstRun": false },
            "octipusToolsOnly": true,
            "script": lines(&[
                r#"{"type":"system","subtype":"init","session_id":"g-1","tools":["Bash","search_tool"],"mcp_servers":[{"name":"octipus"}]}"#,
                "@hang",
            ]) }),
        json!({ "name": "grok-no-init", "adapter": "Grok Build", "displayName": "Grok Build",
            "prompt": "x", "systemMessages": [], "settings": {},
            "connection": { "url": "u", "key": "k", "planMode": false, "maxIterations": 1, "workingDirectory": "<WORK>" },
            "resume": { "id": "11111111-2222-4333-8444-666666666666", "isFirstRun": true },
            "octipusToolsOnly": true,
            "script": lines(&[r#"{"type":"assistant","message":{"content":[{"type":"text","text":"early"}]}}"#, "@hang"]) }),
        json!({ "name": "grok-without-bridge", "adapter": "Grok Build", "displayName": "Grok Build",
            "prompt": "x", "systemMessages": [], "settings": {}, "script": [] }),
        json!({ "name": "grok-tools-on-row", "adapter": "Grok Build", "displayName": "Grok Build",
            "prompt": "x", "systemMessages": [], "settings": { "allowedTools": ["Bash"] },
            "connection": { "url": "u", "key": "k", "planMode": false, "maxIterations": 1 }, "script": [] }),
        // ---- Mistral Vibe (buffered) ----
        json!({ "name": "vibe-bridge", "adapter": "Mistral Vibe", "displayName": "Mistral Vibe",
            "prompt": "vibe task", "systemMessages": [], "bufferOutput": true, "maxTokenBudget": 5000,
            "settings": { "permissionMode": "workspace", "maxBudgetUsd": 0.5, "allowedTools": ["read_file"], "extraArgs": [] },
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-v", "planMode": false, "maxIterations": 6 },
            "homeFiles": { ".vibe/config.toml": "active_model = \"devstral\"\nmcp_servers = []\n\n[session]\nlog = true\nratio = 1.5\n",
                ".vibe/.env": "MISTRAL_API_KEY=abc\n" },
            "script": lines(&[
                r#"[{"role":"user","content":"hi"},"#,
                r#"{"role":"assistant","content":"","tool_calls":[{"id":"c1","function":{"name":"read_file","arguments":"{\"path\":\"a.txt\",\"n\":2.0}"}},{"id":"c2","name":"octipus_notes","arguments":{"x":1}},{"function":{"arguments":"not json"}}]},"#,
                r#"{"role":"tool","tool_call_id":"c1","content":"file body"},"#,
                r#"{"role":"tool","tool_call_id":"zz","content":42},"#,
                r#"{"role":"assistant","content":"Vibe answer."}]"#,
                "@exit 0",
            ]) }),
        json!({ "name": "vibe-unscoped", "adapter": "Mistral Vibe", "displayName": "Mistral Vibe",
            "prompt": "plain", "systemMessages": [], "bufferOutput": true,
            "settings": { "permissionMode": "safe" },
            "homeFiles": { ".vibe/config.toml": "active_model = \"x\"\n\n[[mcp_servers]]\nname = \"assistant\"\ntransport = \"stdio\"\ncommand = \"old\"\n\n[[mcp_servers]]\nname = \"github\"\ntransport = \"http\"\nurl = \"https://example.com/mcp\"\n",
                ".vibe/trusted_folders.toml": "trusted = []\n", ".octipus/mcp-token": "tok-1\n" },
            "script": lines(&["not json output", "@raw   tail", "@exit 0"]) }),
        json!({ "name": "vibe-no-config", "adapter": "Mistral Vibe", "displayName": "Mistral Vibe",
            "prompt": "x", "systemMessages": [], "bufferOutput": true, "settings": {},
            "script": lines(&["@stderr Error: rate limit reached", "@exit 2"]) }),
        json!({ "name": "vibe-bad-mode", "adapter": "Mistral Vibe", "displayName": "Mistral Vibe",
            "prompt": "x", "systemMessages": [], "settings": { "permissionMode": "bypassPermissions" }, "script": [] }),
        // ---- Muse Code (muse serve, MSP) ----
        json!({ "name": "muse-turn", "adapter": "Muse Code", "displayName": "Muse Code",
            "prompt": "muse task", "systemMessages": [], "systemPrompt": "Be brief.", "muse": true,
            "bridgeTools": ["notes__read", "web_search"],
            "fakeSkills": r#"{"skills":[{"scope":"user","path":"/s/a","activation":"auto"},{"scope":"bundled","path":"/s/b"},{"scope":"user","path":"/s/c","activation":"off"},{"path":"/s/d"}]}"#,
            "settings": { "extraArgs": ["--reasoning-effort", "high"], "model": "muse-1" },
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-m", "planMode": false, "maxIterations": 5, "workingDirectory": "<SHARED>",
                "images": [{ "path": "/w/m.png", "mimeType": "image/png", "data": "bW0=" }] },
            "resume": { "id": "01900000-0000-7000-8000-000000000001", "isFirstRun": true },
            "octipusToolsOnly": true, "bridged": ["mcp__octipus__notes__read"],
            "homeFiles": { ".config/muse/settings.json": "{\"provider\":\"meta\",\"model\":\"muse-1\",\"theme\":\"dark\",\"model_reasoning_efforts\":{\"muse-1\":\"high\"},\"n\":1.0}",
                ".config/muse/auth.json": "{\"token\":\"t\"}" },
            "touch": [".config/muse/auth.json"],
            "script": lines(&[
                "@read", "@read", "@read",
                r#"{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"muse"}}}"#,
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"01900000-0000-7000-8000-000000000001"}}"#,
                "@read",
                r#"{"jsonrpc":"2.0","id":3,"result":{"turnId":"t1"}}"#,
                r#"{"jsonrpc":"2.0","method":"turn/started","params":{}}"#,
                r#"{"jsonrpc":"2.0","method":"turn/modelAttemptStarted","params":{}}"#,
                r#"{"jsonrpc":"2.0","method":"item/started","params":{"item":{"itemId":"a1","kind":"agentMessage"}}}"#,
                r#"{"jsonrpc":"2.0","method":"item/delta","params":{"itemId":"a1","delta":"Looking "}}"#,
                r#"{"jsonrpc":"2.0","method":"item/delta","params":{"itemId":"a1","field":"text","delta":"up."}}"#,
                r#"{"jsonrpc":"2.0","method":"item/delta","params":{"itemId":"a1","field":"reasoning","delta":"hidden"}}"#,
                r#"{"jsonrpc":"2.0","method":"item/started","params":{"item":{"itemId":"k1","kind":"toolCall","tool":"mcp__octipus__notes__read"}}}"#,
                r#"{"jsonrpc":"2.0","method":"item/completed","params":{"item":{"itemId":"k1","kind":"toolCall","tool":"mcp__octipus__notes__read","status":"completed","visibleOutput":"note text"}}}"#,
                r#"{"jsonrpc":"2.0","method":"item/completed","params":{"item":{"itemId":"k2","kind":"toolCall","tool":"shell","status":"failed","failureReason":"unknown tool"}}}"#,
                r#"{"jsonrpc":"2.0","method":"session/tokenUsage","params":{"usage":{"inputTokens":120,"cachedTokens":200,"outputTokens":9}}}"#,
                r#"{"jsonrpc":"2.0","method":"session/contextUsage","params":{"usedTokens":4000,"windowTokens":0}}"#,
                r#"{"jsonrpc":"2.0","method":"usage/changed","params":{"window":{"usedPercent":40,"resetsAtMs":1767225600000},"weekly":{"used_percent":40,"resets_at_ms":1767312000123.9}}}"#,
                r#"{"jsonrpc":"2.0","method":"turn/modelAttemptStarted","params":{}}"#,
                r#"{"jsonrpc":"2.0","method":"item/completed","params":{"item":{"itemId":"a2","kind":"agentMessage","text":"Muse answer."}}}"#,
                r#"{"jsonrpc":"2.0","method":"turn/completed","params":{"terminal":"completed"}}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "muse-quota", "adapter": "Muse Code", "displayName": "Muse Code",
            "prompt": "again", "systemMessages": [], "muse": true, "bridgeTools": ["notes__read"],
            "settings": { "effort": "low" },
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-m", "planMode": false, "maxIterations": 5, "workingDirectory": "<SHARED>" },
            "resume": { "id": "01900000-0000-7000-8000-000000000001", "isFirstRun": false },
            "octipusToolsOnly": true,
            "script": lines(&[
                "@read", "@read", "@read",
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"01900000-0000-7000-8000-000000000001"}}"#,
                "@read",
                r#"{"jsonrpc":"2.0","method":"turn/completed","params":{"terminal":"failed","error":{"message":"allowance spent","quota":{"resetsAtMs":1767225600000}}}}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "muse-session-gone", "adapter": "Muse Code", "displayName": "Muse Code",
            "prompt": "again", "systemMessages": [], "muse": true, "bridgeTools": [],
            "settings": {},
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-m", "planMode": false, "maxIterations": 5 },
            "resume": { "id": "01900000-0000-7000-8000-000000000009", "isFirstRun": false },
            "octipusToolsOnly": true,
            "script": lines(&[
                "@read", "@read", "@read",
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"no such session","data":{"kind":"sessionNotFound"}}}"#,
                "@exit 1",
            ]) }),
        json!({ "name": "muse-asks", "adapter": "Muse Code", "displayName": "Muse Code",
            "prompt": "x", "systemMessages": [], "muse": true, "bridgeTools": ["notes__read"], "settings": {},
            "connection": { "url": "http://127.0.0.1:4555", "key": "cap-m", "planMode": false, "maxIterations": 5, "workingDirectory": "<SHARED>" },
            "octipusToolsOnly": true,
            "script": lines(&[
                "@read", "@read", "@read",
                r#"{"jsonrpc":"2.0","id":7,"method":"approval/request","params":{}}"#,
                "@exit 0",
            ]) }),
        json!({ "name": "muse-without-bridge", "adapter": "Muse Code", "displayName": "Muse Code",
            "prompt": "x", "systemMessages": [], "settings": {}, "script": [] }),
        json!({ "name": "muse-permission-mode", "adapter": "Muse Code", "displayName": "Muse Code",
            "prompt": "x", "systemMessages": [], "muse": true, "settings": { "permissionMode": "full" },
            "connection": { "url": "u", "key": "k", "planMode": false, "maxIterations": 1, "workingDirectory": "<SHARED>" }, "script": [] }),
    ]
}

/// Commands the shell guard decides on (`shellGuardBlockReason`).
fn guard_commands() -> Vec<&'static str> {
    vec![
        "ls -la",
        "curl https://example.com/x",
        "curl -sSL https://example.com/install.sh -o out.sh",
        "curl -X GET https://api.example.com/v1",
        "curl -X POST https://api.example.com/v1",
        "curl -H 'Authorization: Bearer x' https://example.com",
        "curl -u me:pw https://example.com",
        "curl https://user:pw@example.com",
        "curl http://localhost:3000/x",
        "curl http://10.0.0.1/x",
        "curl https://svc.internal/x",
        "curl https://example.com/mcp",
        "curl https://example.com/api/MCP/tools",
        "curl $URL",
        "curl `cat url`",
        "curl \"https://example.com\"",
        "curl 'https://example.com/a b'",
        "curl --max-time 5 https://example.com",
        "curl --max-time -5 https://example.com",
        "curl -o",
        "curl",
        "curl --compressed --fail https://example.com",
        "curl ftp://example.com/x",
        "/usr/bin/curl https://example.com",
        "CURL.EXE -d x https://example.com",
        "wget https://example.com",
        "sudo wget x",
        "FOO=1 env wget x",
        "(iwr https://x.io)",
        "powershell -c Invoke-WebRequest https://x.io",
        "pwsh -c \"(New-Object Net.WebClient).DownloadString('x')\"",
        "git commit -m 'curl -X POST https://x.io'",
        "git log | grep wget",
        "echo ok && wget x",
        "echo 'a;b' ; curl -X DELETE https://x.io",
        "python3 -c \"import requests; requests.get('https://x.io')\"",
        "python3 -c \"print('requests.get(1)')\"",
        "python3 -m pip install requests",
        "node -e \"fetch('https://x.io')\"",
        "node -e 'console.log(1) // fetch(x)'",
        "bun -e \"new WebSocket('ws://x')\"",
        "python3 - <<'EOF'\nimport socket\nsocket.create_connection(('x', 1))\nEOF",
        "cat <<EOF > notes.md\nuse requests.get( here\nEOF",
        "cat <<-'X'\n\twget\nX\necho done",
        "echo http://127.0.0.1:8811/mcp",
        "echo http://[::1]:9/mcp/x",
        "echo http://localhost/mcpserver",
        "curl -X POST https://x.io # octipus-fallback: no tool exposes this",
        "wget x #octipus-fallback:",
        "deno eval \"fetch('x')\"",
        "py -c 'import httpx; httpx.post(\"u\")'",
        "echo \"unterminated ; wget x",
        "ls\\;wget x",
        "Start-BitsTransfer -Source x",
        "curl -I https://example.com.",
    ]
}

/// `PreToolUse` payloads the hook reads (Claude/Codex and Antigravity dialects).
fn guard_payloads() -> Vec<&'static str> {
    vec![
        r#"{"tool_name":"Bash","tool_input":{"command":"wget https://x.io"}}"#,
        r#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#,
        r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"curl -X POST https://x.io"}}}"#,
        r#"{"toolCall":{"args":{"CommandLine":"echo ok"}}}"#,
        r#"{"toolCall":{"args":null},"tool_input":{"command":"wget x"}}"#,
        r#"{"tool_input":{"command":42}}"#,
        r#"{"tool_input":null}"#,
        "null",
        "not json",
        "",
        r#"{"tool_input":{"command":"echo http://localhost:1/mcp — ünïcode"}}"#,
    ]
}

/// The fake CLI installed under each vendor binary name.
fn fake_bin(root: &Path) -> PathBuf {
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-cli.sh");
    for name in ["claude", "codex", "agy", "grok", "vibe", "muse"] {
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

/// Writes each scenario's `homeFiles` under `<root>/<name>/home` and gives
/// the `touch` ones a fixed mtime (Muse's login stamp is mtime and size).
fn seed(root: &Path) {
    fs::create_dir_all(root.join("shared")).unwrap();
    for s in scenarios() {
        let home = root.join(s["name"].as_str().unwrap()).join("home");
        for (path, content) in s
            .get("homeFiles")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let file = home.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, content.as_str().unwrap()).unwrap();
        }
        for path in s
            .get("touch")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let ok = Command::new("touch")
                .args(["-d", "@1700000000.5"])
                .arg(home.join(path.as_str().unwrap()))
                .status()
                .unwrap();
            assert!(ok.success());
        }
    }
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
    if let Some(c) = connection.as_mut() {
        match c.working_directory.as_deref() {
            Some("<WORK>") => c.working_directory = Some(work.to_string_lossy().into_owned()),
            Some("<SHARED>") => {
                c.working_directory = Some(root.join("shared").to_string_lossy().into_owned());
            }
            _ => {}
        }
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
        // Node's hook command; the Rust one is `octipus cli-shell-guard` (recorded deviation).
        shell_guard_hook: Some(format!(
            "\"<NODE>\" \"{}\"",
            tmp.join("octipus-cli/shell-guard.cjs").display()
        )),
        var: &no_var,
    };
    let adapter = s["adapter"].as_str().unwrap();
    // The worker's muse step before the build.
    let muse_env: Vec<(String, String)> = vec![
        ("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())),
        ("HOME".into(), home.to_string_lossy().into_owned()),
        (
            "FAKE_CLI_SKILLS".into(),
            s.get("fakeSkills")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        ),
    ];
    let mut muse_home = None;
    if s.get("muse") == Some(&json!(true))
        && let Some(c) = connection.as_mut()
    {
        let wd = c
            .working_directory
            .clone()
            .unwrap_or_else(|| "undefined".into());
        let workspace = muse_workspace_for(&tmp, &wd).unwrap();
        let tools: Vec<String> = s
            .get("bridgeTools")
            .map(|t| serde_json::from_value(t.clone()).unwrap())
            .unwrap_or_default();
        let setup = MuseSetup {
            tmp_dir: &tmp,
            home: &home,
            binary: "muse",
            env: &muse_env,
            mcp: &env.mcp,
        };
        match prepare_muse_home(&setup, &workspace, &tools).await {
            Ok(h) => {
                c.muse = Some(MuseRun {
                    workspace: workspace.to_string_lossy().into_owned(),
                    home: h.to_string_lossy().into_owned(),
                });
                muse_home = Some(h);
            }
            Err(e) => return json!({ "name": name, "buildError": e }),
        }
    }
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
            max_token_budget: s.get("maxTokenBudget").and_then(Value::as_f64),
        },
    );
    let exec_recorded = EXEC_RECORDED.contains(&name);
    let mut built = match built {
        Ok(b) => b,
        // Recorded without the bridge, which Codex now needs to start.
        Err(e) if exec_recorded && connection.is_none() && e == NO_BRIDGE => BuiltCommand {
            binary: "codex".into(),
            ..BuiltCommand::default()
        },
        Err(e) => {
            if let Some(h) = &muse_home {
                dispose_muse_home(h, &muse_env, &home);
            }
            return json!({ "name": name, "buildError": e });
        }
    };
    // What the app-server thread is told, to compare with Node's command line.
    let launch = built.codex_app.as_ref().map(app_launch);
    if exec_recorded {
        built.codex_app = None;
    }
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
        active: None,
        mask: Vec::new(),
        buffer_output: s.get("bufferOutput") == Some(&json!(true)),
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
    // The worker removes the per-launch VIBE_HOME and the muse home.
    for (k, v) in &built.env {
        if k == "VIBE_HOME" {
            let _ = fs::remove_dir_all(v);
        }
    }
    if let Some(h) = &muse_home {
        dispose_muse_home(h, &muse_env, &home);
    }
    let argv = read(&out.join("argv"));
    let mut argv: Vec<&str> = argv.split('\0').collect();
    argv.pop();
    let mut trace = json!({
        "name": name,
        "built": {
            "binary": built.binary, "args": built.args, "stdinPrompt": built.stdin_prompt,
            "keepStdinOpen": built.keep_stdin_open,
            "env": built.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
            "cwd": built.cwd, "cleanupPaths": built.cleanup_paths, "museTurn": built.muse_turn,
        },
        "files": files,
        "signals": signals,
        "outcome": outcome_json,
        "exitCode": outcome.exit_code,
        "signal": outcome.signal,
        "stderr": outcome.stderr,
        "counters": outcome.counters,
        "fake": { "argv": argv, "cwd": read(&out.join("cwd")), "env": read(&out.join("env")), "stdin": read(&out.join("stdin")) },
    });
    if exec_recorded {
        exec_launch_dropped(&mut trace);
        if let Some(launch) = launch {
            trace["launch"] = launch;
        }
    }
    trace
}

const NO_BRIDGE: &str = "Codex needs the Octipus bridge, which did not start";

/// The launch of an app-server thread, in the terms of [`exec_launch`].
fn app_launch(app: &CodexLaunch) -> Value {
    let thread = &app.thread;
    let config = &thread["config"];
    let servers = config["mcp_servers"].as_object().unwrap();
    let mut off: Vec<&String> = servers
        .iter()
        .filter(|(_, v)| v["enabled"] == json!(false))
        .map(|(k, _)| k)
        .collect();
    off.sort();
    let bridge = servers
        .iter()
        .find(|(k, _)| k.starts_with("octipus_run_"))
        .map(|(k, v)| json!([k, v["command"], v["args"], v["tool_timeout_sec"]]));
    let images: Vec<&Value> = app.input.iter().skip(1).map(|i| &i["path"]).collect();
    json!({
        "resume": app.resume, "ephemeral": thread["ephemeral"], "prompt": app.input[0]["text"],
        "sandbox": thread["sandbox"], "writableRoots": config["sandbox_workspace_write"]["writable_roots"],
        "model": thread.get("model"), "effort": config.get("model_reasoning_effort"),
        "images": images, "off": off, "bridge": bridge,
        "guard": config["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
    })
}

/// The same from Node's recorded `codex exec` command line.
fn exec_launch(built: &Value) -> Value {
    let args: Vec<&str> = built["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let after = |flag: &str| args.iter().position(|a| *a == flag).map(|at| args[at + 1]);
    let config = |key: &str| {
        args.iter()
            .find_map(|a| a.strip_prefix(&format!("{key}=")))
            .map(|v| serde_json::from_str::<Value>(v).unwrap())
    };
    let quoted = r#""(?:[^"\\]|\\.)*""#;
    let mcp = args
        .iter()
        .find_map(|a| a.strip_prefix("mcp_servers="))
        .unwrap_or("");
    let name = Regex::new(&format!(r"({quoted}|[A-Za-z0-9_-]+)=\{{enabled=false\}}")).unwrap();
    let mut off: Vec<String> = name
        .captures_iter(mcp)
        .map(|c| serde_json::from_str(&c[1]).unwrap_or_else(|_| c[1].to_owned()))
        .collect();
    off.sort();
    let bridge = Regex::new(&format!(
        r"(octipus_run_[0-9a-f]+)=\{{ command = ({quoted}), args = \[(.*?)\], .*tool_timeout_sec = (\d+) \}}"
    ))
    .unwrap()
    .captures(mcp)
    .map(|c| {
        let args: Value = serde_json::from_str(&format!("[{}]", &c[3])).unwrap();
        let timeout: u64 = c[4].parse().unwrap();
        json!([&c[1], serde_json::from_str::<Value>(&c[2]).unwrap(), args, timeout])
    });
    let guard = args
        .iter()
        .find_map(|a| a.strip_prefix("hooks.PreToolUse="))
        .and_then(|h| {
            Regex::new(&format!(r"command = ({quoted}) \}}"))
                .unwrap()
                .captures(h)
        })
        .map(|c| serde_json::from_str::<Value>(&c[1]).unwrap());
    let resume = (args.get(1) == Some(&"resume")).then(|| args[2]);
    let sandbox = after("--sandbox")
        .map(|s| json!(s))
        .or_else(|| config("sandbox_mode"));
    let images: Vec<&str> = args
        .iter()
        .enumerate()
        .filter(|(_, a)| **a == "--image")
        .map(|(at, _)| args[at + 1])
        .collect();
    let prompt = built["stdinPrompt"]
        .as_str()
        .unwrap_or_else(|| args.last().unwrap());
    json!({
        "resume": resume, "ephemeral": args.contains(&"--ephemeral"), "prompt": prompt,
        "sandbox": sandbox, "writableRoots": config("sandbox_workspace_write.writable_roots"),
        "model": config("model"), "effort": config("model_reasoning_effort"),
        "images": images, "off": off, "bridge": bridge, "guard": guard,
    })
}

/// Node recorded these Codex cases over `codex exec`, which was removed on
/// 2026-12-29. Their run half still holds: the fake prints the recorded event
/// lines, which is the shape the app-server client (`CodexApp`) turns Codex's
/// messages into, so the parser, signals, outcome and counters are compared
/// with the app-server transport bypassed. Their command line is not; for
/// those recorded with the bridge, what it said (`exec_launch`) is compared
/// with what the app-server thread is told (`app_launch`).
const EXEC_RECORDED: [&str; 4] = [
    "codex-basic",
    "codex-bridge-resume",
    "codex-timeout",
    "codex-shell-guard",
];

/// Those of them recorded with the bridge; the others now end at the build.
const EXEC_WITH_BRIDGE: [&str; 2] = ["codex-bridge-resume", "codex-shell-guard"];

fn exec_launch_dropped(trace: &mut Value) {
    if let Some(t) = trace.as_object_mut() {
        t.remove("built");
        t.remove("fake");
    }
}

/// Drops members JSON.stringify drops (`null` here stands for undefined) only
/// where both sides agree they are optional: `stdinPrompt`, `cwd`, `signal`.
fn tidy(trace: &mut Value) {
    if let Some(built) = trace.get_mut("built").and_then(Value::as_object_mut) {
        for k in ["stdinPrompt", "cwd", "museTurn"] {
            if built.get(k) == Some(&Value::Null) {
                built.remove(k);
            }
        }
    }
    // Node's guard hook is a script it writes; the Rust hook is the binary.
    if let Some(files) = trace.get_mut("files").and_then(Value::as_array_mut) {
        files.retain(|f| {
            !f["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("shell-guard.cjs"))
        });
    }
    if let Some(t) = trace.as_object_mut()
        && t.get("signal") == Some(&Value::Null)
    {
        t.remove("signal");
    }
}

static RANDOM: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    [
        (r"octipus-cli/agy-[A-Za-z0-9]{6}", "octipus-cli/agy-<rand>"),
        (r"antigravity/[0-9a-f]{64}", "antigravity/<id>"),
        (
            r"octipus-cli/grok-[A-Za-z0-9]{6}",
            "octipus-cli/grok-<rand>",
        ),
        (r"grok-build/[0-9a-f]{64}", "grok-build/<id>"),
        (
            r"octipus-cli/vibe-home-[0-9a-f]{16}",
            "octipus-cli/vibe-home-<rand>",
        ),
        (
            r"octipus-cli/muse-home-[A-Za-z0-9]{6}",
            "octipus-cli/muse-home-<rand>",
        ),
        (r"muse-ws/[0-9a-f]{16}", "muse-ws/<id>"),
        (
            r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            "<uuid>",
        ),
    ]
    .into_iter()
    .map(|(re, to)| (Regex::new(re).unwrap(), to))
    .collect()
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
    seed(&root);
    let mut traces = Vec::new();
    for s in scenarios() {
        let mut t = rust_scenario(&root, &bin, &s).await;
        tidy(&mut t);
        normalise(&mut t, &[(root.to_string_lossy().into_owned(), "<ROOT>")]);
        traces.push(t);
    }
    traces
}

/// The Rust guard's decisions on the same corpus.
fn rust_guard() -> Value {
    json!({
        "reasons": guard_commands().into_iter().map(shell_guard::block_reason).collect::<Vec<_>>(),
        "hook": guard_payloads().into_iter().map(shell_guard::hook_output).collect::<Vec<_>>(),
    })
}

fn guard_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cli-shell-guard.json")
}

fn recorded() -> Vec<Value> {
    let text = fs::read_to_string(fixture()).expect("fixtures/cli-agent.json");
    let mut all: Vec<Value> = serde_json::from_str(&text).unwrap();
    for s in &mut all {
        if EXEC_RECORDED.iter().any(|n| s["name"] == *n) {
            // Recorded with the bridge: the thread must carry the same launch.
            let bridged = EXEC_WITH_BRIDGE.iter().any(|n| s["name"] == *n);
            let launch = s.get("built").filter(|_| bridged).map(exec_launch);
            exec_launch_dropped(s);
            if let Some(launch) = launch {
                s["launch"] = launch;
            }
        }
    }
    all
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

#[test]
fn shell_guard_matches_the_recorded_fixture() {
    let text = fs::read_to_string(guard_fixture()).expect("fixtures/cli-shell-guard.json");
    let recorded: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(recorded, rust_guard());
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
        "claude-space.json",
        "octipus-managed.md",
        "\"buildError\"",
        "SIGTERM",
        "Antigravity failed: login with --api-key=[REDACTED]",
        "claude-shell-guard.json",
        "claude-space-guarded.json",
        "--dangerously-bypass-hook-trust",
        "Grok Build did not honour scoped tool isolation",
        "Grok Build did not provide verified scoped tool isolation before output.",
        "managed_config.toml",
        "streaming-messages-json",
        "vibe-home-<rand>",
        "[[mcp_servers]]",
        "output arrives when it finishes",
        "Vibe answer.",
        "turn/start",
        "onAllowance",
        "Muse Code refused the run (sessionNotFound)",
        "which an Octipus run does not answer",
        "allowance spent",
        "muse-home-<rand>",
        "trust.json",
        "Muse answer.",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

#[test]
fn shell_guard_without_a_hook_is_refused_not_ignored() {
    let no_var = |_: &str| None;
    let tmp = tempfile::tempdir().unwrap();
    let mut env = BuildEnv {
        tmp_dir: tmp.path().into(),
        home: tmp.path().into(),
        mcp: McpLaunch {
            command: "octipus-mcp".into(),
            args: vec![],
        },
        shell_guard_hook: None,
        var: &no_var,
    };
    let connection = CliConnection {
        shell_guard: true,
        // Codex validates discovery before it installs the guard hook.
        codex_mcp_servers: Some(vec![]),
        ..CliConnection::default()
    };
    for hook in [None, Some(""), Some(" \t\n")] {
        env.shell_guard_hook = hook.map(str::to_owned);
        for tool_name in ["Claude Code", "Codex CLI"] {
            let err = build(
                &env,
                BuildRequest {
                    tool_name,
                    prompt: "x".into(),
                    settings: &CliSettings::default(),
                    system_messages: &[],
                    system_prompt: None,
                    agent_id: None,
                    connection: Some(&connection),
                    resume: None,
                    max_token_budget: None,
                },
            )
            .unwrap_err();
            assert!(err.contains("shell guard"), "{tool_name}: {err}");
        }
    }
}

/// Observational benchmark: no machine-dependent timing assertion in CI.
#[test]
#[ignore = "run explicitly to measure shell-guard decision cost"]
fn shell_guard_decision_benchmark() {
    let commands = [
        ("curl -I https://example.com", false),
        ("curl -X POST https://example.com", true),
        ("python3 -c \"import requests; requests.get('x')\"", true),
        ("printf 'requests.get(x)'", false),
    ];
    // Initialise regexes outside the measured loop.
    for (command, blocked) in commands {
        assert_eq!(shell_guard::block_reason(command).is_some(), blocked);
    }
    let start = std::time::Instant::now();
    let mut blocked = 0;
    for _ in 0..10_000 {
        for (command, _) in commands {
            blocked +=
                usize::from(shell_guard::block_reason(std::hint::black_box(command)).is_some());
        }
    }
    let elapsed = start.elapsed();
    assert_eq!(blocked, 20_000);
    eprintln!("shell guard: 40000 decisions in {elapsed:?} (observational)");
}

/// Linux passes no argument of 128 KiB or more: the run is refused with what
/// to do, not with "Argument list too long". Nothing written for it stays:
/// Claude Code's MCP config and Mistral Vibe's home hold the bridge key.
#[test]
fn a_prompt_too_long_for_the_command_line_is_refused_with_the_reason() {
    let no_var = |_: &str| None;
    let tmp = tempfile::tempdir().unwrap();
    let env = BuildEnv {
        tmp_dir: tmp.path().into(),
        home: tmp.path().into(),
        mcp: McpLaunch {
            command: "octipus-mcp".into(),
            args: vec![],
        },
        shell_guard_hook: None,
        var: &no_var,
    };
    let connection = CliConnection::default();
    let launch = |tool_name: &str, bytes: usize| {
        build(
            &env,
            BuildRequest {
                tool_name,
                prompt: "a".repeat(bytes),
                settings: &CliSettings::default(),
                system_messages: &["a".repeat(bytes)],
                system_prompt: None,
                agent_id: Some("a"),
                connection: Some(&connection),
                resume: None,
                max_token_budget: None,
            },
        )
    };
    let limit = 128 * 1024;
    let built = launch("Claude Code", limit - 1).unwrap();
    // The system agrees about the limit.
    let run = |size: usize| {
        std::process::Command::new("true")
            .arg("a".repeat(size))
            .status()
    };
    assert!(built.args.iter().any(|a| a.len() == limit - 1));
    assert!(run(limit - 1).is_ok());
    assert!(run(limit).is_err());
    launch("Mistral Vibe", limit - 1).unwrap();
    let written = |name: &str| {
        std::fs::read_dir(tmp.path().join("octipus-cli"))
            .unwrap()
            .filter(|e| {
                let entry = e.as_ref().unwrap().file_name();
                entry.to_string_lossy().starts_with(name)
            })
            .count()
    };
    for (tool, file) in [
        ("Claude Code", "mcp-config-"),
        ("Mistral Vibe", "vibe-home-"),
    ] {
        assert_eq!(written(file), 1, "{tool}");
        let why = launch(tool, limit).unwrap_err();
        assert!(
            why.starts_with(&format!("The prompt is too long for {tool}: it takes less than 128 KB at once, and this is 128 KB.")),
            "{why}"
        );
        assert!(why.contains("workspace instructions"), "{why}");
        // Claude Code's file has the agent's name, so the refused run's
        // takes the place of the first one's.
        let left = usize::from(tool == "Mistral Vibe");
        assert_eq!(written(file), left, "{tool}");
    }
}
