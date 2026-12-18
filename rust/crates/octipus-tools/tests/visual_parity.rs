//! Visual parity: the same calls run through Node's `VisualTool`
//! (`VisualAnalyzer`, `ScreenshotCapture` on Playwright, the egress proxy,
//! the browser bridge and `resolveMedia('see')`; tests/visual-peer.test.ts
//! under vitest) and through `octipus_tools::Visual` (the `browser` group's
//! Chromium, the native egress proxy, `BrowserBridge`, `resolve_see`), each
//! against a fresh fixture server (tests/browser-fixture.py) and the same
//! Chromium binary. The fake vision provider is the completion both sides
//! ask: it records every request and answers the op's scripted replies. A
//! fake extension answers on the bridge after `#connect`.
//!
//! Compared: results and errors, the completion requests (model, messages,
//! temperature), the extension's commands, and the requests that reached the
//! fixture (`#log`). Normalized on both sides: the fixture port (`{P}`),
//! each image data URL to its type, pixel size and dominant RGB colour (two launches render to
//! different bytes), and errors to their first line (Playwright appends a
//! call log). `fixtures/visual.json` is Node's side, recorded with
//! `RECORD_VISUAL_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! Both checks need a Chromium (`OCTIPUS_TEST_CHROMIUM`, else the newest in
//! Playwright's cache) and `python3`; the live one the repository's
//! `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::format_push_string
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use octipus_models::image_lane::ModelRow;
use octipus_models::ssrf::{is_private_ip, system_resolve};
use octipus_models::vision::{LiteLlmProxy, VisionHost, VisionUsage};
use octipus_tools::browser::{BrowserHost, SavedLogin};
use octipus_tools::browser_ext::BrowserBridge;
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::visual::VisualHost;
use octipus_tools::{
    Browser, BrowserConfig, ToolContext, ToolGroup, Visual, WorkspaceConfig, call,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

const USER: &str = "11111111-2222-3333-4444-555555555555";
// The cleanup assertion inspects all Chromium children of this test process.
// Another scenario must not be capturing when that assertion runs.
static SERIAL: Mutex<()> = Mutex::new(());
const HOST_RULES: &str = "--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1";
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAB4AAAAUCAIAAAAVyRqTAAAACXBIWXMAAAPoAAAD6AG1e1JrAAAAKElEQVQ4jWNgWMVAK8QwajTDaIAwjKaQVaNZhmG0DGEYLVRXDalaBgCsNI6A9GegowAAAABJRU5ErkJggg==";
const HOSTS: &[(&str, &str)] = &[
    ("site.test", "127.0.0.1"),
    ("other.test", "127.0.0.1"),
    ("denied.test", "127.0.0.1"),
    ("rebind.test", "127.0.0.1"),
    ("private.test", "127.0.0.2"),
];

fn recorded_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/visual.json")
}

/// `OCTIPUS_TEST_CHROMIUM`, else the newest `chromium-*` in Playwright's cache.
fn chromium() -> PathBuf {
    if let Some(p) = std::env::var_os("OCTIPUS_TEST_CHROMIUM") {
        return p.into();
    }
    let cache = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache/ms-playwright"),
        PathBuf::from,
    );
    let mut found: Vec<PathBuf> = std::fs::read_dir(&cache)
        .expect(
            "a Chromium is required: set OCTIPUS_TEST_CHROMIUM or install Playwright's chromium",
        )
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("chromium-"))
        })
        .map(|p| p.join("chrome-linux64/chrome"))
        .filter(|p| p.exists())
        .collect();
    found.sort();
    found.pop().expect("no Chromium in Playwright's cache")
}

/// The fixture pages; killed when dropped.
struct Fixture {
    child: Child,
    port: u16,
}

