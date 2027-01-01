//! Websearch parity: the same calls run through Node's `WebSearchTool`
//! (Playwright and the egress proxy) and through `octipus_tools::WebSearch`
//! (the `browser` group's Chromium over CDP and the native egress proxy), each
//! against a fresh fake web (tests/websearch-fixture.py: `SearXNG`, Google,
//! `DuckDuckGo` and the pages read) and the same Chromium binary. No live
//! internet is used. The answers and the requests that reached the fixture
//! must be equal. `fixtures/websearch.json` is Node's side, recorded from the
//! pinned reference. Needs a Chromium (`OCTIPUS_TEST_CHROMIUM`, else the
//! newest in Playwright's cache), `python3` and `openssl`.
//!
//! Normalized on both sides: the fixture ports (`{P}`, `{T}`, `{X}`) and the
//! fixture log's order, without the favicon requests. The browser's own
//! requests (New Tab Page, component updates, network time) are not
//! filtered: the Playwright launch switches stop them, so any such request
//! shows up as a log difference.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

use std::io::{BufRead as _, BufReader};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use octipus_models::ssrf::{is_private_ip, system_resolve};
use octipus_tools::browser::{BrowserHost, SavedLogin};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{
    Browser, BrowserConfig, ToolContext, ToolGroup, WebSearch, WebSearchConfig, WorkspaceConfig,
};
use serde_json::{Map, Value, json};

const USER: &str = "11111111-2222-3333-4444-555555555555";
const HOST_RULES: &str = "--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1";
const HOSTS: [(&str, &str); 4] = [
    ("site.test", "127.0.0.1"),
    ("denied.test", "127.0.0.1"),
    ("rebind.test", "127.0.0.1"),
    ("private.test", "127.0.0.2"),
];

fn recorded_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/websearch.json")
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

/// Set in the child [`in_private_network`] starts.
const NETNS_ENV: &str = "OCTIPUS_WEBSEARCH_NETNS";

/// Reruns test `name` in its own network namespace with only loopback up and
/// returns true; returns false in that child, which then runs the test body.
/// Chromium aborts a navigation with `net::ERR_NETWORK_CHANGED` whenever the
/// host's interfaces change, and under the full workspace gate other tests'
/// Docker networks change them every few seconds: three attempts in a row
/// hit it (S1 7a6091e7). Everything here (fake web, proxy, Node, both
/// Chromiums) is on loopback, so the private namespace loses nothing and
/// sees no other interface. The outer user namespace maps root to bring `lo`
/// up; the inner one maps back to this user so Chromium keeps its sandbox.
fn in_private_network(name: &str) -> bool {
    if std::env::var_os(NETNS_ENV).is_some() {
        return false;
    }
    let (uid, gid) = (
        Command::new("id").arg("-u").output().unwrap().stdout,
        Command::new("id").arg("-g").output().unwrap().stdout,
    );
    let (uid, gid) = (
        String::from_utf8(uid).unwrap().trim().to_owned(),
        String::from_utf8(gid).unwrap().trim().to_owned(),
    );
    let status = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--", "sh", "-c"])
        .arg(r#"ip link set lo up && exec unshare --user --map-user="$1" --map-group="$2" -- "$3" --exact "$4" --nocapture"#)
        .args(["sh", &uid, &gid])
        .arg(std::env::current_exe().unwrap())
        .arg(format!("websearch_parity::{name}"))
        .env(NETNS_ENV, "1")
        .status()
        .expect("util-linux unshare and iproute2 ip are required");
    assert!(status.success(), "{name} failed in its network namespace");
    true
}

/// The fake web; killed when dropped.
struct Fixture {
    child: Child,
    port: u16,
    tls: u16,
    proxy: u16,
}

impl Fixture {
    fn start() -> Self {
        let mut child = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/websearch-fixture.py"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3 is required");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let ports: Vec<u16> = line
            .split_whitespace()
            .map(|p| p.parse().expect("the fixture prints its ports"))
            .collect();
        Self {
            child,
            port: ports[0],
            tls: ports[1],
            proxy: ports[2],
        }
    }

    /// Chromium's routes to the fixture: the test names, and every other
    /// name through its CONNECT proxy (only the search fakes pass).
    fn args(&self) -> Vec<String> {
        vec![
            HOST_RULES.into(),
            format!("--proxy-server=http://127.0.0.1:{}", self.proxy),
            "--proxy-bypass-list=*.test;<-loopback>;127.0.0.0/8".into(),
            "--ignore-certificate-errors".into(),
        ]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Default)]
