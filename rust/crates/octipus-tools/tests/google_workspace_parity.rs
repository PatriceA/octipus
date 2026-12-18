//! Google Workspace parity: the same calls run through Node's
//! `GoogleWorkspaceTool` handlers (tests/google-workspace-peer.test.ts,
//! under vitest) and through `octipus_tools::GoogleWorkspace`, each against
//! a fresh fake Google (tests/fake-google.py). Answers (results, errors, the manifest)
//! and the requests Google saw (method, path, Authorization, Content-Type,
//! body text) must be equal. `fixtures/google_workspace.json` is Node's side,
//! recorded with `RECORD_GOOGLE_FIXTURE=1`; it keeps the check alive once src/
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
use octipus_tools::google_workspace::untrusted_source;
use octipus_tools::microsoft365::OAuthTokens;
use octipus_tools::permissions::Level;
use octipus_tools::{GoogleWorkspace, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};

static SERIAL: Mutex<()> = Mutex::new(());

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/google_workspace.json")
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
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-google.py"))
            .arg(&port_file)
            .arg(&log)
            .spawn()
            .expect("python3 is required for the fake Google");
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
        panic!("fake Google did not start");
    }

    /// The requests, sorted: the Gmail listings fetch details concurrently.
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
            "rust/crates/octipus-tools/tests/google-workspace.vitest.config.ts",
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
        "google-workspace peer failed:\n{}\n{}",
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

fn manifest(group: &GoogleWorkspace<Tokens>) -> Value {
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

fn answer(group: &GoogleWorkspace<Tokens>, op: &Value) -> Value {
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
    let group = GoogleWorkspace::with_root(Tokens, &format!("{}/", fake.url));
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
            .expect("fixtures/google_workspace.json (record with RECORD_GOOGLE_FIXTURE=1)"),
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
        assert_eq!(g, w, "Google request {i} differs from {what}");
    }
    assert_eq!(
        got_requests.len(),
        want_requests.len(),
        "Google request counts differ from {what}"
    );
}

/// Node and Rust give equal answers and Google requests; Node's side is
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
    if std::env::var_os("RECORD_GOOGLE_FIXTURE").is_some() {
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

/// No token, no request: a missing or failing token never reaches Google.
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
            e.starts_with("Google Workspace not connected") || e == "vault locked",
            "{e}"
        );
    }
}