impl Fixture {
    fn start() -> Self {
        let mut child = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/browser-fixture.py"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3 is required");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line.trim().parse().expect("the fixture prints its port");
        Self { child, port }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
struct HostState {
    env: Value,
    replies: VecDeque<Value>,
    calls: Vec<Value>,
    ext: Vec<Value>,
}

/// DNS, the registry's rows, and the fake vision provider.
#[derive(Clone, Default)]
struct Host(Arc<Mutex<HostState>>);

fn private_ip(ip: IpAddr) -> bool {
    ip != IpAddr::from([127, 0, 0, 1]) && is_private_ip(ip)
}

impl BrowserHost for Host {
    async fn resolve(&self, host: String) -> std::io::Result<Vec<IpAddr>> {
        match HOSTS.iter().find(|(h, _)| *h == host) {
            Some((_, ip)) => Ok(vec![ip.parse().unwrap()]),
            None => system_resolve(host).await,
        }
    }
    fn private_ip(&self) -> fn(IpAddr) -> bool {
        private_ip
    }
    async fn login(
        &self,
        _ctx: &ToolContext,
        _name: &str,
        _origin: &str,
    ) -> Result<Option<SavedLogin>, String> {
        Ok(None)
    }
    async fn decision_model_bound(&self) -> bool {
        false
    }
    async fn decide_page_state(&self, _state: Value, _questions: Value) -> Option<Value> {
        None
    }
}

fn model_row(v: &Value) -> Option<ModelRow> {
    let s = |k: &str| v[k].as_str().map(str::to_owned);
    v.is_object().then(|| ModelRow {
        id: s("id").unwrap_or_default(),
        name: s("name").unwrap_or_default(),
        provider: s("provider").unwrap_or_default(),
        model_id: s("modelId").unwrap_or_default(),
        supports_vision: v["supportsVision"].as_bool().unwrap_or(false),
        endpoint: None,
        api_key_ref: None,
        topics: v["topics"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(Into::into))
                    .collect()
            })
            .unwrap_or_default(),
        topic_roles: v["topicRoles"].as_object().cloned(),
        metadata: v["metadata"].clone(),
        owner_user_id: None,
    })
}

impl VisionHost for Host {
    async fn topic_row(&self, lane: &str) -> Option<ModelRow> {
        model_row(&self.0.lock().unwrap().env["topics"][lane])
    }
    async fn default_row(&self) -> Option<ModelRow> {
        model_row(&self.0.lock().unwrap().env["default"])
    }
    async fn local_row_instead(
        &self,
        _row: &ModelRow,
        _session_id: Option<&str>,
        _user_id: Option<&str>,
    ) -> Result<Option<ModelRow>, String> {
        match self.0.lock().unwrap().env["localError"].as_str() {
            Some(e) => Err(e.into()),
            None => Ok(None),
        }
    }
    async fn assert_may_leave(&self, _row: &ModelRow, _s: Option<&str>) -> Result<(), String> {
        Ok(())
    }
    async fn secret(&self, _name: &str) -> Option<String> {
        None
    }
    fn env(&self, _name: &str) -> Option<String> {
        None
    }
    fn ollama_url(&self) -> Option<String> {
        None
    }
    fn litellm(&self) -> LiteLlmProxy {
        LiteLlmProxy {
            url: "http://127.0.0.1:9".into(),
            api_key: None,
            timeout: Duration::from_secs(1),
            max_retries: 0,
        }
    }
    async fn record_usage(&self, _record: VisionUsage) {}
}

impl VisualHost for Host {
    async fn complete(
        &self,
        model: &str,
        messages: Value,
        temperature: f64,
    ) -> Result<Option<String>, String> {
        let mut s = self.0.lock().unwrap();
        s.calls
            .push(json!({ "model": model, "messages": messages, "temperature": temperature }));
        let reply = s.replies.pop_front().unwrap_or(Value::Null);
        if let Some(e) = reply["error"].as_str() {
            return Err(e.into());
        }
        Ok(reply["content"].as_str().map(str::to_owned))
    }
}