struct Host;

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

    async fn login(&self, _: &ToolContext, _: &str, _: &str) -> Result<Option<SavedLogin>, String> {
        Ok(None)
    }

    async fn decision_model_bound(&self) -> bool {
        false
    }

    async fn decide_page_state(&self, _: &ToolContext, _: Value, _: Value) -> Option<Value> {
        None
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
}

fn call(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let s = |p: &str| format!("http://site.test:{{P}}{p}");
    let searxng = "http://127.0.0.1:{P}";
    let search = |q: &str| call("search", json!({ "query": q }));
    let fetch = |url: String| call("fetch_page", json!({ "url": url }));
    vec![
        json!({ "tool": "#manifest" }),
        // SearXNG answers: the general category, the result cap, missing fields.
        json!({ "tool": "#session", "searxng": searxng }),
        call(
            "search",
            json!({ "query": "dog friendly Chiemsee", "max_results": 7 }),
        ),
        call(
            "search",
            json!({ "query": "cap as text", "max_results": "2" }),
        ),
        call(
            "search",
            json!({ "query": "zero means default", "max_results": 0 }),
        ),
        search("none at all"),
        // An allowlist is sent alone.
        json!({ "tool": "#session", "searxng": searxng, "engines": "google cse,duckduckgo" }),
        call("search", json!({ "query": "pinned", "max_results": 2 })),
        // Dead engines: the browser takes over, and keeps it.
        json!({ "tool": "#session", "searxng": searxng }),
        call(
            "search",
            json!({ "query": "dead engines", "max_results": 3 }),
        ),
        search("hello after dead"),
        // SearXNG fails and Google has nothing: DuckDuckGo, redirects decoded.
        json!({ "tool": "#session", "searxng": searxng }),
        search("boom nogoogle"),
        // Nothing anywhere.
        json!({ "tool": "#session", "searxng": "http://127.0.0.1:1" }),
        search("nogoogle noddg"),
        json!({ "tool": "#log" }),
        // fetch_page: extraction, caps and warnings.
        json!({ "tool": "#session", "searxng": searxng }),
        fetch(s("/article")),
        call(
            "fetch_page",
            json!({ "url": s("/article"), "max_length": 40 }),
        ),
        call(
            "fetch_page",
            json!({ "url": s("/long"), "max_length": "120" }),
        ),
        fetch(s("/long")),
        fetch(s("/spa")),
        fetch(s("/empty")),
        fetch(s("/botwall")),
        fetch(s("/nothing-here")),
        // A documentation UI that renders nothing: its linked schema.
        fetch(s("/swagger")),
        fetch(s("/swagger-missing")),
        fetch(s("/swagger-html")),
        fetch(s(
            "/swagger-private?ref=http://private.test:{P}/openapi.yaml",
        )),
        // The SSRF guard.
        fetch("http://private.test:{P}/article".into()),
        fetch("http://127.0.0.2:{P}/article".into()),
        fetch("http://rebind.test:{P}/article".into()),
        fetch(s("/redirect?to=http://private.test:{P}/article")),
        fetch("file:///etc/passwd".into()),
        fetch("not a url".into()),
        fetch("http://nonexistent.invalid/".into()),
        json!({ "tool": "#log" }),
        // Under the operator's egress policy every context is proxied.
        json!({ "tool": "#session", "searxng": searxng, "policy": { "rules": [{ "action": "deny", "host": "denied.test" }] } }),
        fetch("http://denied.test:{P}/article".into()),
        fetch(s("/article")),
        fetch(s("/redirect?to=http://denied.test:{P}/article")),
        fetch(s(
            "/swagger-private?ref=http://denied.test:{P}/openapi.yaml",
        )),
        // The schema's redirect to a refused host is refused too.
        fetch(s(
            "/swagger-private?ref=/redirect.yaml?to=http://denied.test:{P}/openapi.yaml",
        )),
        json!({ "tool": "#log" }),
        json!({ "tool": "#session" }),
    ]
}