fn ops() -> Vec<Value> {
    let mut ops = vec![
        json!({ "tool": "#manifest" }),
        op("no_such_tool", json!({})),
        // Gmail listings
        op("gmail_list", json!({})),
        op("gmail_list", json!({ "limit": 2 })),
        op("gmail_list", json!({ "limit": 5, "page_token": "p/1 &=?" })),
        op("gmail_list", json!({ "limit": "3", "page_token": 7 })),
        op("gmail_list", json!({ "limit": 0, "page_token": "" })),
        op("gmail_list", json!({ "limit": -1 })),
        op("gmail_list", json!({ "limit": null, "page_token": null })),
        op("gmail_list", json!({ "limit": 1e21 })),
        op("gmail_list", json!({ "page_token": "none" })),
        op("gmail_list", json!({ "page_token": "emptyarr" })),
        op("gmail_list", json!({ "page_token": "strval" })),
        op("gmail_list", json!({ "page_token": "objval" })),
        op("gmail_list", json!({ "page_token": "zeroval" })),
        op("gmail_list", json!({ "page_token": "nullmsg" })),
        op("gmail_list", json!({ "page_token": "listnull" })),
        op("gmail_list", json!({ "page_token": "mixed" })),
        op("gmail_list", json!({ "page_token": "badone" })),
        op("gmail_list", json!({ "page_token": "nptnull" })),
        op("gmail_list", json!({ "page_token": "e204" })),
        op("gmail_list", json!({ "page_token": "err404" })),
        op(
            "gmail_search",
            json!({ "query": "from:a@x.de subject:\"Q3 wörld\" #1/?", "limit": 2 }),
        ),
        op("gmail_search", json!({ "query": "none" })),
        op("gmail_search", json!({ "query": "emptyarr" })),
        op("gmail_search", json!({ "query": 42, "limit": 1 })),
        op("gmail_search", json!({ "query": "nptnull" })),
        op(
            "gmail_search",
            json!({ "query": "x", "page_token": "tok 2" }),
        ),
        op("gmail_search", json!({})),
        op("gmail_process_batch", json!({ "query": "is:unread" })),
        op(
            "gmail_process_batch",
            json!({ "query": "x", "batch_size": 3, "page_token": "npt-3" }),
        ),
        op("gmail_process_batch", json!({ "query": "mixed" })),
        op("gmail_process_batch", json!({ "query": "special" })),
        op("gmail_process_batch", json!({ "query": "badone" })),
        op("gmail_process_batch", json!({ "query": "nptnull" })),
        op("gmail_process_batch", json!({ "query": "none" })),
        op("gmail_process_batch", json!({ "query": "strval" })),
        op("gmail_process_batch", json!({ "query": "zeroval" })),
        op("gmail_process_batch", json!({ "query": "nullmsg" })),
        op("gmail_process_batch", json!({ "query": "listnull" })),
        op("gmail_process_batch", json!({ "query": "err404" })),
        op(
            "gmail_process_batch",
            json!({ "query": "x", "batch_size": "2" }),
        ),
        // One `special` detail per listing: each shape's TypeError (no try).
        op("gmail_read", json!({ "id": "AAMk/x y" })),
        op("gmail_read", json!({ "id": "err404" })),
        op("gmail_read", json!({ "id": "errtext" })),
        op("gmail_read", json!({ "id": "errempty" })),
        op("gmail_read", json!({ "id": "e200empty" })),
        op("gmail_read", json!({ "id": "enull" })),
        op("gmail_read", json!({ "id": "ebom" })),
        op("gmail_read", json!({ "id": "redir" })),
        op("gmail_read", json!({ "id": 12 })),
        op(
            "gmail_send",
            json!({ "to": "a@x.de", "subject": "Hi ü 😀", "body": "line1\nline2 \"q\" </script>\u{2028}" }),
        ),
        op(
            "gmail_send",
            json!({ "to": ["a@x.de", "b@y.de"], "subject": 5, "body": { "k": 1 } }),
        ),
        op("gmail_send", json!({ "to": "a@x.de" })),
        op(
            "gmail_reply",
            json!({ "to": "a@x.de", "subject": "Re: x", "body": "Thanks", "threadId": "t1", "inReplyTo": "<m1@x>" }),
        ),
        op(
            "gmail_reply",
            json!({ "to": "a@x.de", "subject": "Re: x", "body": "", "threadId": 3, "inReplyTo": "" }),
        ),
        op("gmail_labels", json!({})),
        op("gmail_label", json!({ "id": "m1" })),
        op(
            "gmail_label",
            json!({ "id": "m1", "addLabelIds": " A, B ,,", "removeLabelIds": "UNREAD" }),
        ),
        op(
            "gmail_label",
            json!({ "id": "m1", "addLabelIds": "", "removeLabelIds": 0 }),
        ),
        op("gmail_label", json!({ "id": "m1", "addLabelIds": ["A"] })),
        op("gmail_label", json!({ "id": "m1", "removeLabelIds": 5 })),
        op("gmail_delete", json!({ "id": "m1" })),
        op("gmail_delete", json!({ "id": "e204" })),
        // Calendar
        op("calendar_list", json!({})),
        op(
            "calendar_events",
            json!({ "start": "2026-01-01T00:00:00+01:00", "end": "2026-02-01T00:00:00Z" }),
        ),
        op(
            "calendar_events",
            json!({ "calendarId": "team cal@group.calendar.google.com", "start": 1, "end": true, "limit": 7 }),
        ),
        op(
            "calendar_events",
            json!({ "calendarId": "", "start": "s", "end": "e", "limit": 0 }),
        ),
        op(
            "calendar_event_get",
            json!({ "calendarId": 0, "eventId": "ev 1" }),
        ),
        op(
            "calendar_event_create",
            json!({ "summary": "Sync", "startDateTime": "2026-01-01T09:00:00", "endDateTime": "2026-01-01T10:00:00" }),
        ),
        op(
            "calendar_event_create",
            json!({ "calendarId": "c2", "summary": "Sync", "description": "Agenda", "location": "Room 1", "startDateTime": "s", "endDateTime": "e", "timeZone": "Europe/Berlin", "attendees": " a@x.de,b@y.de ,, " }),
        ),
        op(
            "calendar_event_create",
            json!({ "summary": "S", "startDateTime": "s", "endDateTime": "e", "timeZone": "", "description": 0, "attendees": "" }),
        ),
        op(
            "calendar_event_create",
            json!({ "summary": "S", "startDateTime": "s", "endDateTime": "e", "attendees": ["a@x.de"] }),
        ),
        op(
            "calendar_event_create",
            json!({ "summary": "S", "startDateTime": "s", "endDateTime": "e", "timeZone": 9 }),
        ),
        op("calendar_event_update", json!({ "eventId": "ev1" })),
        op(
            "calendar_event_update",
            json!({ "eventId": "ev1", "summary": "New", "description": "D", "location": "L", "startDateTime": "s", "endDateTime": "e", "timeZone": "Asia/Tokyo", "attendees": "x@y" }),
        ),
        op(
            "calendar_event_update",
            json!({ "eventId": "ev1", "endDateTime": "e", "timeZone": null }),
        ),
        op(
            "calendar_event_update",
            json!({ "eventId": "ev1", "attendees": true }),
        ),
        op("calendar_event_delete", json!({ "eventId": "e204" })),
        op(
            "calendar_event_delete",
            json!({ "calendarId": "x/y", "eventId": "err404" }),
        ),
        // Drive
        op("drive_list", json!({})),
        op("drive_list", json!({ "limit": 3, "orderBy": "name" })),
        op("drive_list", json!({ "limit": "", "orderBy": 0 })),
        op(
            "drive_search",
            json!({ "query": "name contains 'Q3 report' and mimeType='application/pdf'" }),
        ),
        op("drive_download", json!({ "id": "doc1" })),
        op("drive_download", json!({ "id": "e204" })),
        op("drive_download", json!({ "id": "err404" })),
        op("drive_download", json!({ "id": "errtext" })),
        op(
            "drive_upload",
            json!({ "name": "notes ü.txt", "content": "hello\nworld" }),
        ),
        op(
            "drive_upload",
            json!({ "name": "a.csv", "content": 42, "mimeType": "text/csv", "folderId": "F1" }),
        ),
        op(
            "drive_upload",
            json!({ "name": { "n": 1 }, "content": [1, [2, 3]], "mimeType": 5, "folderId": "" }),
        ),
        op("drive_upload", json!({ "name": "err404", "content": "x" })),
        op(
            "drive_upload",
            json!({ "name": "e200empty", "content": "x" }),
        ),
        op("drive_delete", json!({ "id": "e204" })),
        // Sheets and Docs
        op(
            "sheets_read",
            json!({ "id": "S1", "range": "Sheet 1!A1:D10" }),
        ),
        op(
            "sheets_write",
            json!({ "id": "S1", "range": "A1:B2", "values": "[[\"A\",1],[true,null]]" }),
        ),
        op(
            "sheets_write",
            json!({ "id": "S1", "range": "A1", "values": " 1e2 " }),
        ),
        op(
            "sheets_write",
            json!({ "id": "S1", "range": "A1", "values": [[1]] }),
        ),
        op(
            "sheets_write",
            json!({ "id": "S1", "range": "A1", "values": { "a": 1 } }),
        ),
        op(
            "sheets_write",
            json!({ "id": "S1", "range": "A1", "values": "[[1,]" }),
        ),
        op(
            "sheets_write",
            json!({ "id": "S1", "range": "A1", "values": "{\"a\":1,\"a\":2,\"1\":0}" }),
        ),
        op("sheets_create", json!({ "title": "Budget 2026" })),
        op("sheets_info", json!({ "id": "S1" })),
        op("docs_read", json!({ "id": "D1" })),
        op("docs_create", json!({ "title": "Notes" })),
        op("docs_update", json!({ "id": "D1", "text": "Hello" })),
        op(
            "docs_update",
            json!({ "id": "D1", "text": "x", "index": 0 }),
        ),
        op(
            "docs_update",
            json!({ "id": "D1", "text": "x", "index": "5" }),
        ),
        // Contacts
        op("contacts_list", json!({})),
        op("contacts_list", json!({ "limit": 3 })),
        op("contacts_search", json!({ "query": "O'Brien & Co" })),
        op("contacts_get", json!({ "resourceName": "people/c123" })),
        op("contacts_create", json!({ "givenName": "Ann" })),
        op(
            "contacts_create",
            json!({ "givenName": "Ann", "familyName": "Lee", "email": "ann@x.de", "phone": "+49 1" }),
        ),
        op(
            "contacts_create",
            json!({ "givenName": "Ann", "familyName": "", "email": 0, "phone": [] }),
        ),
        // Tasks
        op("tasks_lists", json!({})),
        op("tasks_list", json!({ "listId": "L1" })),
        op("tasks_list", json!({ "listId": "L1", "limit": 50 })),
        op("tasks_get", json!({ "listId": "L1", "taskId": "T1" })),
        op("tasks_get", json!({ "listId": "L1" })),
        op("tasks_create", json!({ "listId": "L1", "title": "Do it" })),
        op(
            "tasks_create",
            json!({ "listId": "L1", "title": "Do it", "notes": "N", "due": "2026-02-01T00:00:00Z" }),
        ),
        op("tasks_complete", json!({ "listId": "L1", "taskId": "T1" })),
    ];
    // Token outcomes for a plain API call and the direct upload fetch.
    for user in ["u-none", "u-empty", "u-throw"] {
        for (tool, args) in [
            ("gmail_labels", json!({})),
            ("gmail_list", json!({})),
            ("drive_upload", json!({ "name": "a", "content": "b" })),
        ] {
            let mut o = op(tool, args);
            o["user"] = user.into();
            ops.push(o);
        }
    }
    ops
}

