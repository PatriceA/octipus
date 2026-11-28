//! Browser parity: the same calls run through Node's `BrowserTool`
//! (Playwright, the egress proxy, `keepToolImage`; tests/browser-peer.test.ts
//! under vitest) and through `octipus_tools::Browser` (chromiumoxide and the
//! native egress proxy), each against a fresh fixture server
//! (tests/browser-fixture.py on 127.0.0.1 and 127.0.0.2) and the same
//! Chromium binary. The answers (results, errors, page-state questions asked)
//! and the requests that reached the fixture must be equal.
//! `fixtures/browser.json` is Node's side, recorded with
//! `RECORD_BROWSER_FIXTURE=1`; it keeps the check alive once src/ is gone.
//! Both checks need a Chromium (`OCTIPUS_TEST_CHROMIUM`, else the newest in
//! Playwright's cache) and `python3`; the live one the repository's
//! `node_modules`.
//!
//! Normalized on both sides: the fixture port (`{P}`), page ids
//! (`{page:N}`), generated file names (`<uuid>`), image and PDF bytes and
//! sizes (two launches render to different bytes), errors to their first
//! line (Playwright appends a call log), and the fixture log without the
//! favicon requests Chromium makes on its own schedule.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::many_single_char_names
)]

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use octipus_models::ssrf::{is_private_ip, system_resolve};
use octipus_tools::browser::{BrowserHost, SavedLogin};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{Browser, BrowserConfig, ToolContext, ToolGroup, WorkspaceConfig};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());
const USER: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_USER: &str = "22222222-2222-3333-4444-555555555555";
const HOST_RULES: &str = "--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn recorded_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/browser.json")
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
    found.pop().expect(
        "a Chromium is required: set OCTIPUS_TEST_CHROMIUM or install Playwright's chromium",
    )
}

const HOSTS: [(&str, &str); 5] = [
    ("site.test", "127.0.0.1"),
    ("other.test", "127.0.0.1"),
    ("denied.test", "127.0.0.1"),
    ("rebind.test", "127.0.0.1"),
    ("private.test", "127.0.0.2"),
];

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
    logins: Map<String, Value>,
    bound: bool,
    answers: Value,
    decided: Vec<Value>,
}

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
        name: &str,
        origin: &str,
    ) -> Result<Option<SavedLogin>, String> {
        let state = self.0.lock().unwrap();
        Ok(state
            .logins
            .get(name)
            .filter(|l| l["origin"] == origin)
            .map(|l| SavedLogin {
                username: l["username"].as_str().unwrap().into(),
                password: l["password"].as_str().unwrap().into(),
            }))
    }

    async fn decision_model_bound(&self) -> bool {
        self.0.lock().unwrap().bound
    }

    async fn decide_page_state(&self, state: Value, questions: Value) -> Option<Value> {
        let mut s = self.0.lock().unwrap();
        s.decided
            .push(json!({ "site": "browser.page-state", "state": state, "questions": questions }));
        Some(s.answers.clone()).filter(|a| !a.is_null())
    }
}

/// Exact-host rules, then the default (as in `tests/github_parity.rs`).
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