/// `{P}` / `{T}` / `{X}` for the ports; the fixture log sorted, favicons
/// dropped.
fn normalize(v: &Value, f: &Fixture) -> Value {
    match v {
        Value::String(s) => Value::String(
            s.replace(&f.port.to_string(), "{P}")
                .replace(&f.tls.to_string(), "{T}")
                .replace(&f.proxy.to_string(), "{X}"),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| normalize(x, f)).collect()),
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, x) in o {
                let n = match (k.as_str(), x) {
                    ("log", Value::Array(entries)) => {
                        let mut sorted: Vec<Value> = entries
                            .iter()
                            .filter(|e| e["path"] != "/favicon.ico")
                            .map(|e| normalize(e, f))
                            .collect();
                        sorted.sort_by_key(Value::to_string);
                        Value::Array(sorted)
                    }
                    _ => normalize(x, f),
                };
                out.insert(k.clone(), n);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn fill(v: &Value, port: u16) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("{P}", &port.to_string())),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill(x, port)).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), fill(x, port))).collect())
        }
        other => other.clone(),
    }
}

fn rust(ops: &[Value], dir: &Path) -> Value {
    let fixture = Fixture::start();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let browser_config = BrowserConfig {
        chromium: chromium(),
        args: fixture.args(),
        idle: octipus_tools::browser::BROWSER_IDLE,
        workspace: WorkspaceConfig {
            root_path: dir.join("ws-rust").to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
    };
    let new_group = |op: &Value| {
        let config = WebSearchConfig {
            searxng_url: Some(fill(&op["searxng"], fixture.port))
                .and_then(|v| v.as_str().map(str::to_owned))
                .filter(|u| !u.is_empty())
                .unwrap_or_else(|| "http://localhost:8888".into()),
            searxng_engines: op["engines"].as_str().map(str::to_owned),
        };
        let browser = Arc::new(Browser::new(browser_config.clone(), Host));
        let mut group = WebSearch::new(config, browser);
        if let Some(policy) = op.get("policy") {
            group = group.with_egress(Arc::new(TestPolicy(policy.clone())));
        }
        Arc::new(group)
    };
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: USER.into(),
        session_id: "s1".into(),
        role: "general".into(),
        ..ToolContext::default()
    };
    let mut group: Option<Arc<WebSearch<Host>>> = None;
    let mut answers = Vec::new();
    for op in ops {
        let tool = op["tool"].as_str().unwrap();
        match tool {
            "#manifest" => {
                let g = new_group(op);
                answers.push(json!({
                    "handlers": g.handlers().iter()
                        .map(|h| json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action }))
                        .collect::<Vec<_>>(),
                    "permissions": g.permissions().iter()
                        .map(|p| json!({ "action": p.action, "description": p.description, "defaultLevel": format!("{:?}", p.default_level).to_uppercase() }))
                        .collect::<Vec<_>>(),
                }));
            }
            "#session" => {
                if let Some(old) = group.take() {
                    rt.block_on(old.shutdown());
                }
                group = Some(new_group(op));
                answers.push(json!({ "session": true }));
            }
            "#log" => {
                let log: Value = rt.block_on(async {
                    reqwest::get(format!("http://127.0.0.1:{}/__log", fixture.port))
                        .await
                        .unwrap()
                        .json()
                        .await
                        .unwrap()
                });
                answers.push(json!({ "log": log }));
            }
            _ => {
                let g = group.clone().expect("a #session first");
                let action = g
                    .handlers()
                    .iter()
                    .find(|h| h.name == tool)
                    .unwrap()
                    .permission_action;
                let args = fill(&op["args"], fixture.port)
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                let (name, ctx) = (tool.to_owned(), ctx.clone());
                let result = rt.block_on(async move {
                    tokio::task::spawn_blocking(move || g.run(&name, &args, &ctx))
                        .await
                        .unwrap()
                });
                answers.push(match result {
                    Ok(v) => json!({ "action": action, "result": v }),
                    Err(e) => json!({ "action": action, "error": e.message() }),
                });
            }
        }
    }
    if let Some(old) = group.take() {
        rt.block_on(old.shutdown());
    }
    normalize(&Value::Array(answers), &fixture)
}