/// Exact-host rules, then the default (as in `tests/browser_parity.rs`).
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
    fn require_enforcement(&self) -> bool {
        self.0["requireEnforcement"] == true
    }
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let s = |p: &str| format!("http://site.test:{{P}}{p}");
    let analyze = |url: String| op("analyze_page", json!({ "url": url }));
    let eyes = json!({ "name": "eyes", "provider": "openai", "modelId": "gpt-4o", "supportsVision": true, "topics": ["vision"] });
    let env = |replies: Value| json!({ "tool": "#env", "env": { "topics": { "vision": eyes }, "replies": replies } });
    let full = json!({
        "description": "A fixture page", "elements": [{ "selector": "#btn", "description": "button", "purpose": "press", "state": "normal" }],
        "issues": [], "suggestions": ["more contrast"], "accessibility": { "score": 90, "issues": [] },
    });
    let log = || json!({ "tool": "#log" });
    vec![
        json!({ "tool": "#manifest" }),
        json!({ "tool": "#session" }),
        env(json!([
            { "content": format!("Here:\n```json\n{full}\n```\nDone.") },
            { "content": format!("Sure. {full} Hope that helps.") },
            { "content": "not json at all" },
            { "content": "null" },
            { "content": "[\"a\", \"b\"]" },
            { "content": "" },
            { "content": "```json\n```" },
            { "content": "{\"url\": \"overridden\", \"width\": 1}" },
            { "error": "provider down" },
        ])),
        analyze(s("/")),
        op(
            "analyze_page",
            json!({ "url": s("/"), "fullPage": true, "context": "check the button" }),
        ),
        analyze(s("/page2")),
        analyze(s("/page2")),
        analyze(s("/page2")),
        analyze(s("/page2")),
        analyze(s("/page2")),
        analyze(s("/page2")),
        analyze(s("/page2")),
        log(),
        env(json!([
            { "content": "{\"similarity\": 80, \"differences\": [], \"summary\": \"close\"}" },
            { "content": "null" },
            { "content": "garbage" },
        ])),
        op(
            "compare_pages",
            json!({ "urlA": s("/"), "urlB": s("/page2") }),
        ),
        op(
            "compare_pages",
            json!({ "urlA": s("/"), "urlB": s("/page2"), "browserType": "chromium" }),
        ),
        op(
            "compare_pages",
            json!({ "urlA": s("/page2"), "urlB": s("/page2") }),
        ),
        log(),
        // A request still in flight after the load: captured once it is done.
        env(json!([{ "content": "{\"late\": 1}" }, { "content": "{\"late\": 2}" }])),
        analyze(s("/late")),
        op(
            "compare_pages",
            json!({ "urlA": s("/late"), "urlB": s("/") }),
        ),
        log(),
        // Required arguments, then no model that can read images.
        op("analyze_page", json!({})),
        op("compare_pages", json!({ "urlA": s("/") })),
        json!({ "tool": "#env", "env": {} }),
        analyze(s("/")),
        json!({ "tool": "#env", "env": { "default": { "id": "row-cli", "name": "cli", "provider": "cli", "modelId": "claude", "supportsVision": true } } }),
        analyze(s("/")),
        json!({ "tool": "#env", "env": { "topics": { "vision": eyes }, "localError": "Protection level 4 keeps this local." } }),
        analyze(s("/")),
        json!({ "tool": "#env", "env": { "default": { "id": "row-def", "name": "def", "provider": "openai", "modelId": "gpt-def", "supportsVision": true }, "replies": [{ "content": "{\"ok\": true}" }] } }),
        analyze(s("/page2")),
        log(),
        // The SSRF guard refuses before anything is opened; every URL first.
        env(json!([{ "content": "{}" }])),
        analyze("http://localhost:{P}/".into()),
        analyze("file:///etc/passwd".into()),
        analyze("not a url".into()),
        analyze("http://10.0.0.1/".into()),
        analyze("http://private.test:{P}/".into()),
        analyze("http://0x7f000001/".into()),
        op(
            "compare_pages",
            json!({ "urlA": s("/"), "urlB": "http://private.test:{P}/" }),
        ),
        log(),
        // ScreenshotCapture does not check where the page was served from.
        analyze("http://rebind.test:{P}/page2".into()),
        log(),
        // Under the operator's egress policy: named hosts judged first, the
        // page's traffic through the egress proxy.
        json!({ "tool": "#session", "policy": { "rules": [{ "action": "deny", "host": "denied.test" }] } }),
        env(json!([{ "content": "{\"ok\": 1}" }, { "content": "{\"ok\": 2}" }])),
        analyze("http://denied.test:{P}/".into()),
        op(
            "compare_pages",
            json!({ "urlA": s("/"), "urlB": "http://denied.test:{P}/" }),
        ),
        analyze(s("/redirect?to=http://denied.test:{P}/page2")),
        analyze(s("/?img=http://denied.test:{P}/pixel.png")),
        analyze(s("/redirect?to=/page2")),
        log(),
        json!({ "tool": "#session", "policy": { "default": "deny", "rules": [{ "action": "allow", "host": "site.test" }] } }),
        analyze("http://other.test:{P}/".into()),
        analyze(s("/redirect?to=http://other.test:{P}/")),
        log(),
        // No Chromium: the browser extension captures, when connected.
        json!({ "tool": "#session", "missing": true }),
        env(json!([{ "content": "{\"seen\": \"ext\"}" }, { "content": "{\"similarity\": 100}" }])),
        analyze(s("/")),
        json!({ "tool": "#connect" }),
        analyze(s("/")),
        op(
            "compare_pages",
            json!({ "urlA": s("/"), "urlB": s("/page2") }),
        ),
        analyze("http://private.test:{P}/".into()),
        // A policy that must be enforced refuses the extension.
        json!({ "tool": "#session", "missing": true, "policy": { "requireEnforcement": true, "rules": [{ "action": "deny", "host": "denied.test" }] } }),
        env(json!([{ "content": "{}" }])),
        analyze("http://denied.test:{P}/".into()),
        analyze(s("/")),
        json!({ "tool": "#session", "missing": true, "policy": { "rules": [{ "action": "deny", "host": "denied.test" }] } }),
        analyze(s("/page2")),
        json!({ "tool": "#disconnect" }),
        analyze(s("/page2")),
        log(),
    ]
}

