//! Microsoft 365 parity: the same calls run through Node's
//! `Microsoft365Tool` handlers (tests/microsoft365-peer.test.ts, under
//! vitest) and through `octipus_tools::Microsoft365`, each against a fresh
//! fake Graph (tests/fake-graph.py). Answers (results, errors, the manifest)
//! and the requests Graph saw (method, path, Authorization, Content-Type,
//! body text) must be equal. `fixtures/microsoft365.json` is Node's side,
//! recorded with `RECORD_M365_FIXTURE=1`; it keeps the check alive once src/
//! is gone. The live comparison needs the repository's `node_modules` and
//! `python3`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::zombie_processes
)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::node_reference;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;

use octipus_models::js;
use octipus_tools::microsoft365::{OAuthTokens, untrusted_source};
use octipus_tools::permissions::Level;
use octipus_tools::{Microsoft365, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/microsoft365.json")
}

/// The peer's OAuth stand-in.
struct Tokens;

impl OAuthTokens for Tokens {
    async fn valid_token(&self, user_id: &str, provider: &str) -> Result<Option<String>, String> {
        match user_id {
            "u-none" => Ok(None),
            "u-empty" => Ok(Some(String::new())),
            "u-throw" => Err("vault locked".into()),
            _ => Ok(Some(format!("tok-{provider}"))),
        }
    }
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let mut ops = vec![
        json!({ "tool": "#manifest" }),
        op("no_such_tool", json!({})),
        // mail
        op("mail_list", json!({})),
        op("mail_list", json!({ "limit": 2, "skip": 4 })),
        op("mail_list", json!({ "limit": 5 })),
        op("mail_list", json!({ "limit": "2", "skip": "3" })),
        op("mail_list", json!({ "limit": 2.5, "skip": -1 })),
        op("mail_list", json!({ "limit": null, "skip": null })),
        op("mail_list", json!({ "limit": true, "skip": [2] })),
        op("mail_list", json!({ "limit": 1e21 })),
        op(
            "mail_search",
            json!({ "query": "hello wörld & \"x\" #1/?", "limit": 3 }),
        ),
        op("mail_search", json!({ "query": "none" })),
        op("mail_search", json!({ "query": "strval", "limit": 3 })),
        op("mail_search", json!({ "query": "objval", "limit": 0 })),
        op("mail_search", json!({ "query": 42, "limit": 1, "skip": 1 })),
        op("mail_search", json!({})),
        op("mail_read", json!({ "id": "AAMk/x y" })),
        op("mail_read", json!({ "id": "err404" })),
        op("mail_read", json!({ "id": "errtext" })),
        op("mail_read", json!({ "id": "errempty" })),
        op("mail_read", json!({ "id": "e200empty" })),
        op("mail_read", json!({ "id": "enull" })),
        op("mail_read", json!({ "id": "ebom" })),
        op("mail_read", json!({ "id": "redir" })),
        op("mail_read", json!({ "id": 12 })),
        op(
            "mail_send",
            json!({ "to": "a@x.de", "subject": "Hi ü 😀", "content": "line1\nline2 \"q\" </script>\u{2028}" }),
        ),
        op(
            "mail_send",
            json!({ "to": "a@x.de", "subject": 5, "content": { "k": [1, 2.0] } }),
        ),
        op("mail_send", json!({ "to": "a@x.de" })),
        op("mail_reply", json!({ "id": "m1", "comment": "Thanks" })),
        op("mail_reply", json!({ "id": "e204", "comment": "" })),
        op("mail_folders", json!({})),
        op("mail_delete", json!({ "id": "e204" })),
        op("mail_delete", json!({ "id": "err404" })),
        op("mail_process_batch", json!({ "query": "is:unread" })),
        op(
            "mail_process_batch",
            json!({ "query": "x", "batch_size": 3, "skip": 6 }),
        ),
        op(
            "mail_process_batch",
            json!({ "query": "mixed", "batch_size": 3 }),
        ),
        op(
            "mail_process_batch",
            json!({ "query": "mixed", "batch_size": "3" }),
        ),
        op(
            "mail_process_batch",
            json!({ "query": "special", "batch_size": 3 }),
        ),
        op("mail_process_batch", json!({ "query": "none" })),
        op("mail_process_batch", json!({ "query": "strval" })),
        op("mail_process_batch", json!({ "query": "objval" })),
        op("mail_process_batch", json!({ "query": "nullmsg" })),
        op("mail_process_batch", json!({ "query": "err404" })),
        // calendar
        op("calendar_list", json!({})),
        op("calendar_events", json!({})),
        op(
            "calendar_events",
            json!({ "calendarId": "cal 1", "limit": 7 }),
        ),
        op("calendar_events", json!({ "calendarId": "", "limit": "x" })),
        op("calendar_event_get", json!({ "id": "ev1" })),
        op(
            "calendar_event_create",
            json!({ "subject": "Sync", "startDateTime": "2026-01-01T09:00:00", "endDateTime": "2026-01-01T10:00:00" }),
        ),
        op(
            "calendar_event_create",
            json!({ "calendarId": "c2", "subject": "Sync", "description": "Agenda", "startDateTime": "s", "endDateTime": "e", "timeZone": "Europe/Berlin", "attendees": " a@x.de,b@y.de ,, " }),
        ),
        op(
            "calendar_event_create",
            json!({ "subject": "S", "startDateTime": "s", "endDateTime": "e", "timeZone": null, "description": 0, "attendees": "" }),
        ),
        op(
            "calendar_event_create",
            json!({ "subject": "S", "startDateTime": "s", "endDateTime": "e", "attendees": ["a@x.de"] }),
        ),
        op(
            "calendar_event_create",
            json!({ "subject": "S", "startDateTime": "s", "endDateTime": "e", "attendees": 5 }),
        ),
        op("calendar_event_create", json!({ "subject": "S" })),
        op("calendar_event_update", json!({ "id": "ev1" })),
        op(
            "calendar_event_update",
            json!({ "id": "ev1", "subject": "New", "description": "D", "startDateTime": "s", "endDateTime": "e", "timeZone": "Asia/Tokyo" }),
        ),
        op(
            "calendar_event_update",
            json!({ "id": "ev1", "endDateTime": "e" }),
        ),
        op("calendar_event_delete", json!({ "id": "e204" })),
        // OneDrive
        op("drive_list", json!({})),
        op("drive_list", json!({ "limit": 3 })),
        op("drive_search", json!({ "query": "Q3 report's (draft)" })),
        op("drive_download", json!({ "id": "doc1" })),
        op("drive_download", json!({ "id": "bin" })),
        op("drive_download", json!({ "id": "err404" })),
        op("drive_download", json!({ "id": "errtext" })),
        op(
            "drive_upload",
            json!({ "path": "Documents/notes ü.txt", "content": "hello\nworld" }),
        ),
        op("drive_upload", json!({ "path": "a.txt", "content": 42 })),
        op(
            "drive_upload",
            json!({ "path": "a.txt", "content": { "a": 1 } }),
        ),
        op(
            "drive_upload",
            json!({ "path": "err404/a.txt", "content": "x" }),
        ),
        op(
            "drive_upload",
            json!({ "path": "e200empty/a.txt", "content": "x" }),
        ),
        op("drive_delete", json!({ "id": "e204" })),
        // To Do
        op("todo_lists", json!({})),
        op("todo_tasks", json!({ "listId": "L1" })),
        op("todo_tasks", json!({ "listId": "L1", "limit": 50 })),
        op("todo_task_get", json!({ "listId": "L1", "taskId": "T1" })),
        op("todo_task_get", json!({ "listId": "L1" })),
        op(
            "todo_task_create",
            json!({ "listId": "L1", "title": "Do it" }),
        ),
        op(
            "todo_task_create",
            json!({ "listId": "L1", "title": "Do it", "body": "B", "dueDateTime": "2026-02-01T00:00:00", "timeZone": "Europe/Berlin", "importance": "high" }),
        ),
        op(
            "todo_task_create",
            json!({ "listId": "L1", "title": "Do it", "dueDateTime": "d", "importance": "" }),
        ),
        op(
            "todo_task_complete",
            json!({ "listId": "L1", "taskId": "T1" }),
        ),
        // contacts
        op("contacts_list", json!({})),
        op("contacts_search", json!({ "query": "O'Brien & Co" })),
        op("contacts_search", json!({ "query": "Ann", "limit": 2 })),
        op("contacts_get", json!({ "id": "c1" })),
        op("contacts_create", json!({ "givenName": "Ann" })),
        op(
            "contacts_create",
            json!({ "givenName": "Ann", "surname": "Lee", "email": "ann@x.de", "businessPhone": "+49 1" }),
        ),
        op(
            "contacts_create",
            json!({ "givenName": "Ann", "email": "ann@x.de", "emailName": "Ann L" }),
        ),
        op("contacts_update", json!({ "id": "c1" })),
        op(
            "contacts_update",
            json!({ "id": "c1", "givenName": "A", "surname": "B", "email": "e@x", "emailName": null, "businessPhone": "1", "companyName": "Co", "jobTitle": "CTO" }),
        ),
        op(
            "contacts_update",
            json!({ "id": "c1", "jobTitle": "x", "givenName": "A" }),
        ),
    ];
    // Token outcomes for a plain Graph call and the two direct fetches.
    for user in ["u-none", "u-empty", "u-throw"] {
        for (tool, args) in [
            ("mail_list", json!({})),
            ("drive_download", json!({ "id": "doc1" })),
            ("drive_upload", json!({ "path": "a", "content": "b" })),
        ] {
            let mut o = op(tool, args);
            o["user"] = user.into();
            ops.push(o);
        }
    }
    ops
}