/// One differing answer.
struct Difference {
    line: String,
    /// The signature of a navigation Chromium aborted on a host network
    /// change (see [`until_same`]).
    transient: bool,
    /// A fixture log: it differs whenever a search took another engine.
    log: bool,
}

/// `net::ERR_NETWORK_CHANGED` in either answer, a search one side
/// answered from Google and the other from `DuckDuckGo` (the fallback such an
/// abort causes), or a fixture log that only lacks browser search requests
/// ([`lost_engine_requests`]).
fn network_changed(op: &Value, want: &Value, got: &Value) -> bool {
    const ABORT: &str = "ERR_NETWORK_CHANGED";
    let method = |v: &Value| v["result"]["method"].as_str().map(str::to_owned);
    want.to_string().contains(ABORT)
        || got.to_string().contains(ABORT)
        || (op["tool"] == "search"
            && matches!(
                (method(want).as_deref(), method(got).as_deref()),
                (Some("google"), Some("duckduckgo")) | (Some("duckduckgo"), Some("google"))
            ))
        || (op["tool"] == "#log" && lost_engine_requests(&want["log"], &got["log"]))
}

/// One fixture log equals the other minus browser search requests (Google or
/// `DuckDuckGo` over TLS). An aborted Google navigation never reaches the
/// fixture, and when Google had nothing anyway (`nogoogle`) the search still
/// ends at `DuckDuckGo` with the same answer: the log is the only trace. A
/// deterministic defect still fails, as every retry shows it.
fn lost_engine_requests(want: &Value, got: &Value) -> bool {
    let (Some(want), Some(got)) = (want.as_array(), got.as_array()) else {
        return false;
    };
    let (mut extra, fewer) = if want.len() > got.len() {
        (want.clone(), got)
    } else {
        (got.clone(), want)
    };
    for entry in fewer {
        let Some(i) = extra.iter().position(|e| e == entry) else {
            return false;
        };
        extra.remove(i);
    }
    !extra.is_empty()
        && extra.iter().all(|e| {
            e["tls"] == true
                && matches!(
                    e["host"].as_str(),
                    Some("www.google.com" | "html.duckduckgo.com")
                )
        })
}

/// A fixture log that differs only in `www.google.com` requests. Node's
/// `searchViaBrowser` swallows a failed Google navigation (a connection reset
/// in the CONNECT tunnel) and falls back to `DuckDuckGo`; for a query whose
/// Google page has no results ("nogoogle") the answer is the same either way,
/// so the missing log entry is the only trace of that abort.
fn google_dropped(op: &Value, want: &Value, got: &Value) -> bool {
    let rest = |v: &Value| -> Option<Vec<Value>> {
        Some(
            v["log"]
                .as_array()?
                .iter()
                .filter(|e| e["host"] != "www.google.com")
                .cloned()
                .collect(),
        )
    };
    op["tool"] == "#log" && rest(want).is_some() && rest(want) == rest(got)
}

/// The differences between two runs.
fn differences(ops: &[Value], want: &Value, got: &Value) -> Vec<Difference> {
    let (want, got) = (want.as_array().unwrap(), got.as_array().unwrap());
    if want.len() != got.len() {
        return vec![Difference {
            line: format!("answer count {} != {}", want.len(), got.len()),
            transient: false,
            log: false,
        }];
    }
    want.iter()
        .zip(got)
        .enumerate()
        .filter(|(_, (w, g))| w != g)
        .map(|(i, (w, g))| Difference {
            line: format!("#{i} {}\n  node: {w}\n  rust: {g}", ops[i]),
            transient: network_changed(&ops[i], w, g) || google_dropped(&ops[i], w, g),
            log: ops[i]["tool"] == "#log",
        })
        .collect()
}