/// `{P}` in a value.
fn fill(v: &Value, port: u16) -> Value {
    serde_json::from_str(&v.to_string().replace("{P}", &port.to_string())).unwrap()
}

/// The pixel size of a PNG and its most frequent colour: what was rendered,
/// not the bytes (two launches encode differently).
// ponytail: the dominant colour only; anti-aliased text may differ between
// launches. Compare a coarse pixel grid if that proves too weak.
fn png_size(bytes: &[u8]) -> String {
    let Ok(img) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) else {
        return format!("not a png ({} bytes)", bytes.len());
    };
    let img = img.to_rgb8();
    let mut counts = std::collections::HashMap::<[u8; 3], u32>::new();
    for p in img.pixels() {
        *counts.entry(p.0).or_default() += 1;
    }
    let [r, g, b] = counts
        .into_iter()
        .max_by_key(|&(c, n)| (n, c))
        .map(|(c, _)| c)
        .unwrap_or_default();
    format!("{}x{} #{r:02x}{g:02x}{b:02x}", img.width(), img.height())
}

/// Each `data:<type>;base64,<b64>` as `<type WxH>`.
fn images(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("data:image/") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 5..];
        let semi = tail.find(";base64,").unwrap();
        let ty = &tail[..semi];
        let b64 = &tail[semi + 8..];
        let end = b64
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '='))
            .unwrap_or(b64.len());
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&b64[..end])
            .unwrap();
        out.push_str(&format!("<{ty} {}>", png_size(&bytes)));
        rest = &b64[end..];
    }
    out.push_str(rest);
    out
}