struct Fake {
    child: Child,
    url: String,
    log: PathBuf,
}

impl Fake {
    fn start(d: &Path, side: &str) -> Self {
        let port_file = d.join(format!("{side}-port"));
        let log = d.join(format!("{side}-requests.jsonl"));
        let child = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-graph.py"))
            .arg(&port_file)
            .arg(&log)
            .spawn()
            .expect("python3 is required for the fake Graph");
        for _ in 0..200 {
            if let Ok(port) = std::fs::read_to_string(&port_file)
                && !port.is_empty()
            {
                return Self {
                    child,
                    url: format!("http://127.0.0.1:{port}"),
                    log,
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("fake Graph did not start");
    }

    /// The requests, sorted: `mail_process_batch` fetches details concurrently.
    fn requests(&self) -> Value {
        let mut lines: Vec<String> = std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect();
        // ponytail: global sort loses cross-op order; per-op logs if an ordering bug ever hides here.
        lines.sort();
        lines
            .iter()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn normalize(v: Value, fake: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace(fake, "<fake>")),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| normalize(x, fake)).collect()),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, x)| (k, normalize(x, fake)))
                .collect(),
        ),
        other => js::normalize(other),
    }
}

fn node(d: &Path, ops: &[Value]) -> (Value, Value) {
    let fake = Fake::start(d, "node");
    let root = node_reference();
    let ops_file = d.join("ops.json");
    let out_file = d.join("node-answers.json");
    std::fs::write(&ops_file, Value::Array(ops.to_vec()).to_string()).unwrap();
    let out = Command::new(root.join("node_modules/.bin/vitest"))
        .args([
            "run",
            "-c",
            "rust/crates/octipus-tools/tests/microsoft365.vitest.config.ts",
            "--reporter=dot",
        ])
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", d.join("home"))
        .env("TMPDIR", "/tmp")
        .env("TZ", "UTC")
        .env("WORKSPACE_PATH", d.join("ws"))
        .env("FAKE_GRAPH", &fake.url)
        .env("M365_OPS", &ops_file)
        .env("M365_OUT", &out_file)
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
        "microsoft365 peer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let answers: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let url = fake.url.clone();
    let requests = fake.requests();
    drop(fake);
    (normalize(answers, &url), normalize(requests, &url))
}