/// Runs `attempt` until it gives no differences, at most [`ATTEMPTS`] times.
/// Chromium aborts a navigation with `net::ERR_NETWORK_CHANGED` when the
/// host's interfaces change (another lane's containers coming and going),
/// on either side and at random: a search then falls back to the next
/// engine. Only differences with that signature (and the fixture logs of
/// such a run) are retried; any other difference fails at once.
fn until_same(mut attempt: impl FnMut() -> Vec<Difference>) {
    let mut last = Vec::new();
    for n in 1..=ATTEMPTS {
        last = attempt();
        if last.is_empty() {
            return;
        }
        let aborted = last.iter().any(|d| d.transient);
        let genuine: Vec<&str> = last
            .iter()
            .filter(|d| !(d.transient || d.log && aborted))
            .map(|d| d.line.as_str())
            .collect();
        assert!(
            genuine.is_empty(),
            "{} differences (not a network change):\n{}",
            genuine.len(),
            genuine.join("\n")
        );
        eprintln!(
            "attempt {n}: {} differences from a Chromium network change, retrying",
            last.len()
        );
    }
    let lines: Vec<&str> = last.iter().map(|d| d.line.as_str()).collect();
    panic!("{} differences:\n{}", lines.len(), lines.join("\n"));
}

#[test]
fn only_network_change_differences_are_retried() {
    let search = json!({ "tool": "search" });
    let google = json!({ "result": { "method": "google" } });
    let ddg = json!({ "result": { "method": "duckduckgo" } });
    assert!(network_changed(&search, &google, &ddg));
    assert!(network_changed(
        &json!({ "tool": "fetch_page" }),
        &json!({ "error": "Failed to fetch page: page.goto: net::ERR_NETWORK_CHANGED" }),
        &json!({ "result": {} })
    ));
    assert!(!network_changed(
        &search,
        &google,
        &json!({ "result": { "method": "google", "resultCount": 2 } })
    ));
    assert!(!network_changed(
        &json!({ "tool": "fetch_page" }),
        &google,
        &ddg
    ));
    // A Google request lost on one side is retried; any other log
    // difference is not.
    let log = json!({ "tool": "#log" });
    let searx = json!({ "tls": false, "path": "/search?q=boom" });
    let lost = json!({ "tls": true, "host": "www.google.com", "path": "/search?q=boom" });
    let page = json!({ "tls": false, "path": "/article" });
    assert!(network_changed(
        &log,
        &json!({ "log": [searx.clone(), lost.clone()] }),
        &json!({ "log": [searx.clone()] })
    ));
    assert!(network_changed(
        &log,
        &json!({ "log": [searx.clone()] }),
        &json!({ "log": [searx.clone(), lost.clone()] })
    ));
    assert!(!network_changed(
        &log,
        &json!({ "log": [searx.clone(), page.clone()] }),
        &json!({ "log": [searx.clone()] })
    ));
    assert!(!network_changed(
        &log,
        &json!({ "log": [searx.clone(), lost.clone()] }),
        &json!({ "log": [page, lost] })
    ));
    assert!(!network_changed(
        &json!({ "tool": "search" }),
        &json!({ "log": [searx.clone(), json!({ "tls": true, "host": "www.google.com" })] }),
        &json!({ "log": [searx] })
    ));

    let g = json!({ "host": "www.google.com", "path": "/search?q=nogoogle" });
    let d = json!({ "host": "html.duckduckgo.com", "path": "/html/?q=nogoogle" });
    assert!(google_dropped(
        &log,
        &json!({ "log": [d] }),
        &json!({ "log": [d, g] })
    ));
    assert!(!google_dropped(
        &log,
        &json!({ "log": [] }),
        &json!({ "log": [d] })
    ));
    assert!(!google_dropped(
        &search,
        &json!({ "log": [d] }),
        &json!({ "log": [d, g] })
    ));

    let ops = vec![search.clone(), log];
    let mut runs = 0;
    let genuine = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        until_same(|| {
            runs += 1;
            differences(
                &ops,
                &json!([{ "result": { "method": "google", "resultCount": 1 } }, { "log": [] }]),
                &json!([{ "result": { "method": "google", "resultCount": 2 } }, { "log": [1] }]),
            )
        });
    }));
    assert!(genuine.is_err());
    assert_eq!(runs, 1, "a genuine difference must not be retried");

    let mut runs = 0;
    until_same(|| {
        runs += 1;
        if runs == 1 {
            differences(
                &ops,
                &json!([google, { "log": [] }]),
                &json!([ddg, { "log": [1] }]),
            )
        } else {
            Vec::new()
        }
    });
    assert_eq!(runs, 2);
}