fn normalize(v: &Value, port: u16) -> Value {
    match v {
        Value::String(s) => Value::String(images(s).replace(&port.to_string(), "{P}")),
        Value::Array(a) => {
            let items: Vec<Value> = a.iter().map(|x| normalize(x, port)).collect();
            Value::Array(items)
        }
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, x) in o {
                let n = if k == "error" {
                    let first = x.as_str().unwrap().lines().next().unwrap_or_default();
                    normalize(&json!(first), port)
                } else if k == "log" {
                    // Chromium asks for the favicon on its own schedule.
                    let mut entries: Vec<Value> = x
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|e| e["path"] != "/favicon.ico")
                        .map(|e| normalize(e, port))
                        .collect();
                    entries.sort_by_key(Value::to_string);
                    Value::Array(entries)
                } else {
                    normalize(x, port)
                };
                out.insert(k.clone(), n);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn node(ops: &[Value], dir: &Path) -> Value {
    let fixture = Fixture::start();
    let root = node_reference();
    let ops_file = dir.join("ops.json");
    let out_file = dir.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/visual.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.join("home"))
        .env("TMPDIR", std::env::temp_dir())
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", dir.join("ws-node"))
        .env("CHROMIUM", chromium())
        .env("FIXTURE_PORT", fixture.port.to_string())
        .env("VISUAL_OPS", &ops_file)
        .env("VISUAL_OUT", &out_file)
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
        "visual peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    normalize(&raw, fixture.port)
}

/// Registers a fake extension on `bridge` (the Node peer's rules).
fn connect(bridge: &Arc<BrowserBridge>, host: &Host, rt: &tokio::runtime::Runtime) {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    bridge.register_connection(tx, Map::new());
    let (bridge, host) = (bridge.clone(), host.clone());
    rt.spawn(async move {
        while let Some(frame) = rx.recv().await {
            let f: Value = serde_json::from_str(&frame).unwrap();
            let command = f["command"].as_str().unwrap().to_owned();
            host.0
                .lock()
                .unwrap()
                .ext
                .push(json!({ "command": command, "params": f["params"] }));
            let result = if command == "screenshot" {
                json!({ "image": format!("data:image/png;base64,{PNG}"), "tabId": 7, "url": "https://ext.example/", "title": "Ext" })
            } else {
                json!({ "ok": true })
            };
            bridge.handle_result(f["id"].as_str().unwrap(), result, None);
        }
    });
}

fn rust(ops: &[Value], dir: &Path) -> Value {
    let fixture = Fixture::start();
    let port = fixture.port;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let config = |chromium: PathBuf| BrowserConfig {
        chromium,
        args: vec![HOST_RULES.into()],
        idle: octipus_tools::browser::BROWSER_IDLE,
        workspace: WorkspaceConfig {
            root_path: dir.join("ws-rust").to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
    };
    let host = Host::default();
    let bridge = Arc::new(BrowserBridge::default());
    let mut browser: Option<Arc<Browser<Host>>> = None;
    let mut visual: Option<Arc<Visual<Host, Host>>> = None;
    let mut answers = Vec::new();
    for op in ops {
        let tool = op["tool"].as_str().unwrap();
        match tool {
            "#manifest" => {
                let b = Arc::new(Browser::new(config(chromium()), host.clone()));
                let v = Visual::new(b, bridge.clone(), host.clone());
                answers.push(Value::Array(
                    v.handlers()
                        .iter()
                        .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action }))
                        .collect(),
                ));
            }
            "#session" => {
                if let Some(old) = browser.take() {
                    rt.block_on(old.shutdown());
                }
                let path = if op["missing"] == true {
                    PathBuf::from("/missing/chrome")
                } else {
                    chromium()
                };
                let b = Arc::new(Browser::new(config(path), host.clone()));
                let mut v = Visual::new(b.clone(), bridge.clone(), host.clone());
                if let Some(policy) = op.get("policy") {
                    v = v.with_egress(Arc::new(TestPolicy(policy.clone())));
                }
                browser = Some(b);
                visual = Some(Arc::new(v));
                answers.push(json!({ "session": true }));
            }
            "#env" => {
                let mut s = host.0.lock().unwrap();
                s.env = op["env"].clone();
                s.replies = op["env"]["replies"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into();
                answers.push(json!({ "env": true }));
            }
            "#connect" => {
                connect(&bridge, &host, &rt);
                answers.push(json!({ "connected": true }));
            }
            "#disconnect" => {
                bridge.handle_disconnect();
                answers.push(json!({ "connected": false }));
            }
            "#log" => {
                let log: Value = rt.block_on(async {
                    reqwest::get(format!("http://127.0.0.1:{port}/__log"))
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap()
                });
                answers.push(json!({ "log": log }));
            }
            _ => {
                let v = visual.clone().expect("a #session first");
                let action = v
                    .handlers()
                    .iter()
                    .find(|h| h.name == tool)
                    .unwrap()
                    .permission_action;
                let ctx = ToolContext {
                    agent_id: "agent-1".into(),
                    user_id: USER.into(),
                    session_id: "s1".into(),
                    role: "general".into(),
                    ..ToolContext::default()
                };
                let args = fill(&op["args"], port).as_object().cloned().unwrap();
                let name = tool.to_owned();
                let result = rt.block_on(async move {
                    tokio::task::spawn_blocking(move || call(&*v, &name, &args, &ctx))
                        .await
                        .unwrap()
                });
                let mut answer = json!({ "action": action });
                match result {
                    Ok(r) => answer["result"] = r,
                    Err(e) => answer["error"] = json!(e.message()),
                }
                let mut s = host.0.lock().unwrap();
                answer["calls"] = Value::Array(std::mem::take(&mut s.calls));
                answer["ext"] = Value::Array(std::mem::take(&mut s.ext));
                answers.push(answer);
            }
        }
    }
    if let Some(old) = browser.take() {
        rt.block_on(old.shutdown());
    }
    normalize(&Value::Array(answers), port)
}

