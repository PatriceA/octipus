//! Browser parity: calls recorded from Node's `BrowserTool` (Playwright, the
//! egress proxy, `keepToolImage`) run through `octipus_tools::Browser`
//! (chromiumoxide and the native egress proxy), each against a fresh fixture
//! server (tests/browser-fixture.py on 127.0.0.1 and 127.0.0.2) and the same
//! Chromium binary. The answers (results, errors, page-state questions asked)
//! and the requests that reached the fixture must be equal.
//! `fixtures/browser.json` is Node's side, recorded from the pinned reference.
//! The tests need a Chromium (`OCTIPUS_TEST_CHROMIUM`, else the newest in
//! Playwright's cache) and `python3`.
//!
//! Normalized on both sides: the fixture port (`{P}`), page ids (`{page:N}`),
//! generated file names (`<uuid>`), image and PDF bytes and sizes (two launches
//! render to different bytes), errors to their first line (Playwright appends a
//! call log), and the fixture log without the favicon requests Chromium makes
//! on its own schedule.
//!
//! Every test that launches Chromium runs under `watchdog`: in a child copy of
//! this binary with a deadline, so a hang anywhere (a CDP reply, a blocking
//! task the runtime's drop waits for) fails the test instead of the whole
//! serial gate.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::many_single_char_names
)]

use crate::saved;
use std::collections::HashMap;
use std::io::{BufRead as _, BufReader};
use std::io::{Read as _, Seek as _, Write as _};
use std::net::IpAddr;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use octipus_models::ssrf::{is_private_ip, system_resolve};
use octipus_tools::browser::{BrowserHost, SavedLogin};
use octipus_tools::git::{Denial, EgressJudge, EgressTarget};
use octipus_tools::{
    Browser, BrowserConfig, ToolContext, ToolGroup, WebSearch, WebSearchConfig, WorkspaceConfig,
};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());
const USER: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_USER: &str = "22222222-2222-3333-4444-555555555555";
const HOST_RULES: &str = "--host-resolver-rules=MAP private.test 127.0.0.2, MAP rebind.test 127.0.0.2, MAP *.test 127.0.0.1";

/// Set in a watchdog child to its run's token.
const WATCHDOG: &str = "OCTIPUS_TEST_WATCHDOG";

/// What a supervised run left behind.
struct Supervised {
    /// `None`: killed at the deadline.
    status: Option<ExitStatus>,
    /// The run's processes still alive after it ended, killed (`pid cmdline`).
    killed: Vec<String>,
    /// Still alive after that: should be empty.
    remaining: Vec<String>,
    /// The child's stdout and stderr.
    log: String,
}

/// One live process, from `/proc/<pid>/stat`.
struct Proc {
    pid: i32,
    ppid: i32,
    pgrp: i32,
    /// Clock ticks after boot: with `pid`, an identity a reused pid cannot fake.
    start: u64,
}

fn procs() -> Vec<Proc> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(Result::ok)
        .filter_map(|e| {
            let pid: i32 = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // After `(comm)`: state, ppid, pgrp, …, starttime (field 22).
            let f: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
            (f.first() != Some(&"Z")).then_some(())?; // zombies are dead already
            Some(Proc {
                pid,
                ppid: f.get(1)?.parse().ok()?,
                pgrp: f.get(2)?.parse().ok()?,
                start: f.get(19)?.parse().ok()?,
            })
        })
        .collect()
}

/// The run's processes: the root's group (`process_group(0)` makes it the
/// root's pid), every descendant seen so far (added to `seen` here, so one
/// that later detaches with `setsid`, as Playwright's browser does, or
/// hides its environ, as Chromium does, stays the run's after its parent
/// dies), and any carrying `marker` in its environment.
fn owned(root: i32, marker: &str, seen: &mut Vec<(i32, u64)>) -> Vec<Proc> {
    let all = procs();
    // Every live process already seen is a parent too: a seen process may
    // fork again on any later poll.
    let mut parents: Vec<i32> = std::iter::once(root)
        .chain(
            all.iter()
                .filter(|p| seen.contains(&(p.pid, p.start)))
                .map(|p| p.pid),
        )
        .collect();
    loop {
        let before = seen.len();
        for p in &all {
            if parents.contains(&p.ppid) && !seen.contains(&(p.pid, p.start)) {
                seen.push((p.pid, p.start));
                parents.push(p.pid);
            }
        }
        if seen.len() == before {
            break;
        }
    }
    all.into_iter()
        .filter(|p| {
            p.pgrp == root
                || seen.contains(&(p.pid, p.start))
                || std::fs::read(format!("/proc/{}/environ", p.pid))
                    .is_ok_and(|env| env.split(|b| *b == 0).any(|var| var == marker.as_bytes()))
        })
        .collect()
}