const ATTEMPTS: u32 = 3;

#[test]
fn lost_engine_requests_preserves_multiplicity_and_exact_host_tls_boundaries() {
    let google = json!({ "tls": true, "host": "www.google.com", "path": "/search?q=x" });
    let ddg = json!({ "tls": true, "host": "html.duckduckgo.com", "path": "/html/?q=x" });
    let page = json!({ "tls": false, "host": "site.test", "path": "/article" });
    let cases = vec![
        (
            json!([page.clone(), google.clone()]),
            json!([page.clone()]),
            true,
        ),
        (
            json!([page.clone(), ddg.clone()]),
            json!([page.clone()]),
            true,
        ),
        (json!([google.clone(), ddg.clone()]), json!([]), true),
        (
            json!([google.clone(), google.clone()]),
            json!([google.clone()]),
            true,
        ),
        (json!([]), json!([]), false),
        (json!([google.clone()]), json!([google.clone()]), false),
        (
            json!([google.clone(), ddg.clone()]),
            json!([ddg, google.clone()]),
            false,
        ),
        (
            json!([google.clone(), page.clone()]),
            json!([page.clone(), page.clone()]),
            false,
        ),
        (
            json!([google.clone()]),
            json!([{ "tls": true, "host": "www.google.com", "path": "/search?q=y" }]),
            false,
        ),
        (json!([google, page.clone()]), json!([]), false),
    ];
    for (want, got, expected) in cases {
        let before = (want.clone(), got.clone());
        assert_eq!(
            lost_engine_requests(&want, &got),
            expected,
            "{want} vs {got}"
        );
        assert_eq!(
            lost_engine_requests(&got, &want),
            expected,
            "reverse: {got} vs {want}"
        );
        assert_eq!((want, got), before, "classification must not mutate logs");
    }
    for entry in [
        json!({ "tls": false, "host": "www.google.com" }),
        json!({ "tls": "true", "host": "www.google.com" }),
        json!({ "host": "www.google.com" }),
        json!({ "tls": true }),
        json!({ "tls": true, "host": "www.google.com.evil.test" }),
        json!({ "tls": true, "host": "google.com" }),
        json!({ "tls": true, "host": "duckduckgo.com" }),
        Value::Null,
        json!(1),
    ] {
        assert!(!lost_engine_requests(&json!([entry]), &json!([])));
    }
    for malformed in [Value::Null, json!({}), json!(false), json!("log")] {
        assert!(!lost_engine_requests(&malformed, &json!([])));
        assert!(!lost_engine_requests(&json!([]), &malformed));
    }
}

#[test]
fn lost_request_retry_recovers_on_last_attempt_and_stops_when_exhausted() {
    let ops = vec![json!({ "tool": "#log" })];
    let full = json!([{ "log": [{ "tls": true, "host": "html.duckduckgo.com" }] }]);
    let missing = json!([{ "log": [] }]);
    for (want, got) in [(&full, &missing), (&missing, &full)] {
        let mut runs = 0;
        until_same(|| {
            runs += 1;
            differences(&ops, want, if runs == ATTEMPTS { want } else { got })
        });
        assert_eq!(runs, ATTEMPTS, "recovery on the final attempt must pass");
        runs = 0;
        let exhausted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            until_same(|| {
                runs += 1;
                differences(&ops, want, got)
            });
        }));
        assert!(exhausted.is_err(), "persistent missing requests must fail");
        assert_eq!(runs, ATTEMPTS, "retry count must remain bounded");
    }
    let mut runs = 0;
    until_same(|| {
        runs += 1;
        differences(&ops, &missing, &missing)
    });
    assert_eq!(runs, 1, "equal logs must not cause retries");
}