fn manifest(group: &Microsoft365<Tokens>) -> Value {
    let permissions: Vec<Value> = group
        .permissions()
        .iter()
        .map(|p| {
            let level = match p.default_level {
                Level::Allow => "ALLOW",
                Level::Ask => "ASK",
                Level::Deny => "DENY",
            };
            let mut v =
                json!({ "action": p.action, "description": p.description, "defaultLevel": level });
            if p.dangerous {
                v["dangerous"] = true.into();
            }
            v
        })
        .collect();
    let handlers: Vec<Value> = group
        .handlers()
        .iter()
        .map(|h| {
            let mut v = json!({ "name": h.name, "description": h.description, "parameters": h.parameters, "action": h.permission_action });
            if let Some(source) = untrusted_source(h.permission_action) {
                v["untrustedSource"] = source.into();
            }
            v
        })
        .collect();
    json!({ "permissions": permissions, "handlers": handlers })
}

fn answer(group: &Microsoft365<Tokens>, op: &Value) -> Value {
    let tool = op["tool"].as_str().unwrap();
    if tool == "#manifest" {
        return manifest(group);
    }
    let args = op["args"].as_object().cloned().unwrap();
    let ctx = ToolContext {
        agent_id: "agent-1".into(),
        user_id: op["user"].as_str().unwrap_or("u-1").into(),
        session_id: "s1".into(),
        role: "general".into(),
        ..ToolContext::default()
    };
    let mut a = Map::new();
    if let Some(h) = group.handlers().iter().find(|h| h.name == tool) {
        a.insert("action".into(), h.permission_action.into());
    }
    match call(group, tool, &args, &ctx) {
        Ok(r) => a.insert("result".into(), r),
        Err(ToolError::NotExecuted(m)) => a.insert("notExecuted".into(), m.into()),
        Err(ToolError::Failed(m)) => a.insert("error".into(), m.into()),
    };
    Value::Object(a)
}