/// This process's Chromium children with an `octipus-chromium-` profile.
fn leftover() -> Vec<String> {
    let me = std::process::id().to_string();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(Result::ok)
        .filter_map(|e| {
            let pid = e.file_name().to_str()?.to_owned();
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let f: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
            (f.first() != Some(&"Z") && f.get(1) == Some(&me.as_str())).then_some(())?;
            let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
            let line = String::from_utf8_lossy(&cmd).replace('\0', " ");
            line.contains("octipus-chromium-")
                .then(|| format!("{pid} {line}"))
        })
        .collect()
}

/// The late page was captured after its request: red, on both sides.
fn assert_late_captured(want: &Value, got: &Value) {
    for side in [want, got] {
        assert!(
            side.to_string().contains("<image/png 1920x1080 #ff0000>"),
            "the late page was captured before its request finished"
        );
    }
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
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let ops = ops();
    let want = node(&ops, dir.path());
    if std::env::var_os("RECORD_VISUAL_FIXTURE").is_some() {
        std::fs::write(
            recorded_path(),
            serde_json::to_string_pretty(&want).unwrap() + "\n",
        )
        .unwrap();
    }
    let got = rust(&ops, dir.path());
    assert_late_captured(&want, &got);
    assert_same(&ops, &want, &got);
    assert!(leftover().is_empty(), "{:?}", leftover());
}

/// A compare must judge both URLs before opening either one, including when
/// Chromium is absent. Assert side effects as well as equality: a peer bug
/// must not make two unsafe implementations appear conformant.
#[test]
fn preflight_refusals_never_navigate_or_call_the_provider() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let public = "http://site.test:{P}/";
    let private = "http://private.test:{P}/";
    let mut ops = vec![
        json!({ "tool": "#session", "missing": true }),
        json!({ "tool": "#env", "env": { "topics": { "vision": {
            "name": "eyes", "provider": "openai", "modelId": "gpt-4o",
            "supportsVision": true, "topics": ["vision"]
        } } } }),
        json!({ "tool": "#connect" }),
    ];
    for (a, b) in [(public, private), (private, public)] {
        ops.push(op("compare_pages", json!({ "urlA": a, "urlB": b })));
    }
    // Null, missing, and empty values exercise distinct boundary paths.
    ops.extend([
        op("compare_pages", json!({})),
        op("compare_pages", json!({ "urlA": null, "urlB": public })),
        op("analyze_page", json!({ "url": "" })),
        op("compare_pages", json!({ "urlA": public, "urlB": "" })),
        json!({ "tool": "#session", "missing": true, "policy": {
            "requireEnforcement": true,
            "rules": [{ "action": "allow", "host": "site.test" }]
        } }),
        op("compare_pages", json!({ "urlA": public, "urlB": public })),
        json!({ "tool": "#disconnect" }),
        op("analyze_page", json!({ "url": public })),
        json!({ "tool": "#log" }),
    ]);
    let want = node(&ops, dir.path());
    let got = rust(&ops, dir.path());
    assert_same(&ops, &want, &got);
    let answers = got.as_array().unwrap();
    for (i, operation) in ops.iter().enumerate() {
        if operation["tool"].as_str().unwrap().starts_with('#') {
            continue;
        }
        assert_eq!(answers[i]["calls"], json!([]), "provider called at {i}");
        assert_eq!(answers[i]["ext"], json!([]), "extension called at {i}");
        assert!(
            answers[i].get("error").is_some() || answers[i]["result"].get("error").is_some(),
            "expected refusal at {i}: {}",
            answers[i]
        );
    }
    assert_eq!(answers.last().unwrap()["log"], json!([]));
    for i in [10, 12] {
        assert!(
            answers[i]["error"]
                .as_str()
                .unwrap()
                .contains("requireEnforcement")
        );
    }
    assert!(leftover().is_empty(), "{:?}", leftover());
}