#[test]
fn lost_request_signature_does_not_retry_genuine_answer_or_count_differences() {
    let ops = vec![json!({ "tool": "#log" }), json!({ "tool": "search" })];
    let want = json!([
        { "log": [{ "tls": true, "host": "www.google.com" }] },
        { "result": { "method": "duckduckgo", "resultCount": 1 } }
    ]);
    for got in [
        json!([{ "log": [] }, { "result": { "method": "duckduckgo", "resultCount": 2 } }]),
        json!([{ "log": [] }]),
    ] {
        let mut runs = 0;
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            until_same(|| {
                runs += 1;
                differences(&ops, &want, &got)
            });
        }));
        assert!(
            failed.is_err(),
            "genuine mismatch must fail even with a lost request"
        );
        assert_eq!(runs, 1, "genuine mismatch must fail immediately");
    }
}

#[test]
fn google_log_retry_accepts_recovery_on_the_final_attempt() {
    let ops = vec![json!({ "tool": "#log" })];
    let want = json!([{ "log": [{ "host": "www.google.com", "path": "/search?q=nogoogle" }] }]);
    let missing = json!([{ "log": [] }]);
    let mut runs = 0;
    until_same(|| {
        runs += 1;
        differences(&ops, &want, if runs == ATTEMPTS { &want } else { &missing })
    });
    assert_eq!(runs, ATTEMPTS);
}

#[test]
fn persistent_google_log_difference_fails_at_the_retry_bound() {
    let ops = vec![json!({ "tool": "#log" })];
    let want = json!([{ "log": [{ "host": "www.google.com", "path": "/search?q=nogoogle" }] }]);
    let got = json!([{ "log": [] }]);
    let mut runs = 0;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        until_same(|| {
            runs += 1;
            differences(&ops, &want, &got)
        });
    }));
    assert_eq!(
        runs, ATTEMPTS,
        "missing Google requests must never be accepted"
    );
    let panic = result.expect_err("persistent parity differences must fail");
    assert!(
        panic
            .downcast_ref::<String>()
            .unwrap()
            .contains("1 differences:")
    );
}

#[test]
fn google_log_retry_does_not_hide_a_genuine_answer_difference() {
    let ops = vec![json!({ "tool": "#log" }), json!({ "tool": "search" })];
    let want = json!([
        { "log": [{ "host": "www.google.com", "path": "/search?q=nogoogle" }] },
        { "result": { "method": "google", "resultCount": 1 } }
    ]);
    let got = json!([
        { "log": [] },
        { "result": { "method": "google", "resultCount": 2 } }
    ]);
    let mut runs = 0;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        until_same(|| {
            runs += 1;
            differences(&ops, &want, &got)
        });
    }));
    assert_eq!(runs, 1, "genuine answer changes must fail immediately");
    let panic = result.expect_err("transient log differences cannot hide answer changes");
    assert!(
        panic
            .downcast_ref::<String>()
            .unwrap()
            .contains("not a network change")
    );
}

#[test]
fn google_log_retry_rejects_malformed_logs_and_non_google_changes() {
    let op = json!({ "tool": "#log" });
    let empty = json!({ "log": [] });
    for malformed in [
        json!(null),
        json!({}),
        json!({ "log": null }),
        json!({ "log": {} }),
    ] {
        assert!(!google_dropped(&op, &malformed, &empty));
        assert!(!google_dropped(&op, &empty, &malformed));
    }
    for host in [
        "google.com",
        "www.google.com.example",
        "html.duckduckgo.com",
    ] {
        let changed = json!({ "log": [{ "host": host, "path": "/search" }] });
        assert!(!google_dropped(&op, &empty, &changed));
        assert!(!google_dropped(&op, &changed, &empty));
    }
    let changed = json!({ "log": [
        { "host": "www.google.com", "path": "/search" },
        { "host": "html.duckduckgo.com", "path": "/html" }
    ] });
    assert!(!google_dropped(&op, &empty, &changed));
    assert!(!google_dropped(&op, &changed, &empty));
}