/// Runs `test` alone in a child copy of this binary and waits at most
/// `deadline`. Afterwards (passed, failed or overdue) it kills every process
/// the run owns (`owned`) until none is left (a dying parent may still fork)
/// or 5 s pass, and only those.
fn supervise(test: &str, deadline: Duration, env: &[(&str, &str)]) -> Supervised {
    let marker = format!("{WATCHDOG}={}", uuid::Uuid::new_v4());
    let mut out = tempfile::tempfile().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("browser_parity::{test}"),
            "--exact",
            "--test-threads=1",
        ])
        .env(WATCHDOG, &marker[WATCHDOG.len() + 1..])
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out.try_clone().unwrap())
        .process_group(0)
        .spawn()
        .unwrap();
    let root = i32::try_from(child.id()).unwrap();
    let mut seen = Vec::new();
    let start = Instant::now();
    let status = loop {
        owned(root, &marker, &mut seen);
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if start.elapsed() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let describe = |p: &Proc| {
        let cmd = std::fs::read(format!("/proc/{}/cmdline", p.pid)).unwrap_or_default();
        format!(
            "{} {}",
            p.pid,
            String::from_utf8_lossy(&cmd).replace('\0', " ").trim_end()
        )
    };
    let mut killed = Vec::new();
    let mut remaining = Vec::new();
    for round in 0..=50 {
        remaining = owned(root, &marker, &mut seen);
        if remaining.is_empty() || round == 50 {
            break;
        }
        for p in &remaining {
            let line = describe(p);
            if let Some(pid) = rustix::process::Pid::from_raw(p.pid) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
            if !killed.contains(&line) {
                killed.push(line);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut log = String::new();
    out.rewind().unwrap();
    let _ = out.read_to_string(&mut log);
    Supervised {
        status,
        killed,
        remaining: remaining.iter().map(describe).collect(),
        log,
    }
}

/// Orphans of the run reparent to its root instead of init, so a process
/// forked and orphaned between two polls is still found by ppid.
fn become_subreaper() {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))
        .expect("PR_SET_CHILD_SUBREAPER");
}

/// In a watchdog child: true, run the test body. Otherwise supervises `test`
/// in a child, panics unless it passed within `deadline`, and returns false.
fn watchdog(test: &str, deadline: Duration) -> bool {
    if std::env::var_os(WATCHDOG).is_some() {
        become_subreaper();
        return true;
    }
    // Each test body runs in its own child process, so the lock that keeps
    // Chromium runs (and the process-wide `leftover` scan) apart must be held
    // here in the parent, around the whole supervised child.
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let run = supervise(test, deadline, &[]);
    let Supervised {
        status,
        killed,
        remaining,
        log,
    } = run;
    assert!(remaining.is_empty(), "{test}: could not kill {remaining:?}");
    match status {
        None => panic!("{test} exceeded its {deadline:?} deadline; killed {killed:?}\n{log}"),
        Some(s) if !s.success() => panic!("{test} failed ({s}); killed {killed:?}\n{log}"),
        Some(_) if !killed.is_empty() => eprintln!("{test} passed; killed leftovers {killed:?}"),
        Some(_) => {
            // Keep observational benchmark evidence from a successful child;
            // ordinary browser replies remain in the child's private log.
            for line in log
                .lines()
                .filter(|line| line.starts_with("selector workload"))
            {
                eprintln!("{line}");
            }
        }
    }
    false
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

    async fn decide_page_state(
        &self,
        _ctx: &ToolContext,
        state: Value,
        questions: Value,
    ) -> Option<Value> {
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
    let p9 = "{page:9}";
    let sem_log = || ev(p9, "document.getElementById('log').textContent");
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
        // Playwright's selector engines and actionability (item 3g-1d-2).
        call("open", json!({ "url": s("/semantics") })),
        call("click", json!({ "pageId": p9, "selector": "text=Open" })),
        call(
            "click",
            json!({ "pageId": p9, "selector": "div:has-text(\"Beta\") >> role=button" }),
        ),
        call(
            "click",
            json!({ "pageId": p9, "selector": "role=button[name=\"Save draft\"]" }),
        ),
        call(
            "click",
            json!({ "pageId": p9, "selector": "#card2 >> text=Open" }),
        ),
        call(
            "click",
            json!({ "pageId": p9, "selector": "#card >> xpath=.//button" }),
        ),
        call(
            "click",
            json!({ "pageId": p9, "selector": "button:has-text(\"Open\") >> nth=1" }),
        ),
        call(
            "get_text",
            json!({ "pageId": p9, "selector": "text=\"Beta\"" }),
        ),
        call(
            "get_html",
            json!({ "pageId": p9, "selector": "#card2:has(button)" }),
        ),
        call(
            "wait_for",
            json!({ "pageId": p9, "selector": "role=button[name=/save/i]", "state": "visible" }),
        ),
        call(
            "wait_for",
            json!({ "pageId": p9, "selector": "role=link >> nth=3", "state": "detached" }),
        ),
        call("click", json!({ "pageId": p9, "selector": "foo=bar" })),
        call(
            "click",
            json!({ "pageId": p9, "selector": "role=button[foo]" }),
        ),
        call("hover", json!({ "pageId": p9, "selector": "text=Alpha" })),
        sem_log(),
        // Hidden behind #cover until 1 s after #arm: the click waits for the
        // hit target instead of landing on the cover.
        call("click", json!({ "pageId": p9, "selector": "#arm" })),
        call("click", json!({ "pageId": p9, "selector": "#covered" })),
        sem_log(),
        // HTML5 drag and drop (Input.setInterceptDrags).
        call(
            "drag",
            json!({ "pageId": p9, "sourceSelector": "#drag", "targetSelector": "#drop" }),
        ),
        sem_log(),
        // A link click waits for the navigation it started.
        call(
            "click",
            json!({ "pageId": p9, "selector": "text=go to page 2" }),
        ),
        call("get_text", json!({ "pageId": p9, "selector": "#p2" })),
        call("close", json!({ "pageId": p9 })),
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
                        // This fixture captures the retired backend's handlers.
                        .filter(|h| !matches!(h.name, "observe" | "list_tabs"))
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

/// Chromium processes of this run still alive with a profile of `prefix`.
/// Only this process's descendants count: callers run in a watchdog child
/// (a subreaper, so orphans reparent here), and a host-wide scan would see
/// Chromiums of concurrent lanes or a running Octipus.
fn leftover(prefix: &str) -> Vec<String> {
    let all = procs();
    let mut ours = vec![i32::try_from(std::process::id()).unwrap()];
    loop {
        let before = ours.len();
        for p in &all {
            if ours.contains(&p.ppid) && !ours.contains(&p.pid) {
                ours.push(p.pid);
            }
        }
        if ours.len() == before {
            break;
        }
    }
    all.iter()
        .filter(|p| ours[1..].contains(&p.pid))
        .filter_map(|p| {
            let cmd = std::fs::read(format!("/proc/{}/cmdline", p.pid)).ok()?;
            let line = format!(
                "{} {}",
                p.pid,
                String::from_utf8_lossy(&cmd).replace('\0', " ")
            );
            (line.contains(prefix) && line.contains("chrome")).then_some(line)
        })
        .collect()
}

/// Runs of one comparison; see [`same`].
const ATTEMPTS: usize = 3;

/// The differing answers of two runs, one line each.
fn differences(ops: &[Value], want: &Value, got: &Value) -> Vec<String> {
    let (want, got) = (want.as_array().unwrap(), got.as_array().unwrap());
    assert_eq!(want.len(), got.len(), "answer count");
    want.iter()
        .zip(got)
        .enumerate()
        .filter(|(_, (w, g))| untimed(w) != untimed(g))
        .map(|(i, (w, g))| format!("#{i} {}\n  node: {w}\n  rust: {g}", ops[i]))
        .collect()
}

/// The fixture home page removes `#gone` ("vanishing") and adds `#later`
/// ("late") 300 ms after it loads. The page-state snapshot taken right after
/// `open` lands on either side of that timer depending on load, in Node as
/// in Rust, so those two lines of a page-state `text` are not compared, nor
/// the blank line that sets the added one off at the end.
fn untimed(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(untimed).collect()),
        Value::Object(o) => {
            let page_state = o.contains_key("url") && o.contains_key("title");
            Value::Object(
                o.iter()
                    .map(|(k, x)| match (k.as_str(), x) {
                        ("text", Value::String(t)) if page_state => (
                            k.clone(),
                            json!(
                                t.lines()
                                    .filter(|l| *l != "vanishing" && *l != "late")
                                    .collect::<Vec<_>>()
                                    .join("\n")
                                    .trim_end()
                            ),
                        ),
                        _ => (k.clone(), untimed(x)),
                    })
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

#[test]
fn page_state_text_ignores_only_the_timed_lines() {
    let state =
        |t: &str| json!([{ "decided": [{ "state": { "url": "u", "title": "t", "text": t } }] }]);
    let ops = [json!({ "tool": "#log" })];
    assert!(differences(&ops, &state("a\nvanishing\nb"), &state("a\nb\nlate")).is_empty());
    // As Chromium gives it: the appended paragraph brings a blank line.
    let (early, late) = (
        "dst\nvanishing\nto page 2\n\nbottom",
        "dst\nto page 2\n\nbottom\n\nlate",
    );
    assert!(differences(&ops, &state(early), &state(late)).is_empty());
    assert_eq!(
        differences(
            &ops,
            &state(early),
            &state("dst\nto page 2\nbottom\n\nlate")
        )
        .len(),
        1
    );
    assert_eq!(
        differences(&ops, &state("a\nvanishing"), &state("b")).len(),
        1
    );
}

/// Runs `run` (Node's answers, Rust's answers) until both agree, at most
/// [`ATTEMPTS`] times, and returns the agreeing pair. Chromium aborts a
/// navigation with `net::ERR_NETWORK_CHANGED` when the host's interfaces
/// change (containers of concurrent tests or lanes coming and going), on
/// either side and at random; a later answer of the same run may then differ
/// too. Only a run with that abort in a difference is retried; any other
/// difference fails at once, and a genuine one also reproduces on the retry.
fn same(ops: &[Value], mut run: impl FnMut() -> (Value, Value)) -> (Value, Value) {
    for n in 1.. {
        let (want, got) = run();
        let diffs = differences(ops, &want, &got);
        if diffs.is_empty() {
            return (want, got);
        }
        let aborted = diffs.iter().any(|d| d.contains("net::ERR_NETWORK_CHANGED"));
        assert!(
            aborted && n < ATTEMPTS,
            "{} differences:\n{}",
            diffs.len(),
            diffs.join("\n")
        );
        eprintln!(
            "attempt {n}: {} differences after a Chromium network change, retrying",
            diffs.len()
        );
    }
    unreachable!()
}

#[test]
fn only_network_change_differences_are_retried() {
    let ops = [json!({ "tool": "open" })];
    let ok = json!([{ "error": "refused" }]);
    let aborted = json!([{ "error": "page.goto: net::ERR_NETWORK_CHANGED at x" }]);
    let mut runs = 0;
    same(&ops, || {
        runs += 1;
        let got = if runs == 1 { &aborted } else { &ok };
        (ok.clone(), got.clone())
    });
    assert_eq!(runs, 2, "a network-change abort is retried");

    let mut runs = 0;
    let genuine = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        same(&ops, || {
            runs += 1;
            (ok.clone(), json!([{ "error": "other" }]))
        })
    }));
    assert!(genuine.is_err());
    assert_eq!(runs, 1, "a genuine difference is not retried");

    let mut runs = 0;
    let persistent = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        same(&ops, || {
            runs += 1;
            (ok.clone(), aborted.clone())
        })
    }));
    assert!(persistent.is_err());
    assert_eq!(runs, ATTEMPTS, "retries are bounded");
}