/// URL policy and SSRF checks precede the extension enforcement refusal.
/// A denied second URL must not navigate the first, even with a connected bridge.
#[test]
fn compare_refusal_precedence_matches_node_without_side_effects() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let public = "http://site.test:{P}/";
    let denied = "http://denied.test:{P}/";
    let private = "http://private.test:{P}/";
    let mut ops = vec![
        json!({ "tool": "#session", "missing": true, "policy": {
            "requireEnforcement": true,
            "rules": [{ "action": "deny", "host": "denied.test" }]
        } }),
        json!({ "tool": "#connect" }),
        json!({ "tool": "#env", "env": { "topics": { "vision": {
            "name": "eyes", "provider": "openai", "modelId": "gpt-4o",
            "supportsVision": true, "topics": ["vision"]
        } } } }),
    ];
    for (a, b) in [
        (denied, public),
        (public, denied),
        (private, denied),
        (denied, private),
        (public, public),
    ] {
        ops.push(op("compare_pages", json!({ "urlA": a, "urlB": b })));
    }
    ops.push(json!({ "tool": "#log" }));
    let start = std::time::Instant::now();
    let want = node(&ops, dir.path());
    let node_time = start.elapsed();
    let start = std::time::Instant::now();
    let got = rust(&ops, dir.path());
    eprintln!(
        "visual refusal benchmark (5 isolated preflights): node={node_time:?}, rust={:?}",
        start.elapsed()
    );
    assert_same(&ops, &want, &got);
    for (i, expected) in [
        (3, "denied.test"),
        (4, "denied.test"),
        (5, "URL blocked:"),
        (6, "denied.test"),
        (7, "requireEnforcement"),
    ] {
        assert!(
            got[i]["error"].as_str().unwrap().contains(expected),
            "wrong refusal at {i}: {}",
            got[i]
        );
        assert_eq!(got[i]["calls"], json!([]), "provider called at {i}");
        assert_eq!(got[i]["ext"], json!([]), "extension called at {i}");
    }
    assert_eq!(got[8]["log"], json!([]));
    assert!(leftover().is_empty(), "{:?}", leftover());
}