/// Every required field is checked independently, before any request.
#[test]
fn required_fields_missing_or_null_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let group = GoogleWorkspace::with_root(Tokens, "http://127.0.0.1:1/");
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

/// `||` defaults, truthiness and `String(v)` at every optional field.
#[test]
fn optional_fields_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cases = Vec::new();
    for value in [
        json!(null),
        json!(false),
        json!(0),
        json!(""),
        json!(-1),
        json!("0x2"),
        json!([]),
        json!([2]),
        json!({}),
    ] {
        cases.push(op(
            "gmail_search",
            json!({"query": "q", "limit": value, "page_token": value}),
        ));
        cases.push(op(
            "calendar_events",
            json!({"calendarId": value, "start": "s", "end": "e", "limit": value}),
        ));
        cases.push(op("drive_list", json!({"limit": value, "orderBy": value})));
        cases.push(op(
            "docs_update",
            json!({"id": "D", "text": "t", "index": value}),
        ));
        cases.push(op(
            "tasks_create",
            json!({"listId": "L", "title": "t", "notes": value, "due": value}),
        ));
        cases.push(op(
            "drive_upload",
            json!({"name": "n", "content": "c", "mimeType": value, "folderId": value}),
        ));
    }
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node optional fields",
    );
    eprintln!("optional-field scenarios: {}", cases.len());
}