fn rust(d: &Path, ops: &[Value]) -> (Value, Value) {
    let fake = Fake::start(d, "rust");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let group = Microsoft365::with_root(Tokens, &format!("{}/v1.0", fake.url));
    let answers: Vec<Value> = ops.iter().map(|op| answer(&group, op)).collect();
    let url = fake.url.clone();
    let requests = fake.requests();
    drop(fake);
    (
        normalize(Value::Array(answers), &url),
        normalize(requests, &url),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/microsoft365.json (record with RECORD_M365_FIXTURE=1)"),
    )
    .unwrap()
}

fn assert_side(ops: &[Value], want: &Value, got: (Value, Value), what: &str) {
    let (answers, requests) = got;
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            answers[i], want["answers"][i],
            "op {i} differs from {what}: {op}"
        );
    }
    let want_requests = want["requests"].as_array().unwrap();
    let got_requests = requests.as_array().unwrap();
    for (i, (g, w)) in got_requests.iter().zip(want_requests).enumerate() {
        assert_eq!(g, w, "Graph request {i} differs from {what}");
    }
    assert_eq!(
        got_requests.len(),
        want_requests.len(),
        "Graph request counts differ from {what}"
    );
}

/// Node and Rust give equal answers and Graph requests; Node's side is
/// still the fixture.
#[test]
fn rust_matches_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &ops);
    let node_side = json!({ "answers": answers, "requests": requests });
    assert_side(&ops, &node_side, rust(d.path(), &ops), "Node");
    if std::env::var_os("RECORD_M365_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&node_side).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        node_side,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops = ops();
    let recorded = recorded();
    assert_eq!(
        recorded["answers"].as_array().unwrap().len(),
        ops.len(),
        "fixture and ops out of step"
    );
    let d = tempfile::tempdir().unwrap();
    assert_side(&ops, &recorded, rust(d.path(), &ops), "the fixture");
}

/// No token, no request: a missing or failing token never reaches Graph.
#[test]
fn no_token_no_request() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ops: Vec<Value> = ops()
        .into_iter()
        .filter(|o| o.get("user").is_some())
        .collect();
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = rust(d.path(), &ops);
    assert_eq!(requests, json!([]));
    for a in answers.as_array().unwrap() {
        let e = a["error"].as_str().unwrap();
        assert!(
            e.starts_with("Microsoft 365 not connected") || e == "vault locked",
            "{e}"
        );
    }
}

/// Every required field is checked independently, before any Graph request.
#[test]
fn required_fields_missing_or_null_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let group = Microsoft365::with_root(Tokens, "http://127.0.0.1:1/v1.0");
    let examples = ops();
    let mut cases = Vec::new();
    for handler in group.handlers() {
        let required = handler.parameters["required"].as_array().unwrap();
        if required.is_empty() {
            continue;
        }
        let example = examples
            .iter()
            .find(|o| {
                o["tool"] == handler.name
                    && required
                        .iter()
                        .all(|k| !o["args"][k.as_str().unwrap()].is_null())
            })
            .unwrap_or_else(|| panic!("no valid example for {}", handler.name));
        for key in required {
            for null in [false, true] {
                let mut case = example.clone();
                let key = key.as_str().unwrap();
                case["args"].as_object_mut().unwrap().remove(key);
                if null {
                    case["args"][key] = Value::Null;
                }
                // Missing fields must win over a failed OAuth lookup too.
                case["user"] = "u-throw".into();
                cases.push(case);
            }
        }
    }
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_eq!(requests, json!([]));
    for (case, answer) in cases.iter().zip(answers.as_array().unwrap()) {
        assert!(
            answer["result"]["error"]
                .as_str()
                .unwrap()
                .starts_with("Missing required parameter"),
            "{case}: {answer}"
        );
    }
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node required-field boundaries",
    );
    eprintln!("required-field scenarios: {}", cases.len());
}