/// Malformed/primitive provider answers and provider failures must retain
/// Node's fallback shape after a successful extension capture.
#[test]
fn extension_provider_boundaries_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let public = "http://site.test:{P}/";
    let replies = json!([
        {}, { "content": "false" }, { "content": "0" },
        { "content": "[1,2]" }, { "error": "vision unavailable" }
    ]);
    let mut ops = vec![
        json!({ "tool": "#session", "missing": true }),
        json!({ "tool": "#connect" }),
        json!({ "tool": "#env", "env": { "topics": { "vision": {
            "name": "eyes", "provider": "openai", "modelId": "gpt-4o",
            "supportsVision": true, "topics": ["vision"]
        } }, "replies": replies } }),
    ];
    for _ in 0..5 {
        ops.push(op(
            "compare_pages",
            json!({ "urlA": public, "urlB": public }),
        ));
    }
    ops.push(json!({ "tool": "#log" }));
    let start = std::time::Instant::now();
    let want = node(&ops, dir.path());
    let node_time = start.elapsed();
    let start = std::time::Instant::now();
    let got = rust(&ops, dir.path());
    eprintln!(
        "visual compare boundary benchmark (5 calls, 10 captures): node={node_time:?}, rust={:?}",
        start.elapsed()
    );
    assert_same(&ops, &want, &got);
    for i in 3..6 {
        assert_eq!(got[i]["result"], json!({ "backend": "browser-ext" }));
    }
    assert_eq!(
        got[6]["result"],
        json!({ "backend": "browser-ext", "0": 1, "1": 2 })
    );
    assert_eq!(got[7]["error"], "vision unavailable");
    for i in 3..8 {
        assert_eq!(got[i]["calls"].as_array().unwrap().len(), 1);
        assert_eq!(got[i]["ext"].as_array().unwrap().len(), 4);
    }
    assert_eq!(got[8]["log"], json!([]));
    assert!(leftover().is_empty(), "{:?}", leftover());
}

#[test]
fn rust_matches_the_recorded_fixture() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let ops = ops();
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(recorded_path()).unwrap()).unwrap();
    let got = rust(&ops, dir.path());
    assert_late_captured(&want, &got);
    assert_same(&ops, &want, &got);
    assert!(leftover().is_empty(), "{:?}", leftover());
}

/// Navigation redirects, redirected fetches, and a delayed CORS failure all
/// settle before capture. Check each image, so an earlier red screenshot
/// cannot conceal a later premature capture of an equally sized white page.
#[test]
fn network_idle_redirects_and_failed_fetches_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let ops = vec![
        json!({ "tool": "#session" }),
        json!({ "tool": "#env", "env": { "topics": { "vision": {
            "name": "eyes", "provider": "openai", "modelId": "gpt-4o",
            "supportsVision": true, "topics": ["vision"]
        } }, "replies": [
            { "content": "{\"settled\":true}" },
            { "content": "{\"settled\":true}" },
            { "content": "{\"similarity\":0}" }
        ] } }),
        op(
            "analyze_page",
            json!({
                "url": "http://site.test:{P}/redirect?to=/late"
            }),
        ),
        op(
            "analyze_page",
            json!({
                "url": "http://site.test:{P}/late?fetch=/redirect%3Fto%3D/slow"
            }),
        ),
        op(
            "compare_pages",
            json!({
                "urlA": "http://site.test:{P}/late?fetch=http%3A%2F%2Fother.test:{P}%2Fslow",
                "urlB": "http://site.test:{P}/page2"
            }),
        ),
        json!({ "tool": "#log" }),
    ];
    let start = std::time::Instant::now();
    let want = node(&ops, dir.path());
    let node_time = start.elapsed();
    let start = std::time::Instant::now();
    let got = rust(&ops, dir.path());
    eprintln!(
        "visual network-idle benchmark (3 calls, 4 captures): node={node_time:?}, rust={:?}",
        start.elapsed()
    );
    assert_same(&ops, &want, &got);
    for side in [&want, &got] {
        for i in 2..5 {
            assert!(
                side[i].get("error").is_none(),
                "capture failed: {}",
                side[i]
            );
            assert_eq!(side[i]["calls"].as_array().unwrap().len(), 1);
            assert!(
                side[i]["calls"][0]["messages"][1]["content"]
                    .as_str()
                    .unwrap()
                    .contains("<image/png 1920x1080 #ff0000>"),
                "op {i} captured before the delayed fetch settled: {}",
                side[i]
            );
        }
        let log = side[5]["log"].as_array().unwrap();
        assert!(log.iter().any(|r| r["path"] == "/redirect?to=/slow"));
        assert!(
            log.iter()
                .any(|r| { r["path"] == "/slow" && r["host"] == "other.test:{P}" })
        );
    }
    assert!(leftover().is_empty(), "{:?}", leftover());
}