/// Each odd metadata shape alone in a list without try/catch gives Node's
/// `TypeError`; the batch turns it into an error entry.
#[test]
fn metadata_shapes_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ids = [
        "m-null",
        "m-hstr",
        "m-hobj",
        "m-hnullitem",
        "m-hname5",
        "m-nameless",
        "m-namenull",
        "m-odd",
    ];
    // gmail_read answers the metadata path too: the token goes in the id.
    let cases: Vec<Value> = ids
        .iter()
        .flat_map(|id| {
            [
                op("gmail_list", json!({"page_token": format!("one-{id}")})),
                op("gmail_process_batch", json!({"query": format!("one-{id}")})),
            ]
        })
        .collect();
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node metadata shapes",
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
    let group = GoogleWorkspace::with_root(PerUser(lookups.clone()), &format!("{}/", fake.url));
    for user in ["alice", "bob", "disconnected", "alice"] {
        let ctx = ToolContext {
            user_id: user.into(),
            ..ToolContext::default()
        };
        let result = call(&group, "gmail_labels", &Map::new(), &ctx);
        assert_eq!(result.is_err(), user == "disconnected");
    }
    assert_eq!(
        *lookups.lock().unwrap(),
        ["alice", "bob", "disconnected", "alice"].map(|u| (u.to_owned(), "google".to_owned()))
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

/// Failed authentication must not poison a later valid call on the same group.
#[test]
fn authentication_failures_recover_without_network_requests() {
    let d = tempfile::tempdir().unwrap();
    let fake = Fake::start(d.path(), "recovery");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let group = GoogleWorkspace::with_root(Tokens, &format!("{}/", fake.url));
    for user in ["u-none", "u-empty", "u-throw"] {
        let failed = answer(
            &group,
            &json!({"tool": "gmail_labels", "args": {}, "user": user}),
        );
        assert!(failed["error"].is_string(), "{failed}");
        assert_eq!(fake.requests(), json!([]));
    }
    let recovered = answer(&group, &op("gmail_labels", json!({})));
    assert!(recovered.get("result").is_some(), "{recovered}");
    assert_eq!(fake.requests().as_array().unwrap().len(), 1);
}

/// Preserve Gmail result order while spending one listing plus N detail calls.
#[test]
fn batch_order_request_budget_and_repeat_calls_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let cases = vec![
        op(
            "gmail_process_batch",
            json!({"query": "is:unread", "batch_size": 3}),
        ),
        op("gmail_process_batch", json!({"query": "none"})),
        op(
            "gmail_process_batch",
            json!({"query": "is:unread", "batch_size": 3}),
        ),
    ];
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_eq!(
        answers[0], answers[2],
        "repeat call must retain its full result"
    );
    assert_eq!(requests.as_array().unwrap().len(), 9, "4 + 1 + 4 requests");
    let started = std::time::Instant::now();
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node batch/repeat budget",
    );
    eprintln!(
        "Google batch benchmark: 3 calls, 9 requests, {:?} (informational)",
        started.elapsed()
    );
}