#[test]
fn rust_matches_the_recorded_fixture() {
    if in_private_network("rust_matches_the_recorded_fixture") {
        return;
    }
    let mut ops = ops();
    // These are reference captures of the explicitly rendered browser path.
    for op in &mut ops {
        if op["tool"] == "fetch_page" {
            op["args"]["render"] = json!(true);
        }
    }
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(recorded_path()).unwrap()).unwrap();
    until_same(|| {
        let dir = tempfile::tempdir().unwrap();
        differences(&ops, &want, &rust(&ops, dir.path()))
    });
}

fn without_chromium(dir: &Path, endpoint: String) -> WebSearch<Host> {
    let browser = Browser::new(
        BrowserConfig {
            chromium: dir.join("no-browser"),
            args: Vec::new(),
            idle: octipus_tools::browser::BROWSER_IDLE,
            workspace: WorkspaceConfig {
                root_path: dir.to_string_lossy().into_owned(),
                additional_paths: vec![],
                session_folders: true,
            },
        },
        Host,
    );
    WebSearch::new(
        WebSearchConfig {
            searxng_url: endpoint,
            searxng_engines: None,
        },
        Arc::new(browser),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_read_and_optional_search_work_without_a_browser() {
    let fixture = Fixture::start();
    let dir = tempfile::tempdir().unwrap();
    let root = format!("http://site.test:{}", fixture.port);
    let group = without_chromium(dir.path(), format!("http://127.0.0.1:{}", fixture.port))
        .with_egress(Arc::new(TestPolicy(
            json!({"rules":[{"action":"deny","host":"denied.test"}]}),
        )));
    let (results, batch) = tokio::task::spawn_blocking(move || {
        let ctx = ToolContext::default();
        let run =
            |tool: &str, args: Value| group.run(tool, args.as_object().unwrap(), &ctx).unwrap();
        (
            run("search", json!({"query":"documentation","max_results":2})),
            run(
                "fetch_page",
                json!({"url":format!("{root}/article"),"additional_urls":[
            format!("{root}/redirect?to=http://denied.test:{}/article",fixture.port),
            "http://127.0.0.2/private",
            format!("{root}/long")
        ],"max_length":120}),
            ),
        )
    })
    .await
    .unwrap();
    assert_eq!(results["resultCount"], 2);
    let pages = batch["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 4);
    assert_eq!(pages[0]["title"], "Article", "{batch}");
    assert_eq!(pages[0]["extraction"], "http");
    assert!(
        pages[1]["error"].as_str().unwrap().contains("denied.test"),
        "{batch}"
    );
    assert!(pages[2]["error"].is_string());
    assert_eq!(pages[3]["source"], 4);
    assert_eq!(pages[3]["textLength"], 120);
    assert_eq!(pages[3]["truncated"], true);
}

/// Opt-in external smoke check, independent of server configuration and browser caches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "uses public internet"]
async fn live_native_search_without_docker_or_browser() {
    let dir = tempfile::tempdir().unwrap();
    let group = without_chromium(dir.path(), String::new());
    tokio::task::spawn_blocking(move || {
        let ctx = ToolContext::default();
        let result = group
            .run(
                "search",
                json!({"query":"Rust programming language documentation"})
                    .as_object()
                    .unwrap(),
                &ctx,
            )
            .unwrap();
        eprintln!(
            "provider={} count={}",
            result["method"], result["resultCount"]
        );
        assert!(result["resultCount"].as_u64().unwrap() > 0);
        let page = group
            .run(
                "fetch_page",
                json!({"url":"https://docs.python.org/3/library/pathlib.html"})
                    .as_object()
                    .unwrap(),
                &ctx,
            )
            .unwrap();
        assert_eq!(page["extraction"], "http");
        assert!(page["title"].as_str().unwrap().contains("pathlib"));
    })
    .await
    .unwrap();
}