/// Nullish defaults, truthiness and Number/ToPrimitive at pagination boundaries.
#[test]
fn pagination_and_optional_fields_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cases = Vec::new();
    for limit in [
        json!(0),
        json!(-1),
        json!(false),
        json!(""),
        json!("0x2"),
        json!(" 2 "),
        json!([]),
        json!([2]),
        json!({}),
        json!("NaN"),
    ] {
        for skip in [json!(0), json!("0x2"), json!(-1), json!([])] {
            cases.push(op(
                "mail_search",
                json!({"query": "boundary", "limit": limit, "skip": skip}),
            ));
        }
    }
    for value in [
        json!(null),
        json!(false),
        json!(0),
        json!(""),
        json!([]),
        json!({}),
    ] {
        cases.push(op("calendar_events", json!({"calendarId": value})));
        cases.push(op("contacts_update", json!({"id": "c1", "givenName": value, "email": value, "emailName": value, "businessPhone": value})));
        cases.push(op(
            "drive_upload",
            json!({"path": "boundary.txt", "content": value}),
        ));
    }
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node pagination and optional fields",
    );
    eprintln!("pagination/optional-field scenarios: {}", cases.len());
}

/// A list precedes its detail requests; failed details stay in the result.
/// Timing is reported, not used as a flaky wall-clock assertion.
#[test]
fn batch_order_and_request_budget() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let cases = vec![op(
        "mail_process_batch",
        json!({"query": "mixed", "batch_size": 3, "skip": 0}),
    )];
    let d = tempfile::tempdir().unwrap();
    let start = std::time::Instant::now();
    let (answers, requests) = node(d.path(), &cases);
    let node_elapsed = start.elapsed();
    let start = std::time::Instant::now();
    let got = rust(d.path(), &cases);
    let rust_elapsed = start.elapsed();
    assert_eq!(requests.as_array().unwrap().len(), 4);
    assert_eq!(answers[0]["result"]["totalInBatch"], 3);
    assert_eq!(
        answers[0]["result"]["emails"][1]["error"],
        "Failed to fetch email details"
    );
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        got,
        "Node batch request budget",
    );
    for side in ["node", "rust"] {
        let log = std::fs::read_to_string(d.path().join(format!("{side}-requests.jsonl"))).unwrap();
        let ordered: Vec<Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            ordered[0]["path"]
                .as_str()
                .unwrap()
                .starts_with("/v1.0/me/messages?")
        );
        assert!(ordered[1..].iter().all(|r| {
            r["path"]
                .as_str()
                .unwrap()
                .starts_with("/v1.0/me/messages/")
        }));
    }
    eprintln!(
        "batch benchmark (includes harness startup): Node={node_elapsed:?}, Rust={rust_elapsed:?}; 1 list + 3 details each"
    );
}

/// One group reused across users must look up each request's own token.
#[test]
fn tokens_are_user_scoped_and_not_cached() {
    struct PerUser(std::sync::Arc<Mutex<Vec<(String, String)>>>);
    impl OAuthTokens for PerUser {
        async fn valid_token(&self, user: &str, provider: &str) -> Result<Option<String>, String> {
            self.0.lock().unwrap().push((user.into(), provider.into()));
            Ok((user != "disconnected").then(|| user.to_owned()))
        }
    }
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::start(d.path(), "isolation");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let lookups = std::sync::Arc::new(Mutex::new(Vec::new()));
    let group = Microsoft365::with_root(PerUser(lookups.clone()), &format!("{}/v1.0", fake.url));
    for user in ["alice", "bob", "disconnected", "alice"] {
        let ctx = ToolContext {
            user_id: user.into(),
            ..ToolContext::default()
        };
        let result = call(&group, "mail_list", &Map::new(), &ctx);
        assert_eq!(result.is_err(), user == "disconnected");
    }
    assert_eq!(
        *lookups.lock().unwrap(),
        ["alice", "bob", "disconnected", "alice"].map(|u| (u.to_owned(), "microsoft".to_owned()))
    );
    let requests = fake.requests();
    let auths: Vec<_> = requests
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["auth"].as_str().unwrap())
        .collect();
    assert_eq!(auths, ["Bearer alice", "Bearer alice", "Bearer bob"]);
}