/// Invalid structured inputs and Unicode boundaries use Node's coercion rules.
#[test]
fn structured_values_and_unicode_boundaries_match_node() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cases = Vec::new();
    for value in [
        json!(false),
        json!(true),
        json!([]),
        json!({"x": 1}),
        json!(""),
        json!("🦀 /?&=\r\n"),
    ] {
        cases.push(op("gmail_search", json!({"query": value, "limit": 1})));
        cases.push(op(
            "sheets_write",
            json!({"id": "sheet", "range": "A1", "values": value}),
        ));
    }
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node structured/Unicode boundaries",
    );
}

/// Errors from every API family retain Google's status/body without retries.
/// A failed write must not be retried implicitly or prevent a later read.
#[test]
fn api_family_failures_and_recovery_match_node_without_retries() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut cases = Vec::new();
    for marker in ["err404", "errtext", "errempty"] {
        cases.extend([
            op("gmail_delete", json!({"id": marker})),
            op("calendar_event_delete", json!({"eventId": marker})),
            op("drive_delete", json!({"id": marker})),
            op(
                "sheets_write",
                json!({"id": marker, "range": "A1", "values": "[[1]]"}),
            ),
            op("docs_update", json!({"id": marker, "text": "keep once"})),
            op("contacts_get", json!({"resourceName": marker})),
            op("tasks_complete", json!({"listId": "L1", "taskId": marker})),
        ]);
    }
    cases.push(op("gmail_labels", json!({})));
    let d = tempfile::tempdir().unwrap();
    let (answers, requests) = node(d.path(), &cases);
    assert_eq!(requests.as_array().unwrap().len(), cases.len());
    for (case, answer) in cases.iter().zip(answers.as_array().unwrap()).take(21) {
        assert!(answer["error"].is_string(), "{case}: {answer}");
        assert!(answer.get("result").is_none(), "{case}: {answer}");
    }
    assert!(answers[21]["result"].is_object(), "{answers}");
    assert_side(
        &cases,
        &json!({"answers": answers, "requests": requests}),
        rust(d.path(), &cases),
        "Node API-family failures and recovery",
    );
}

/// Every registered handler has a baseline operation; additions cannot silently
/// escape the live differential and recorded-fixture checks.
#[test]
fn baseline_exercises_every_registered_handler() {
    let group = GoogleWorkspace::with_root(Tokens, "http://127.0.0.1:1/");
    let cases = ops();
    let fixture = recorded();
    let answers = fixture["answers"].as_array().unwrap();
    assert_eq!(answers.len(), cases.len());
    let handlers = group.handlers();
    assert_eq!(handlers.len(), 36);
    for handler in handlers {
        assert!(
            cases.iter().zip(answers).any(|(case, answer)| {
                case["tool"] == handler.name
                    && answer
                        .get("result")
                        .is_some_and(|result| result.get("error").is_none())
            }),
            "no successful baseline operation for {}",
            handler.name
        );
    }
}