#[test]
fn retry_accepts_either_peer_and_last_attempt_recovery() {
    let ops = [json!({ "tool": "open" })];
    let ok = json!([{ "result": { "url": "http://site.test/" } }]);
    let aborted = json!([{ "error": "page.goto: net::ERR_NETWORK_CHANGED at x" }]);
    for abort_on_node in [true, false] {
        let mut runs = 0;
        let (want, got) = same(&ops, || {
            runs += 1;
            if runs == ATTEMPTS {
                (ok.clone(), ok.clone())
            } else if abort_on_node {
                (aborted.clone(), ok.clone())
            } else {
                (ok.clone(), aborted.clone())
            }
        });
        assert_eq!(runs, ATTEMPTS, "last allowed attempt may recover");
        assert_eq!(want, ok);
        assert_eq!(got, ok);
    }

    // An agreeing error is already parity; it must not trigger more work.
    let mut runs = 0;
    let (want, got) = same(&ops, || {
        runs += 1;
        (aborted.clone(), aborted.clone())
    });
    assert_eq!(runs, 1);
    assert_eq!(want, aborted);
    assert_eq!(got, aborted);
}

/// Exercise selector parsing and state boundaries in a fresh document. Keep
/// semantic assertions as well as the differential check: two empty answers
/// must not accidentally count as parity. Timings are observations, not gates.
#[test]
fn selector_boundaries_and_shadow_dom_match_node() {
    if !watchdog(
        "selector_boundaries_and_shadow_dom_match_node",
        Duration::from_mins(2),
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let page = "{page:0}";
    let mut ops = vec![
        json!({ "tool": "#session" }),
        call("open", json!({ "url": "http://site.test:{P}/" })),
        call(
            "evaluate",
            json!({ "pageId": page, "script": r#"(() => {
            window.events = [];
            document.body.innerHTML = `<div id="host"></div>
                <button onclick="window.events.push('quoted')">a &gt;&gt; b</button>
                <span class="item">first</span><span class="item">last</span>
                <button id="hidden" hidden>hidden</button>`;
            document.querySelector('#host').attachShadow({mode: 'open'}).innerHTML =
                `<button aria-label="Shadow save" onclick="window.events.push('shadow')">Save   draft</button>`;
            return true;
        })()"# }),
        ),
        call(
            "click",
            json!({ "pageId": page, "selector": "role=button[name=\"Shadow save\"]" }),
        ),
        call(
            "click",
            json!({ "pageId": page, "selector": "#host >> text=\"Save draft\"" }),
        ),
        call(
            "click",
            json!({ "pageId": page, "selector": "text=\"a >> b\"" }),
        ),
    ];
    // Repeated reads benchmark the selector path without network or mutable
    // shared state. Exact/negative nth and shadow piercing stay observable.
    let reads_start = ops.len();
    for _ in 0..8 {
        for selector in [
            "css=.item >> nth=0",
            "css=.item >> nth=-1",
            "#host >> role=button[name=\"Shadow save\"]",
        ] {
            ops.push(call(
                "get_text",
                json!({ "pageId": page, "selector": selector }),
            ));
        }
    }
    let waits_start = ops.len();
    for (selector, state) in [
        ("#hidden", "attached"),
        ("#hidden", "hidden"),
        ("#absent", "hidden"),
        (".item >> nth=2", "detached"),
    ] {
        ops.push(call(
            "wait_for",
            json!({ "pageId": page, "selector": selector, "state": state, "timeout": 100 }),
        ));
    }
    let errors_start = ops.len();
    for (selector, state) in [
        ("#hidden", "visible"),
        ("#hidden", "detached"),
        (".item >> nth=2", "attached"),
        ("css=[", "attached"),
        ("unknown_engine=value", "attached"),
        ("role=button[unsupported=true]", "attached"),
    ] {
        ops.push(call(
            "wait_for",
            json!({ "pageId": page, "selector": selector, "state": state, "timeout": 100 }),
        ));
    }
    ops.push(call(
        "evaluate",
        json!({ "pageId": page, "script": "window.events" }),
    ));
    let (want, got) = same(&ops, || {
        let started = Instant::now();
        let want = saved::saved("browser", "selectors and shadow DOM");
        let got = rust(&ops, dir.path());
        eprintln!(
            "selector workload (24 repeated reads plus actions/boundaries, launch and shutdown included): {:?}",
            started.elapsed()
        );
        (want, got)
    });
    for answers in [&want, &got] {
        for offset in 0..24 {
            assert_eq!(
                answers[reads_start + offset]["result"]["text"],
                ["first", "last", "Save   draft"][offset % 3]
            );
        }
        for index in waits_start..errors_start {
            assert!(answers[index].get("error").is_none(), "{}", answers[index]);
        }
        for index in errors_start..ops.len() - 1 {
            assert!(
                answers[index]["error"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "{}",
                answers[index]
            );
        }
        assert_eq!(
            answers[ops.len() - 1]["result"]["result"],
            json!(["shadow", "shadow", "quoted"])
        );
    }
    assert!(leftover("octipus-chromium-").is_empty());
    assert!(leftover("playwright_chromiumdev_profile").is_empty());
}

/// A moving target is replaced while it is disabled. Clicking must resolve
/// the replacement and wait for its final stable position before dispatch.
#[test]
fn actionability_waits_for_stable_replacement_like_node() {
    if !watchdog(
        "actionability_waits_for_stable_replacement_like_node",
        Duration::from_mins(2),
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let page = "{page:0}";
    let ops = vec![
        json!({ "tool": "#session" }),
        call("open", json!({ "url": "http://site.test:{P}/" })),
        call(
            "evaluate",
            json!({ "pageId": page, "script": r#"(() => {
            window.events = [];
            window.settled = false;
            document.body.innerHTML = `<button id="arm">arm</button>
                <button id="target" disabled style="position:absolute;top:80px;left:0px"
                    onclick="window.events.push({settled:window.settled,replaced:this.dataset.replaced})">target</button>`;
            document.querySelector('#arm').onclick = () => {
                let frames = 0;
                function move() {
                    let target = document.querySelector('#target');
                    if (++frames === 10) {
                        const replacement = target.cloneNode(true);
                        replacement.dataset.replaced = 'yes';
                        target.replaceWith(replacement);
                        target = replacement;
                        target.disabled = false;
                    }
                    target.style.left = `${frames * 3}px`;
                    if (frames < 45) requestAnimationFrame(move);
                    else window.settled = true;
                }
                requestAnimationFrame(move);
            };
            return true;
        })()"# }),
        ),
        call("click", json!({ "pageId": page, "selector": "#arm" })),
        call("click", json!({ "pageId": page, "selector": "#target" })),
        call(
            "evaluate",
            json!({ "pageId": page, "script": "window.events" }),
        ),
    ];
    let (want, got) = same(&ops, || {
        (
            saved::saved("browser", "stable replacement"),
            rust(&ops, dir.path()),
        )
    });
    for answers in [&want, &got] {
        assert_eq!(
            answers[5]["result"]["result"],
            json!([{ "settled": true, "replaced": "yes" }])
        );
    }
    assert!(leftover("octipus-chromium-").is_empty());
    assert!(leftover("playwright_chromiumdev_profile").is_empty());
}

#[test]
fn rust_matches_the_recorded_fixture() {
    if !watchdog("rust_matches_the_recorded_fixture", Duration::from_mins(5)) {
        return;
    }
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let ops = ops();
    let want: Value =
        serde_json::from_str(&std::fs::read_to_string(recorded_path()).unwrap()).unwrap();
    same(&ops, || (want.clone(), rust(&ops, dir.path())));
    // Every Chromium this test launched is gone once the group shut down.
    assert!(
        leftover("octipus-chromium-").is_empty(),
        "{:?}",
        leftover("octipus-chromium-")
    );
}

#[test]
fn browser_saved_login_checks_use_the_executed_context() {
    if !watchdog(
        "browser_saved_login_checks_use_the_executed_context",
        Duration::from_secs(60),
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let answers = rust(
        &[
            json!({ "tool": "#session" }),
            json!({ "tool": "#env", "logins": { "site": {
            "origin": "http://site.test:{P}",
            "username": "Fixture Home",
            "password": "review-secret"
        } } }),
            call(
                "open",
                json!({ "url": "http://site.test:{P}/form", "contextId": "login" }),
            ),
            call(
                "fill_login",
                json!({
                    "credential": "site",
                    "pageId": "{page:0}",
                    "usernameSelector": "#user",
                    "passwordSelector": "#pass"
                }),
            ),
            call(
                "evaluate",
                json!({
                    "pageId": ["{page:0}"],
                    "script": "document.getElementById('pass').value"
                }),
            ),
            call("open", json!({ "url": "http://site.test:{P}/" })),
            call(
                "open",
                json!({
                    "url": "http://site.test:{P}/",
                    "contextId": "login",
                    "pageId": "{page:1}"
                }),
            ),
        ],
        dir.path(),
    );
    assert_eq!(answers[3]["result"]["filled"], true, "{answers}");
    assert!(
        answers[4]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("saved Login"),
        "{answers}"
    );
    assert_eq!(answers[5]["result"]["title"], "Fixture Home", "{answers}");
    assert_eq!(
        answers[6]["result"]["title"], "[REDACTED_CREDENTIAL]",
        "{answers}"
    );
}

#[test]
fn browser_popup_tabs_respect_context_ownership() {
    if !watchdog(
        "browser_popup_tabs_respect_context_ownership",
        Duration::from_secs(60),
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::start();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let browser = Arc::new(Browser::new(
        BrowserConfig {
            chromium: chromium(),
            args: vec![HOST_RULES.into()],
            idle: octipus_tools::browser::BROWSER_IDLE,
            workspace: WorkspaceConfig {
                root_path: dir.path().join("workspace").to_string_lossy().into_owned(),
                additional_paths: Vec::new(),
                session_folders: true,
            },
        },
        Host::default(),
    ));
    let owner = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let other = ToolContext {
        user_id: format!("{USER}-other"),
        ..ToolContext::default()
    };
    let run = |name: &'static str, args: Value, ctx: ToolContext| {
        let group = browser.clone();
        let args = args.as_object().cloned().unwrap();
        runtime
            .block_on(async {
                tokio::task::spawn_blocking(move || group.run(name, &args, &ctx)).await
            })
            .unwrap()
    };
    let verify = || -> Result<(), Box<dyn std::error::Error>> {
        let url = format!("http://site.test:{}/", fixture.port);
        let first = run("open", json!({ "url": url }), owner.clone())?;
        let callback =
            format!("{url}page2?scope=public&code=popup-secret#id_token=fragment-secret");
        let displayed = format!("{url}page2?scope=public");
        let remote = run("open", json!({ "url": url }), other.clone())?;
        assert!(run("list_tabs", json!({ "pageId": first["pageId"] }), other).is_err());
        run(
            "evaluate",
            json!({
                "pageId": first["pageId"],
                "script": format!("window.open({}); true", json!(callback))
            }),
            owner.clone(),
        )?;
        let mut tabs = Value::Null;
        for _ in 0..20 {
            tabs = run(
                "list_tabs",
                json!({ "pageId": first["pageId"] }),
                owner.clone(),
            )?;
            if tabs["tabs"]
                .as_array()
                .is_some_and(|tabs| tabs.iter().any(|tab| tab["url"] == displayed))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let tabs = tabs["tabs"].as_array().ok_or("tabs missing")?;
        assert_eq!(tabs.len(), 2);
        assert!(tabs.iter().all(|tab| tab["pageId"] != remote["pageId"]));
        let popup = tabs
            .iter()
            .find(|tab| tab["pageId"] != first["pageId"])
            .ok_or("popup missing")?;
        assert_eq!(popup["url"], displayed);
        assert!(!popup.to_string().contains("popup-secret"));
        assert!(!popup.to_string().contains("fragment-secret"));
        run("close", json!({ "pageId": first["pageId"] }), owner.clone())?;
        let result = run(
            "navigate",
            json!({
                "pageId": popup["pageId"],
                "url": callback
            }),
            owner.clone(),
        )?;
        assert_eq!(result["url"], displayed);
        let next = run(
            "navigate",
            json!({"pageId":popup["pageId"], "url":url}),
            owner.clone(),
        )?;
        assert_eq!(next["url"], url);
        run("close", json!({ "pageId": popup["pageId"] }), owner)?;
        Ok(())
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(verify));
    runtime.block_on(browser.shutdown());
    result.unwrap().unwrap();
}

/// Chromium dies under an open page (a crash, the OOM killer): the next call
/// fails with an explicit browser-exit error within a bound instead of
/// waiting forever on a CDP reply, shutdown reaps the dead process, and the
/// group relaunches on the next call.
#[test]
fn early_browser_exit_fails_bounded_and_reaps_the_child() {
    if !watchdog(
        "early_browser_exit_fails_bounded_and_reaps_the_child",
        Duration::from_mins(2),
    ) {
        return;
    }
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

/// Node's `sharedChromium`: `browser` and `websearch` drive one headless
/// Chromium, which closes once neither used it for the idle time (5 min in
/// production, 2 s here) and relaunches on the next call.
#[test]
fn browser_and_websearch_share_one_chromium_closed_when_idle() {
    if !watchdog(
        "browser_and_websearch_share_one_chromium_closed_when_idle",
        Duration::from_mins(2),
    ) {
        return;
    }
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
        idle: Duration::from_secs(2),
        workspace: WorkspaceConfig {
            root_path: dir.path().join("ws").to_string_lossy().into_owned(),
            additional_paths: Vec::new(),
            session_folders: true,
        },
    };
    let browser = Arc::new(Browser::new(config, Host::default()));
    let search = Arc::new(WebSearch::new(
        WebSearchConfig {
            searxng_url: "http://localhost:8888".into(),
            searxng_engines: None,
        },
        Arc::clone(&browser),
    ));
    let ctx = ToolContext {
        user_id: USER.into(),
        ..ToolContext::default()
    };
    let run = |group: Arc<dyn ToolGroup>, name: &'static str, args: Value| {
        let args = args.as_object().cloned().unwrap();
        let ctx = ctx.clone();
        rt.block_on(async move {
            tokio::task::spawn_blocking(move || group.run(name, &args, &ctx))
                .await
                .unwrap()
        })
        .unwrap()
    };
    // Main Chromium processes this binary launched (not their renderers).
    let chromiums = || {
        let out = Command::new("pgrep")
            .args([
                "-P",
                &std::process::id().to_string(),
                "-af",
                "octipus-chromium-",
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.contains("--type="))
            .count()
    };
    let url = format!("http://site.test:{}/", fixture.port);
    let opened = run(browser.clone(), "open", json!({ "url": url }));
    assert_eq!(opened["title"], "Fixture Home");
    let fetched = run(
        search.clone(),
        "fetch_page",
        json!({ "url": url, "render": true }),
    );
    assert!(fetched.to_string().contains("Hello fixture"), "{fetched}");
    assert_eq!(chromiums(), 1, "browser and websearch share one Chromium");
    let idle_deadline = Instant::now() + Duration::from_secs(15);
    while chromiums() != 0 && Instant::now() < idle_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(chromiums(), 0, "the idle Chromium is closed");
    let again = run(
        search.clone(),
        "fetch_page",
        json!({ "url": url, "render": true }),
    );
    assert!(again.to_string().contains("Hello fixture"), "{again}");
    assert_eq!(chromiums(), 1, "the next call relaunches it");
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(20), search.shutdown())
            .await
            .expect("shutdown is bounded");
    });
    assert!(
        leftover("octipus-chromium-").is_empty(),
        "{:?}",
        leftover("octipus-chromium-")
    );
}

/// The watchdog itself: a run stuck where the browser calls got stuck (a
/// timed-out `spawn_blocking` the runtime's drop then waits for forever),
/// holding a fixture and a helper in its own process group, fails at its
/// deadline with every process it started gone.
#[test]
fn watchdog_fails_a_stalled_run_at_its_deadline_and_kills_what_it_started() {
    let start = Instant::now();
    let run = supervise(
        "stalled_probe",
        Duration::from_secs(5),
        &[("OCTIPUS_TEST_STALL", "1")],
    );
    let took = start.elapsed();
    assert!(
        run.status.is_none(),
        "not stalled: {:?}\n{}",
        run.status,
        run.log
    );
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert!(run.remaining.is_empty(), "{:?}", run.remaining);
    // The fixture exits on its own when its stdin closes with the run; the
    // detached helper would outlive it but for the watchdog.
    assert!(
        run.killed.iter().any(|l| l.contains("sleep 600")),
        "{:?}",
        run.killed
    );
    // Forked by an already-seen parent, detached and with an empty
    // environment: found only through the seen parent (or, once orphaned,
    // through the subreaper root).
    assert!(
        run.killed.iter().any(|l| l.ends_with(" sleep 601")), // not its sh -c parent
        "{:?}",
        run.killed
    );
}

/// Stalls only under the watchdog test above; passes at once otherwise.
#[test]
fn stalled_probe() {
    if std::env::var_os("OCTIPUS_TEST_STALL").is_none() {
        return;
    }
    let _fixture = Fixture::start();
    // Detached, as Playwright starts its browser: out of the run's group.
    // Never waited on: the watchdog has to kill it.
    #[allow(clippy::zombie_processes)]
    let _helper = Command::new("sleep")
        .arg("600")
        .process_group(0)
        .spawn()
        .unwrap();
    become_subreaper();
    // Seen on the first poll; forks the detached, environment-less helper
    // only a second later. `; :` keeps sh from exec'ing it in place.
    #[allow(clippy::zombie_processes)]
    let _late = Command::new("sh")
        .args(["-c", "sleep 1; env -i setsid sleep 601; :"])
        .spawn()
        .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _ = rt.block_on(async {
        let stuck = tokio::task::spawn_blocking(|| {
            loop {
                std::thread::park();
            }
        });
        tokio::time::timeout(Duration::from_millis(200), stuck)
            .await
            .unwrap_or_else(|_| panic!("stalled"))
    });
}

#[test]
fn hosts_follow_the_fixture_map() {
    let map: HashMap<&str, &str> = HOSTS.into_iter().collect();
    assert_eq!(map["private.test"], "127.0.0.2");
    assert!(!private_ip("127.0.0.1".parse().unwrap()) && private_ip("127.0.0.2".parse().unwrap()));
}

/// Always reap explicit test helpers, including when an ownership assertion fails.
struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct HelperGroup(i32);

impl Drop for HelperGroup {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .status();
    }
}

#[test]
fn owned_rewalks_seen_parents_and_rejects_stale_identities() {
    if !watchdog(
        "owned_rewalks_seen_parents_and_rejects_stale_identities",
        Duration::from_secs(20),
    ) {
        return;
    }
    let marker = format!("{WATCHDOG}={}", uuid::Uuid::new_v4());
    let mut parent = Helper(
        Command::new("sh")
            .args(["-c", "read go; sleep 601 & echo $!; wait"])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let parent_pid = i32::try_from(parent.0.id()).unwrap();
    // The shell waits for its child. Kill that exact process group on drop,
    // including when a mutation deliberately makes discovery miss the child.
    let _group = HelperGroup(parent_pid);
    let identity = procs().into_iter().find(|p| p.pid == parent_pid).unwrap();
    // Neither a real process group nor a real parent: only recorded identities
    // and the exact marker can qualify a process in this test.
    let root = i32::MAX;
    let mut seen = vec![(parent_pid, identity.start)];
    let first = owned(root, &marker, &mut seen);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].pid, parent_pid);

    parent.0.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
    let mut line = String::new();
    BufReader::new(parent.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let child_pid: i32 = line.trim().parse().unwrap();
    let found = owned(root, &marker, &mut seen);
    assert!(
        found.iter().any(|p| p.pid == child_pid),
        "late child missed"
    );
    assert!(
        found
            .iter()
            .all(|p| [parent_pid, child_pid].contains(&p.pid))
    );

    let mut stale = vec![(parent_pid, identity.start.wrapping_add(1))];
    assert!(owned(root, &marker, &mut stale).is_empty());
}

#[test]
fn watchdog_cleans_success_and_failure_without_killing_unrelated_processes() {
    let mut unrelated = Helper(
        Command::new("sleep")
            .arg("602")
            .env_clear()
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    for mode in ["success", "panic"] {
        let start = Instant::now();
        let run = supervise(
            "completion_probe",
            Duration::from_secs(10),
            &[("OCTIPUS_TEST_COMPLETION", mode)],
        );
        assert_eq!(
            run.status.unwrap().success(),
            mode == "success",
            "{}",
            run.log
        );
        assert!(run.remaining.is_empty(), "{:?}", run.remaining);
        assert!(
            run.killed.iter().any(|p| p.ends_with(" sleep 603")),
            "{:?}",
            run.killed
        );
        assert!(
            unrelated.0.try_wait().unwrap().is_none(),
            "foreign helper killed"
        );
        eprintln!(
            "watchdog {mode} completion and cleanup: {:?}",
            start.elapsed()
        );
    }
}

/// A fast exit can leave a helper before the first poll observed its ancestry.
/// Its process group still belongs to the run, even with an empty environment.
#[test]
fn completion_probe() {
    let Ok(mode) = std::env::var("OCTIPUS_TEST_COMPLETION") else {
        return;
    };
    #[allow(clippy::zombie_processes)]
    let _helper = Command::new("sleep")
        .arg("603")
        .env_clear()
        .spawn()
        .unwrap();
    assert_eq!(mode, "success", "intentional completion-probe failure");
}

/// KI #56: a hidden element waited for as `visible` times out with the
/// timeout refusal, never a different error, even while every core is busy;
/// the same element waited for as `hidden`/`attached` still succeeds under
/// that load, and nothing is left running.
#[test]
fn hidden_selector_times_out_cleanly_under_load() {
    if !watchdog(
        "hidden_selector_times_out_cleanly_under_load",
        Duration::from_mins(2),
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let page = "{page:0}";
    let mut ops = vec![
        json!({ "tool": "#session" }),
        call("open", json!({ "url": "http://site.test:{P}/" })),
        call(
            "evaluate",
            json!({ "pageId": page, "script": r#"(() => {
            document.body.innerHTML = `<button id="hidden" hidden>hidden</button>`;
            return true;
        })()"# }),
        ),
    ];
    for _ in 0..5 {
        for (state, timeout) in [("visible", 100), ("hidden", 1000), ("attached", 1000)] {
            ops.push(call(
                "wait_for",
                json!({ "pageId": page, "selector": "#hidden", "state": state, "timeout": timeout }),
            ));
        }
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let burners: Vec<_> = (0..std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get))
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut x = 0_u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                }
                x
            })
        })
        .collect();
    let started = Instant::now();
    let got = rust(&ops, dir.path());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for b in burners {
        let _ = b.join();
    }
    eprintln!(
        "hidden-selector workload under load: {:?}",
        started.elapsed()
    );
    for round in 0..5 {
        let base = 3 + round * 3;
        let err = got[base]["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("Timeout 100ms exceeded"),
            "round {round}: {}",
            got[base]
        );
        for i in [base + 1, base + 2] {
            assert!(got[i].get("error").is_none(), "round {round}: {}", got[i]);
        }
    }
    assert!(leftover("octipus-chromium-").is_empty());
}