fn call(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn as_user(mut op: Value, ctx: Value) -> Value {
    op["ctx"] = ctx;
    op
}

fn ops() -> Vec<Value> {
    let s = |p: &str| format!("http://site.test:{{P}}{p}");
    let p0 = "{page:0}";
    let ev =
        |page: &str, script: &str| call("evaluate", json!({ "pageId": page, "script": script }));
    let log = || ev(p0, "document.getElementById('log').textContent");
    let value = || ev(p0, "document.querySelector('#name').value");
    vec![
        json!({ "tool": "#manifest" }),
        json!({ "tool": "#session" }),
        json!({ "tool": "#env", "bound": true, "answers": {
            "cookieBanner": { "type": "noul", "p": 0.9 },
            "loginWall": { "type": "noul", "p": 0.5 },
            "captcha": { "type": "noul", "p": 0.95 },
        } }),
        call("open", json!({ "url": s("/") })),
        json!({ "tool": "#env" }),
        call(
            "wait_for",
            json!({ "pageId": p0, "selector": "#later", "state": "attached" }),
        ),
        call(
            "wait_for",
            json!({ "pageId": p0, "selector": "#gone", "state": "detached" }),
        ),
        call(
            "wait_for",
            json!({ "pageId": p0, "selector": "#never", "timeout": 300 }),
        ),
        call(
            "wait_for",
            json!({ "pageId": p0, "selector": "#later", "state": "bogus" }),
        ),
        call("wait_for", json!({ "pageId": p0 })),
        call("get_text", json!({ "pageId": p0 })),
        call("get_text", json!({ "pageId": p0, "selector": "#greeting" })),
        call("get_html", json!({ "pageId": p0, "selector": "#greeting" })),
        call("get_html", json!({ "pageId": p0 })),
        call("click", json!({ "pageId": p0, "selector": "#btn" })),
        call(
            "click",
            json!({ "pageId": p0, "selector": "text=Press me" }),
        ),
        log(),
        call(
            "type",
            json!({ "pageId": p0, "selector": "#name", "text": "Hello" }),
        ),
        value(),
        call(
            "type",
            json!({ "pageId": p0, "selector": "#name", "text": "X y", "clear": true }),
        ),
        value(),
        ev(p0, "1 + 1"),
        ev(
            p0,
            "({ a: 1, b: undefined, c: [1, undefined], d: NaN, e: new Date(0), f: /x/g, g: new Map([[1, 2]]), h: -0 })",
        ),
        ev(p0, "undefined"),
        ev(p0, "Promise.resolve('p')"),
        ev(p0, "() => 5"),
        ev(p0, "nosuch.var"),
        ev(p0, "let q = 3; q * 2"),
        ev(p0, "[1, 2, 3].map((x) => x * 2)"),
        ev(p0, "location.host"),
        call(
            "select",
            json!({ "pageId": p0, "selector": "#color", "value": "green" }),
        ),
        ev(p0, "document.querySelector('#color').value"),
        call(
            "select",
            json!({ "pageId": p0, "selector": "#color", "value": "Blue Label" }),
        ),
        ev(p0, "document.querySelector('#color').value"),
        call(
            "scroll",
            json!({ "pageId": p0, "direction": "down", "amount": 300 }),
        ),
        ev(p0, "scrollY"),
        call("scroll", json!({ "pageId": p0 })),
        ev(p0, "scrollY"),
        call(
            "scroll",
            json!({ "pageId": p0, "direction": "up", "amount": 0 }),
        ),
        ev(p0, "scrollY"),
        call("hover", json!({ "pageId": p0, "selector": "#hoverme" })),
        call("press_key", json!({ "pageId": p0, "key": "Foo" })),
        call(
            "type",
            json!({ "pageId": p0, "selector": "#name", "text": "" }),
        ),
        call("press_key", json!({ "pageId": p0, "key": "Enter" })),
        call("press_key", json!({ "pageId": p0, "key": "Shift+A" })),
        call("press_key", json!({ "pageId": p0, "key": "b" })),
        call(
            "drag",
            json!({ "pageId": p0, "sourceSelector": "#src", "targetSelector": "#dst" }),
        ),
        log(),
        value(),
        call("screenshot", json!({ "pageId": p0 })),
        call("screenshot", json!({ "pageId": p0, "fullPage": true })),
        call(
            "screenshot",
            json!({ "pageId": p0, "selector": "#greeting" }),
        ),
        as_user(
            call("screenshot", json!({ "pageId": p0 })),
            json!({ "user": USER, "space": true }),
        ),
        call("pdf", json!({ "pageId": p0 })),
        call("pdf", json!({ "pageId": p0, "format": "Letter" })),
        call("pdf", json!({ "pageId": p0, "format": "B9" })),
        call("navigate", json!({ "pageId": p0, "url": s("/page2") })),
        call("get_text", json!({ "pageId": p0, "selector": "#p2" })),
        call(
            "navigate",
            json!({ "pageId": p0, "url": "http://rebind.test:{P}/" }),
        ),
        ev(p0, "location.href"),
        call(
            "navigate",
            json!({ "pageId": p0, "url": "http://localhost:{P}/" }),
        ),
        call(
            "navigate",
            json!({ "pageId": p0, "url": "file:///etc/passwd" }),
        ),
        call("navigate", json!({ "pageId": p0, "url": "not a url" })),
        call(
            "navigate",
            json!({ "pageId": p0, "url": "http://10.0.0.1/" }),
        ),
        call(
            "navigate",
            json!({ "pageId": p0, "url": "http://private.test:{P}/" }),
        ),
        call(
            "navigate",
            json!({ "pageId": p0, "url": "http://0x7f000001/" }),
        ),
        call("open", json!({ "url": "http://rebind.test:{P}/" })),
        call(
            "open",
            json!({ "url": s("/?img=http://private.test:{P}/pixel.png") }),
        ),
        as_user(
            call("get_text", json!({ "pageId": p0 })),
            json!({ "user": OTHER_USER }),
        ),
        call("get_text", json!({ "pageId": "nope" })),
        call("open", json!({ "url": s("/form"), "contextId": "c1" })),
        call("open", json!({ "url": s("/page2"), "contextId": "c1" })),
        ev(
            "{page:3}",
            "document.cookie = 'k=v; path=/'; document.cookie",
        ),
        ev("{page:2}", "document.cookie"),
        call(
            "fill_login",
            json!({ "credential": "site", "pageId": "{page:2}", "usernameSelector": "#user", "passwordSelector": "#pass" }),
        ),
        call("open", json!({ "url": s("/form") })),
        json!({ "tool": "#env", "logins": { "site": { "origin": "http://site.test:{P}", "username": "alice", "password": "s3cr3t!" } } }),
        call(
            "fill_login",
            json!({ "credential": "nope", "pageId": "{page:4}", "usernameSelector": "#user", "passwordSelector": "#pass" }),
        ),
        as_user(
            call(
                "fill_login",
                json!({ "credential": "site", "pageId": "{page:4}", "usernameSelector": "#user", "passwordSelector": "#pass" }),
            ),
            json!({ "user": USER, "space": true }),
        ),
        call(
            "fill_login",
            json!({ "credential": "site", "pageId": "{page:4}", "usernameSelector": "#user", "passwordSelector": "#hidden" }),
        ),
        call(
            "fill_login",
            json!({ "credential": "site", "pageId": "{page:4}", "usernameSelector": "#user", "passwordSelector": "#pass" }),
        ),
        call(
            "get_text",
            json!({ "pageId": "{page:4}", "selector": "#echo" }),
        ),
        call("get_text", json!({ "pageId": "{page:4}" })),
        ev("{page:4}", "1"),
        call("get_html", json!({ "pageId": "{page:4}" })),
        call("screenshot", json!({ "pageId": "{page:4}" })),
        call("pdf", json!({ "pageId": "{page:4}" })),
        call("press_key", json!({ "pageId": "{page:4}", "key": "Foo" })),
        call(
            "navigate",
            json!({ "pageId": "{page:4}", "url": s("/page2") }),
        ),
        call("close", json!({ "pageId": "{page:4}" })),
        call("close", json!({ "pageId": "{page:4}" })),
        call("get_text", json!({ "pageId": "{page:4}" })),
        call("close", json!({ "pageId": p0 })),
        json!({ "tool": "#log" }),
        // Under the operator's egress policy: every context is proxied.
        json!({ "tool": "#session", "policy": { "rules": [{ "action": "deny", "host": "denied.test" }] } }),
        call("open", json!({ "url": "http://denied.test:{P}/" })),
        call(
            "open",
            json!({ "url": s("/redirect?to=http://denied.test:{P}/page2") }),
        ),
        call(
            "open",
            json!({ "url": s("/redirect?to=https://denied.test:{P}/") }),
        ),
        call(
            "open",
            json!({ "url": s("/?img=http://denied.test:{P}/pixel.png") }),
        ),
        call(
            "open",
            json!({ "url": s("/?img=http://private.test:{P}/pixel.png") }),
        ),
        ev(
            "{page:6}",
            "fetch('http://denied.test:{P}/x').then((r) => r.status, (e) => String(e))",
        ),
        call(
            "get_text",
            json!({ "pageId": "{page:5}", "selector": "#greeting" }),
        ),
        call(
            "navigate",
            json!({ "pageId": "{page:5}", "url": "http://denied.test:{P}/" }),
        ),
        call(
            "navigate",
            json!({ "pageId": "{page:5}", "url": s("/redirect?to=http://denied.test:{P}/") }),
        ),
        ev("{page:5}", "location.href"),
        call(
            "navigate",
            json!({ "pageId": "{page:5}", "url": s("/redirect?to=/page2") }),
        ),
        call("open", json!({ "url": s("/page2"), "contextId": "c2" })),
        json!({ "tool": "#log" }),
        json!({ "tool": "#session", "policy": { "default": "deny", "rules": [{ "action": "allow", "host": "site.test" }] } }),
        call("open", json!({ "url": s("/page2") })),
        call("open", json!({ "url": "http://other.test:{P}/" })),
        call(
            "open",
            json!({ "url": s("/redirect?to=http://other.test:{P}/") }),
        ),
        json!({ "tool": "#log" }),
        json!({ "tool": "#session" }),
    ]
}

/// `{P}` and `{page:N}` in a value.
fn fill(v: &Value, port: u16, pages: &[String]) -> Value {
    match v {
        Value::String(s) => {
            let mut out = s.replace("{P}", &port.to_string());
            for (i, id) in pages.iter().enumerate() {
                out = out.replace(&format!("{{page:{i}}}"), id);
            }
            Value::String(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| fill(x, port, pages)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), fill(x, port, pages)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Replace every UUID (8-4-4-4-12 hex) with `<uuid>`.
fn uuid_free(s: &str) -> String {
    let b = s.as_bytes();
    let shape = [8, 4, 4, 4, 12];
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        let mut j = i;
        let mut ok = true;
        for (k, n) in shape.iter().enumerate() {
            if j + n > b.len() || !b[j..j + n].iter().all(u8::is_ascii_hexdigit) {
                ok = false;
                break;
            }
            j += n;
            if k < 4 {
                if b.get(j) != Some(&b'-') {
                    ok = false;
                    break;
                }
                j += 1;
            }
        }
        if ok {
            out.push_str("<uuid>");
            i = j;
        } else {
            let c = s[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// The normalization described in the module docs.
fn normalize(v: &Value, port: u16, pages: &[String]) -> Value {
    match v {
        Value::String(s) => {
            let mut out = s.replace(&format!(":{port}"), ":{P}");
            let mut ids: Vec<(usize, &String)> = pages.iter().enumerate().collect();
            ids.sort_by_key(|(_, id)| std::cmp::Reverse(id.len()));
            for (i, id) in ids {
                out = out.replace(id.as_str(), &format!("{{page:{i}}}"));
            }
            Value::String(uuid_free(&out))
        }
        Value::Array(a) => Value::Array(a.iter().map(|x| normalize(x, port, pages)).collect()),
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, x) in o {
                let n = match (k.as_str(), x) {
                    ("size" | "base64", _) if o.contains_key("url") => json!(format!("<{k}>")),
                    ("__showModel", Value::Array(a)) => json!(a.iter().map(|m| json!({ "kind": m["kind"], "mimeType": m["mimeType"], "source": m["source"] })).collect::<Vec<_>>()),
                    ("error", Value::String(e)) => normalize(&json!(e.lines().next().unwrap_or_default()), port, pages),
                    // Chromium asks for a favicon on its own schedule: not the tool's traffic.
                    ("log", Value::Array(entries)) => {
                        let mut sorted: Vec<Value> = entries
                            .iter()
                            .filter(|e| e["path"] != "/favicon.ico")
                            .map(|e| normalize(e, port, pages))
                            .collect();
                        sorted.sort_by_key(Value::to_string);
                        Value::Array(sorted)
                    }
                    _ => normalize(x, port, pages),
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
    let root = repo_root();
    let ops_file = dir.join("ops.json");
    let out_file = dir.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/browser.vitest.config.ts",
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
        .env("BROWSER_OPS", &ops_file)
        .env("BROWSER_OUT", &out_file)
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
        "browser peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let pages: Vec<String> = serde_json::from_value(raw["pages"].clone()).unwrap();
    normalize(&raw["answers"], fixture.port, &pages)
}

fn rust(ops: &[Value], dir: &Path) -> Value {
    let fixture = Fixture::start();
    let port = fixture.port;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let config = BrowserConfig {
        chromium: chromium(),
        args: vec![HOST_RULES.into()],
        idle: octipus_tools::browser::BROWSER_IDLE,
        workspace: WorkspaceConfig {
            root_path: dir.join("ws-rust").to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
    };
    let host = Host::default();
    let mut pages: Vec<String> = Vec::new();
    let mut answers = Vec::new();
    let mut browser: Option<Arc<Browser<Host>>> = None;
    for op in ops {
        let tool = op["tool"].as_str().unwrap();
        match tool {
            "#manifest" => {
                let b = Browser::new(config.clone(), host.clone());
                answers.push(Value::Array(
                    b.handlers()
                        .iter()
                        .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action }))
                        .collect(),
                ));
            }
            "#session" => {
                if let Some(old) = browser.take() {
                    rt.block_on(old.shutdown());
                }
                let mut b = Browser::new(config.clone(), host.clone());
                if let Some(policy) = op.get("policy") {
                    b = b.with_egress(Arc::new(TestPolicy(policy.clone())));
                }
                browser = Some(Arc::new(b));
                answers.push(json!({ "session": true }));
            }
            "#env" => {
                let mut s = host.0.lock().unwrap();
                s.logins = fill(&op["logins"], port, &pages)
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                s.bound = op["bound"].as_bool().unwrap_or(false);
                s.answers = op["answers"].clone();
                answers.push(json!({ "env": true }));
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
                let decided = std::mem::take(&mut host.0.lock().unwrap().decided);
                answers.push(json!({ "log": log, "decided": decided }));
            }
            _ => {
                let b = browser.clone().expect("a #session first");
                let handler = b
                    .handlers()
                    .iter()
                    .find(|h| h.name == tool)
                    .unwrap()
                    .permission_action;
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
                let args = fill(&op["args"], port, &pages)
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                let name = tool.to_owned();
                let result = rt.block_on(async move {
                    tokio::task::spawn_blocking(move || b.run(&name, &args, &ctx))
                        .await
                        .unwrap()
                });
                let mut answer = json!({ "action": handler });
                match result {
                    Ok(v) => {
                        if let Some(id) = v.get("pageId").and_then(Value::as_str) {
                            pages.push(id.to_owned());
                        }
                        answer["result"] = v;
                    }
                    Err(e) => answer["error"] = json!(e.message()),
                }
                answers.push(answer);
            }
        }
    }
    if let Some(old) = browser.take() {
        rt.block_on(old.shutdown());
    }
    normalize(&Value::Array(answers), port, &pages)
}

/// Chromium processes still running with a profile of `prefix`.
fn leftover(prefix: &str) -> Vec<String> {
    let out = Command::new("pgrep")
        .args(["-af", prefix])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("chrome") && !l.contains("pgrep"))
        .map(str::to_owned)
        .collect()
}

fn assert_same(ops: &[Value], want: &Value, got: &Value) {
    let (want, got) = (want.as_array().unwrap(), got.as_array().unwrap());
    assert_eq!(want.len(), got.len(), "answer count");
    let mut diffs = Vec::new();
    for (i, (w, g)) in want.iter().zip(got).enumerate() {
        if w != g {
            diffs.push(format!("#{i} {}\n  node: {w}\n  rust: {g}", ops[i]));
        }
    }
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
    if std::env::var_os("RECORD_BROWSER_FIXTURE").is_some() {
        std::fs::write(
            recorded_path(),
            serde_json::to_string_pretty(&want).unwrap() + "\n",
        )
        .unwrap();
    }
    let got = rust(&ops, dir.path());
    assert_same(&ops, &want, &got);
    assert!(
        leftover("octipus-chromium-").is_empty(),
        "{:?}",
        leftover("octipus-chromium-")
    );
    assert!(leftover("playwright_chromiumdev_profile").is_empty());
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
    assert_same(&ops, &want, &got);
    // Every Chromium this test launched is gone once the group shut down.
    assert!(
        leftover("octipus-chromium-").is_empty(),
        "{:?}",
        leftover("octipus-chromium-")
    );
}

/// Chromium dies under an open page (a crash, the OOM killer): the next call
/// fails with an explicit browser-exit error within a bound instead of
/// waiting forever on a CDP reply, shutdown reaps the dead process, and the
/// group relaunches on the next call.
#[test]
fn early_browser_exit_fails_bounded_and_reaps_the_child() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::start();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let config = BrowserConfig {
        chromium: chromium(),
        args: vec![HOST_RULES.into()],
        idle: octipus_tools::browser::BROWSER_IDLE,
        workspace: WorkspaceConfig {
            root_path: dir.path().join("ws").to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
    };
    let browser = Arc::new(Browser::new(config, Host::default()));
    // Each call gets 20 s: past the 5 s exit grace, short of the 30 s CDP timeout.
    let bounded = |name: &'static str, args: Value| {
        let b = Arc::clone(&browser);
        let args = args.as_object().cloned().unwrap();
        rt.block_on(async move {
            let call = tokio::task::spawn_blocking(move || {
                b.run(
                    name,
                    &args,
                    &ToolContext {
                        user_id: USER.into(),
                        ..ToolContext::default()
                    },
                )
            });
            tokio::time::timeout(std::time::Duration::from_secs(20), call)
                .await
                .unwrap_or_else(|_| panic!("{name} hung after the browser exited"))
                .unwrap()
        })
    };
    let url = format!("http://site.test:{}/", fixture.port);
    let page = bounded("open", json!({ "url": url })).unwrap()["pageId"]
        .as_str()
        .unwrap()
        .to_owned();
    // Restrict the signal to this test binary's children, even when another
    // browser test runs concurrently in a separate Cargo invocation.
    let children = Command::new("pgrep")
        .args([
            "-P",
            &std::process::id().to_string(),
            "-af",
            "octipus-chromium-",
        ])
        .output()
        .unwrap();
    assert!(children.status.success());
    let main: Vec<u32> = String::from_utf8_lossy(&children.stdout)
        .lines()
        .filter(|l| !l.contains("--type="))
        .map(|l| l.split_whitespace().next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(main.len(), 1, "{main:?}");
    let pid = main[0];
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );

    let err = bounded("get_text", json!({ "pageId": page })).unwrap_err();
    assert!(
        err.message().contains("headless browser exited (signal 9)"),
        "{}",
        err.message()
    );
    // The dead browser took its pages with it; a new call relaunches.
    let again = bounded("open", json!({ "url": url })).unwrap();
    assert_eq!(again["title"], "Fixture Home");
    rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(20), browser.shutdown())
            .await
            .expect("shutdown is bounded");
    });
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "the killed Chromium {pid} was not reaped"
    );
    assert!(
        leftover("octipus-chromium-").is_empty(),
        "{:?}",
        leftover("octipus-chromium-")
    );
}

#[test]
fn hosts_follow_the_fixture_map() {
    let map: HashMap<&str, &str> = HOSTS.into_iter().collect();
    assert_eq!(map["private.test"], "127.0.0.2");
    assert!(!private_ip("127.0.0.1".parse().unwrap()) && private_ip("127.0.0.2".parse().unwrap()));
}
