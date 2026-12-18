//! Browser-extension parity: the same calls run through Node's
//! `BrowserExtTool`, `closeAgentTabs` and `BrowserBridgeService`
//! (tests/browser-ext-peer.test.ts, under vitest) and through
//! `octipus_tools::BrowserExt` and `BrowserBridge`, each with a fake
//! extension registered as the bridge's socket that answers by the same
//! rules. The answers, the commands the extension received (with their
//! parameters) and the diagnostics-redaction calls must be equal.
//! `fixtures/browser-ext.json` is Node's side, recorded with
//! `RECORD_BROWSER_EXT_FIXTURE=1`. Normalized: generated file names
//! (`<uuid>`) and the media copy's path and digest.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octipus_tools::browser::SavedLogin;
use octipus_tools::browser_ext::{BrowserBridge, BrowserExtHost};
use octipus_tools::{BrowserExt, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

const USER: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_USER: &str = "22222222-2222-3333-4444-555555555555";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg==";

fn recorded_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser-ext.json")
}

#[derive(Default)]
struct Env {
    logins: Map<String, Value>,
    filled: bool,
    fail: Map<String, Value>,
    retained: Vec<i64>,
    diag: Vec<Value>,
    log: Vec<Value>,
    next_tab: i64,
}

#[derive(Clone, Default)]
struct Host(Arc<Mutex<Env>>);

fn diag_mask(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("diag-secret", "[DIAG]")),
        Value::Array(a) => Value::Array(a.into_iter().map(diag_mask).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (k, diag_mask(x))).collect()),
        other => other,
    }
}

impl BrowserExtHost for Host {
    async fn login(
        &self,
        _ctx: &ToolContext,
        name: &str,
        origin: &str,
    ) -> Result<Option<SavedLogin>, String> {
        let env = self.0.lock().unwrap();
        Ok(env
            .logins
            .get(name)
            .filter(|l| l["origin"] == origin)
            .map(|l| SavedLogin {
                username: l["username"].as_str().unwrap().into(),
                password: l["password"].as_str().unwrap().into(),
            }))
    }

    async fn redact_login_diagnostics(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
        data: Value,
    ) -> Result<Value, String> {
        self.0
            .lock()
            .unwrap()
            .diag
            .push(json!({ "userId": user_id, "workspaceId": workspace_id }));
        Ok(diag_mask(data))
    }

    async fn retained_tab(&self, tab_id: i64) -> Result<bool, String> {
        Ok(self.0.lock().unwrap().retained.contains(&tab_id))
    }
}

/// The fake extension's rules (the same as the Node peer's `answer`).
fn extension_answer(env: &mut Env, command: &str, params: &Value) -> (Value, Option<String>) {
    if let Some(e) = env.fail.get(command).and_then(Value::as_str) {
        return (Value::Null, Some(e.to_owned()));
    }
    let result = match command {
        "get_tabs" => {
            json!({ "tabs": [{ "id": 7, "url": "https://bank.example/login", "title": "Bank" }, { "tabId": 9, "url": "about:blank", "title": "Blank" }] })
        }
        "new_tab" => {
            env.next_tab += 1;
            json!({ "tabId": env.next_tab - 1, "url": params.get("url").cloned().unwrap_or(json!("about:blank")), "title": "New" })
        }
        "screenshot" => {
            json!({ "image": format!("data:image/png;base64,{PNG}"), "tabId": params.get("tabId").cloned().unwrap_or(json!(7)), "url": "https://bank.example/", "title": "Bank" })
        }
        "fill_login" => json!({ "filled": env.filled }),
        "extract_content" => {
            json!({ "text": "Welcome alice, password s3cr3t! YWxpY2U6czNjcjN0IQ== diag-secret", "links": [] })
        }
        _ => json!({ "ok": true, "command": command, "params": params }),
    };
    (result, None)
}

/// Registers a fake extension on `bridge`; it answers on the runtime.
fn connect(
    bridge: &Arc<BrowserBridge>,
    host: &Host,
    info: Map<String, Value>,
    rt: &tokio::runtime::Runtime,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    bridge.register_connection(tx, info);
    let (bridge, host) = (bridge.clone(), host.clone());
    rt.spawn(async move {
        while let Some(frame) = rx.recv().await {
            let f: Value = serde_json::from_str(&frame).unwrap();
            let (command, params) = (
                f["command"].as_str().unwrap().to_owned(),
                f["params"].clone(),
            );
            let (result, error) = {
                let mut env = host.0.lock().unwrap();
                env.log
                    .push(json!({ "command": command, "params": params }));
                extension_answer(&mut env, &command, &params)
            };
            bridge.handle_result(f["id"].as_str().unwrap(), result, error.as_deref());
        }
    });
}

fn call(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn with_ctx(mut op: Value, ctx: Value) -> Value {
    op["ctx"] = ctx;
    op
}

fn ops() -> Vec<Value> {
    let info = json!({ "version": "2.1.0", "userId": USER, "browserId": "b1", "capabilities": ["fill_login"], "tabCount": 2 });
    let login = json!({ "bank": { "origin": "https://bank.example", "username": "alice", "password": "s3cr3t!" } });
    let fill = |tab: Value, cred: &str| {
        call(
            "fill_login",
            json!({ "credential": cred, "tabId": tab, "usernameSelector": "#u", "passwordSelector": "#p" }),
        )
    };
    let space = json!({ "space": true });
    vec![
        json!({ "tool": "#manifest" }),
        call("navigate", json!({ "url": "https://example.com" })),
        json!({ "tool": "#connect", "info": info }),
        json!({ "tool": "#env", "retained": [41] }),
        call(
            "navigate",
            json!({ "url": "https://example.com", "tabId": 7 }),
        ),
        call("navigate", json!({ "url": "https://example.com" })),
        call(
            "new_tab",
            json!({ "url": "https://n.example", "active": false }),
        ),
        call("new_tab", json!({})),
        call("new_tab", json!({})),
        call("close_tab", json!({ "tabId": 40 })),
        call("close_tab", json!({})),
        call("select_tab", json!({ "tabId": 9 })),
        call("get_tabs", json!({ "ignored": 1 })),
        call("extract_content", json!({ "selector": "main" })),
        call(
            "click",
            json!({ "selector": "#b", "doubleClick": true, "tabId": 7 }),
        ),
        call("fill", json!({ "selector": "#i", "value": "v" })),
        call("select", json!({ "selector": "#s", "value": "x" })),
        call("hover", json!({ "selector": "#h" })),
        call(
            "press_key",
            json!({ "key": "a", "modifiers": { "ctrl": true } }),
        ),
        call(
            "scroll",
            json!({ "direction": "down", "amount": 300, "selector": null }),
        ),
        call(
            "drag",
            json!({ "sourceSelector": "#a", "targetSelector": "#b" }),
        ),
        call("wait_for", json!({ "text": "Done", "timeout": 500 })),
        call(
            "highlight",
            json!({ "selector": "#h", "color": "red", "duration": 10 }),
        ),
        call(
            "get_cookies",
            json!({ "domain": "example.com", "extra": true }),
        ),
        call(
            "set_cookies",
            json!({ "name": "n", "value": "v", "url": "https://example.com", "domain": "example.com", "path": "/", "secure": true, "httpOnly": false }),
        ),
        call(
            "get_storage",
            json!({ "storageType": "session", "key": "k" }),
        ),
        call("set_storage", json!({ "key": "k", "value": "v" })),
        call("get_console", json!({ "level": "error", "clear": true })),
        call("get_network", json!({ "filter": "api" })),
        call("handle_dialog", json!({ "action": "accept", "text": "ok" })),
        call(
            "observe",
            json!({ "tabId": 7, "url": "https://bank.example/", "selector": "#status", "extra": "kept" }),
        ),
        call("screenshot", json!({ "tabId": 7 })),
        with_ctx(call("screenshot", json!({})), space.clone()),
        json!({ "tool": "#env", "fail": { "click": "No element matches #missing" } }),
        call("click", json!({ "selector": "#missing" })),
        with_ctx(call("get_tabs", json!({})), json!({ "user": OTHER_USER })),
        call("evaluate", json!({ "expression": "1 + 1" })),
        fill(json!(7), "bank"),
        json!({ "tool": "#connect", "info": info }),
        fill(json!("7"), "bank"),
        with_ctx(fill(json!(7), "bank"), space.clone()),
        json!({ "tool": "#connect", "info": { "userId": USER, "capabilities": ["fill_login"] } }),
        fill(json!(7), "bank"),
        json!({ "tool": "#connect", "info": { "userId": USER, "browserId": "b1", "capabilities": [] } }),
        fill(json!(7), "bank"),
        json!({ "tool": "#connect", "info": { "userId": "other", "browserId": "b1", "capabilities": ["fill_login"] } }),
        with_ctx(fill(json!(7), "bank"), json!({ "user": "other" })),
        json!({ "tool": "#connect", "info": info }),
        fill(json!(99), "bank"),
        json!({ "tool": "#env", "logins": login, "retained": [41] }),
        fill(json!(7), "nope"),
        json!({ "tool": "#env", "logins": login, "filled": false, "retained": [41] }),
        fill(json!(7), "bank"),
        json!({ "tool": "#env", "logins": login, "retained": [41] }),
        fill(json!(7), "bank"),
        call("extract_content", json!({})),
        call("evaluate", json!({ "expression": "document.cookie" })),
        call("get_cookies", json!({ "domain": "bank.example" })),
        call("screenshot", json!({})),
        call("navigate", json!({ "url": "javascript:alert(1)" })),
        call("navigate", json!({ "url": "HTTPS://bank.example/x" })),
        with_ctx(call("get_tabs", json!({})), json!({ "workspace": "w2" })),
        with_ctx(call("get_tabs", json!({})), space.clone()),
        json!({ "tool": "#env", "logins": login, "fail": { "click": "No element matches #u with alice" }, "retained": [41] }),
        call("click", json!({ "selector": "#u" })),
        json!({ "tool": "#connect", "info": { "loginProtected": true } }),
        call("get_tabs", json!({})),
        json!({ "tool": "#connect", "info": { "userId": USER, "browserId": "b2", "loginProtected": true, "loginWorkspaceId": "w1" } }),
        with_ctx(call("get_tabs", json!({})), json!({ "workspace": "w1" })),
        call("get_tabs", json!({})),
        json!({ "tool": "#connect", "info": info }),
        call("navigate", json!({ "url": "about:blank" })),
        json!({ "tool": "#close-agent-tabs", "agent": "agent-1" }),
        json!({ "tool": "#close-agent-tabs", "agent": "agent-1" }),
        json!({ "tool": "#disconnect" }),
        call("get_tabs", json!({})),
        json!({ "tool": "#log" }),
    ]
}

fn uuid_free(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find(".octipus/media/screenshots/") {
        let start = i + ".octipus/media/screenshots/".len();
        out.push_str(&rest[..start]);
        out.push_str("<uuid>");
        rest = &rest[(start + 36).min(rest.len())..];
    }
    out.push_str(rest);
    out
}

fn normalize(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(uuid_free(s)),
        Value::Array(a) => Value::Array(a.iter().map(normalize).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| match (k.as_str(), x) {
                    ("__showModel", Value::Array(a)) => (k.clone(), json!(a.iter().map(|m| json!({ "kind": m["kind"], "mimeType": m["mimeType"], "source": m["source"] })).collect::<Vec<_>>())),
                    _ => (k.clone(), normalize(x)),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn node(ops: &[Value], dir: &Path) -> Value {
    let root = node_reference();
    let ops_file = dir.join("ext-ops.json");
    let out_file = dir.join("ext-node.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/browser-ext.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.join("home"))
        .env("TMPDIR", std::env::temp_dir())
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", dir.join("ws-node"))
        .env("BROWSER_EXT_OPS", &ops_file)
        .env("BROWSER_EXT_OUT", &out_file)
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .output()
        .expect("the repository's node_modules (vitest) is required");
    assert!(
        out.status.success(),
        "browser-ext peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    normalize(&serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap())
}

fn rust(ops: &[Value], dir: &Path) -> Value {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let host = Host::default();
    host.0.lock().unwrap().next_tab = 40;
    host.0.lock().unwrap().filled = true;
    let bridge = Arc::new(BrowserBridge::default());
    let workspace = WorkspaceConfig {
        root_path: dir.join("ws-rust").to_string_lossy().into_owned(),
        additional_paths: Vec::new(),
        session_folders: true,
    };
    let group = Arc::new(BrowserExt::new(bridge.clone(), host.clone(), workspace));
    let mut answers = Vec::new();
    for op in ops {
        let tool = op["tool"].as_str().unwrap();
        match tool {
            "#manifest" => answers.push(Value::Array(
                group
                    .handlers()
                    .iter()
                    .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action }))
                    .collect(),
            )),
            "#connect" => {
                connect(&bridge, &host, op["info"].as_object().cloned().unwrap_or_default(), &rt);
                answers.push(json!({ "connected": true }));
            }
            "#disconnect" => {
                bridge.handle_disconnect();
                answers.push(json!({ "connected": false }));
            }
            "#env" => {
                let mut env = host.0.lock().unwrap();
                env.logins = op["logins"].as_object().cloned().unwrap_or_default();
                env.filled = op["filled"].as_bool().unwrap_or(true);
                env.fail = op["fail"].as_object().cloned().unwrap_or_default();
                env.retained = op["retained"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
                answers.push(json!({ "env": true }));
            }
            "#close-agent-tabs" => {
                let (g, agent) = (group.clone(), op["agent"].as_str().unwrap().to_owned());
                rt.block_on(async move { g.close_agent_tabs(&agent).await });
                answers.push(json!({ "closed": true }));
            }
            "#log" => {
                let mut env = host.0.lock().unwrap();
                answers.push(json!({ "log": std::mem::take(&mut env.log), "diag": std::mem::take(&mut env.diag) }));
            }
            _ => {
                let action = group.handlers().iter().find(|h| h.name == tool).unwrap().permission_action;
                let c = &op["ctx"];
                let ctx = ToolContext {
                    agent_id: "agent-1".into(),
                    user_id: c["user"].as_str().unwrap_or(USER).into(),
                    session_id: "s1".into(),
                    role: "general".into(),
                    workspace_id: c["workspace"].as_str().map(str::to_owned),
                    in_space: c["space"].as_bool().unwrap_or(false),
                    ..ToolContext::default()
                };
                let args = op["args"].as_object().cloned().unwrap_or_default();
                let (g, name) = (group.clone(), tool.to_owned());
                let result = rt.block_on(async move {
                    tokio::task::spawn_blocking(move || g.run(&name, &args, &ctx)).await.unwrap()
                });
                answers.push(match result {
                    Ok(v) => json!({ "action": action, "result": v }),
                    Err(e) => json!({ "action": action, "error": e.message() }),
                });
            }
        }
    }
    normalize(&Value::Array(answers))
}

fn assert_same(ops: &[Value], want: &Value, got: &Value) {
    let (want, got) = (want.as_array().unwrap(), got.as_array().unwrap());
    assert_eq!(want.len(), got.len(), "answer count");
    let diffs: Vec<String> = want
        .iter()
        .zip(got)
        .enumerate()
        .filter(|(_, (w, g))| w != g)
        .map(|(i, (w, g))| format!("#{i} {}\n  node: {w}\n  rust: {g}", ops[i]))
        .collect();
    assert!(
        diffs.is_empty(),
        "{} differences:\n{}",
        diffs.len(),
        diffs.join("\n")
    );
}

#[test]
fn rust_matches_node() {
    let dir = tempfile::tempdir().unwrap();
    let ops = ops();
    let want = node(&ops, dir.path());
    if std::env::var_os("RECORD_BROWSER_EXT_FIXTURE").is_some() {
        std::fs::write(
            recorded_path(),
            serde_json::to_string_pretty(&want).unwrap() + "\n",
        )
        .unwrap();
    }
    assert_same(&ops, &want, &rust(&ops, dir.path()));
}

#[test]
fn rust_matches_the_recorded_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let ops = ops();
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(recorded_path()).unwrap()).unwrap();
    assert_same(&ops, &want, &rust(&ops, dir.path()));
}

/// The bridge's own failures: no connection, a timeout, a reconnect and a
/// disconnect reject what is pending, with Node's texts.
#[test]
fn bridge_rejects_like_node() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let bridge = Arc::new(BrowserBridge::default());
    let send = |b: &Arc<BrowserBridge>, ms: u64| {
        let b = b.clone();
        rt.spawn(async move {
            b.send_command("click", json!({}), Duration::from_millis(ms))
                .await
        })
    };
    assert_eq!(
        rt.block_on(send(&bridge, 50)).unwrap().unwrap_err(),
        "Browser extension is not connected. Open Chromium with Octipus extension installed."
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    bridge.register_connection(tx, Map::new());
    assert_eq!(
        rt.block_on(send(&bridge, 50)).unwrap().unwrap_err(),
        "Browser command \"click\" timed out after 50ms"
    );
    assert_eq!(bridge.status().pending_commands, 0);
    let pending = send(&bridge, 5_000);
    while bridge.status().pending_commands == 0 {
        std::thread::yield_now();
    }
    let (tx2, _rx2) = mpsc::unbounded_channel();
    bridge.register_connection(tx2, Map::new());
    assert_eq!(
        rt.block_on(pending).unwrap().unwrap_err(),
        "Browser extension reconnected"
    );
    let pending = send(&bridge, 5_000);
    while bridge.status().pending_commands == 0 {
        std::thread::yield_now();
    }
    bridge.handle_disconnect();
    assert_eq!(
        rt.block_on(pending).unwrap().unwrap_err(),
        "Browser extension disconnected"
    );
    assert!(!bridge.status().connected);
}
