//! Monitor tool parity: the same calls run through Node's handlers
//! (tests/monitor-peer.ts, src/tools/monitor/index.ts over `MonitorService`)
//! and through [`octipus_tools::Monitor`], each against its own copy of one
//! migrated and seeded database (roles seeded by each side's own seeder).
//! Answers, the declared handlers and permissions, and the resulting
//! `monitors` rows must be equal, with fresh times masked and new ids
//! numbered by first appearance across answers and rows together. Seeded
//! times (2020, 2099) are kept.
//! `fixtures/monitor.json` is Node's result, recorded with
//! `RECORD_MONITOR_FIXTURE=1`, so the check outlives src/.
//!
//! The deliberate fixes (known issue #10, no SQL in errors) are checked by
//! `rust_fixes_node_defects`; the live test also asserts that Node still
//! shows the defect.
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-api/tests/common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use octipus_tools::permissions::Level;
use octipus_tools::{Handler, Monitor, Scheduling, ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
/// U1's active chat, with monitors in every state.
const S1: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc1";
/// U1's paused chat.
const S2: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc2";
/// U1's room.
const S3: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc3";
/// U1's chat already holding 21 active monitors.
const S4: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc4";
/// U2's chat.
const S5: &str = "cccccccc-cccc-4ccc-8ccc-ccccccccccc5";
const M_ARMED: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1";
const M_PAUSED: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2";
const M_READY: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3";
const M_BLOCKED: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb4";
const M_DONE: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb5";
const M_OTHER: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb6";
const ABSENT: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb9";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}');
INSERT INTO sessions (id, user_id, channel_type, channel_id, status, kind, room_visibility, context) VALUES
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc1', '11111111-1111-4111-8111-111111111111', 'webchat', 'm1', 'active', 'chat', NULL,
   '{"conversationGeneration": "gen-1", "clearedAt": "2020-01-01T00:00:00.000Z"}'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc2', '11111111-1111-4111-8111-111111111111', 'webchat', 'm2', 'paused', 'chat', NULL, '{}'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc3', '11111111-1111-4111-8111-111111111111', 'webchat', 'm3', 'active', 'room', 'space', '{}'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc4', '11111111-1111-4111-8111-111111111111', 'webchat', 'm4', 'active', 'chat', NULL,
   '{"clearedAt": "2020-02-02T00:00:00.000Z"}'),
  ('cccccccc-cccc-4ccc-8ccc-ccccccccccc5', '22222222-2222-4222-8222-222222222222', 'webchat', 'm5', 'active', 'chat', NULL, NULL);
INSERT INTO monitors (id, user_id, session_id, generation, role, name, continuation, source, status,
    interval_seconds, deadline, next_check_at, last_checked_at, previous, observation, last_error,
    lease_token, lease_until, created_at, updated_at) VALUES
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1', '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1',
   'gen-1', 'general', 'Armed', 'go on', '{"kind": "time", "at": "2099-01-01T00:00:00Z"}', 'armed',
   30, '2099-01-02 00:00:00+00', '2020-01-01 00:00:00.123456+00', '2020-01-01 00:00:00+00', '{"value": 1}', NULL, 'flaky',
   'dddddddd-dddd-4ddd-8ddd-dddddddddddd', '2020-01-01 00:01:00+00', '2020-01-01 00:00:00+00', '2020-01-01 00:00:00+00'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb2', '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1',
   'gen-1', 'general', 'Paused', 'go on', '{"kind": "event", "type": "agent.completed", "condition": {"path": "", "operator": "changed"}}', 'paused',
   60, '2099-01-02 00:00:00+00', '2020-01-01 00:00:00+00', NULL, NULL, NULL, NULL,
   NULL, NULL, '2020-01-02 00:00:00+00', '2020-01-02 00:00:00+00'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb3', '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1',
   'gen-1', 'general', 'Ready', 'go on', '{"kind": "time", "at": "2020-01-01T00:00:00Z"}', 'ready',
   30, '2099-01-02 00:00:00+00', '2020-01-01 00:00:00+00', NULL, NULL,
   '{"reason": "matched", "observedAt": "2020-01-01T00:00:00.000Z", "value": "2020-01-01T00:00:00Z"}', NULL,
   NULL, NULL, '2020-01-03 00:00:00+00', '2020-01-03 00:00:00+00'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb4', '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1',
   'gen-1', 'general', 'Blocked', 'go on', '{"kind": "time", "at": "2020-01-01T00:00:00Z"}', 'blocked',
   30, '2099-01-02 00:00:00+00', '2020-01-01 00:00:00+00', NULL, NULL, NULL, 'Continuation was interrupted.',
   NULL, NULL, '2020-01-04 00:00:00+00', '2020-01-04 00:00:00+00'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb5', '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc1',
   'gen-1', 'general', 'Done', 'go on', '{"kind": "time", "at": "2020-01-01T00:00:00Z"}', 'completed',
   30, '2099-01-02 00:00:00+00', '2020-01-01 00:00:00+00', NULL, NULL, NULL, NULL,
   NULL, NULL, '2020-01-05 00:00:00+00', '2020-01-05 00:00:00+00'),
  ('bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb6', '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc4',
   '2020-02-02T00:00:00.000Z', 'general', 'Elsewhere', 'go on', '{"kind": "time", "at": "2099-01-01T00:00:00Z"}', 'armed',
   30, '2099-01-02 00:00:00+00', '2020-01-01 00:00:00+00', NULL, NULL, NULL, NULL,
   NULL, NULL, '2020-01-06 00:00:00+00', '2020-01-06 00:00:00+00');
-- S4 holds 21 active monitors (with M_OTHER) and ten finished ones, which do not count.
INSERT INTO monitors (user_id, session_id, generation, role, name, continuation, source, status,
    interval_seconds, deadline, created_at, updated_at)
SELECT '11111111-1111-4111-8111-111111111111', 'cccccccc-cccc-4ccc-8ccc-ccccccccccc4', '', 'general',
       'Filler ' || lpad(n::text, 2, '0'), 'go on', '{"kind": "time", "at": "2099-01-01T00:00:00Z"}',
       (ARRAY['armed', 'paused', 'ready', 'delivering', 'cancelled', 'completed'])[1 + n % 6],
       30, '2099-01-02 00:00:00+00', '2020-02-01 00:00:00+00'::timestamptz + n * interval '1 minute',
       '2020-02-01 00:00:00+00'
  FROM generate_series(1, 30) AS n;
-- An operator role holding only the scheduling tools.
INSERT INTO roles (role, tool_ids, system_prompt_template, default_topic, is_system, customized)
  VALUES ('watcher', '["scheduling"]', 'You watch.', 'general', false, true);
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/monitor.json")
}

fn op(user: &str, session: &str, role: &str, tool: &str, args: Value) -> Value {
    json!({ "ctx": { "userId": user, "sessionId": session, "role": role }, "tool": tool, "args": args })
}

/// U1 as the general agent in S1.
fn op1(tool: &str, args: Value) -> Value {
    op(U1, S1, "general", tool, args)
}

/// An ISO time `hours` from now, as the model would write it.
fn in_hours(hours: i64) -> String {
    (chrono::Utc::now() + chrono::TimeDelta::hours(hours))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// A day's timeout, so a time source two hours ahead is before the deadline.
fn create(source: Value) -> Value {
    json!({ "name": "Watch", "continuation": "Check the result.", "source": source, "timeoutSeconds": 86_400 })
}

fn sched(condition: Value) -> Value {
    json!({ "kind": "tool", "name": "scheduling__list_hooks", "condition": condition })
}

fn browser() -> Value {
    json!({ "kind": "browser", "tabId": 7, "url": "  https://ci.example/run/1\t ", "selector": "#status",
        "condition": { "path": "text", "operator": "in", "value": ["Succeeded", "Failed"] } })
}

fn ops() -> Vec<Value> {
    let equals = json!({ "path": "hooks", "operator": "equals", "value": [] });
    let time = json!({ "kind": "time", "at": in_hours(2) });
    vec![
        op1("list", json!({})),
        op(U2, S5, "general", "list", json!({})),
        // Arming: every source kind, defaults, trimming, the role scope.
        op1(
            "create",
            json!({ "name": "  Nightly\u{feff}", "continuation": "\u{a0}Report the build. ",
                "source": time, "intervalSeconds": 3600.0, "timeoutSeconds": 86_400 }),
        ),
        op1("create", create(sched(equals.clone()))),
        op1(
            "create",
            json!({ "name": "Browser", "continuation": "c", "source": browser(), "intervalSeconds": 10 }),
        ),
        op1(
            "create",
            create(json!({ "kind": "event", "type": "agent.completed",
                "condition": { "path": "payload.agentId", "operator": "equals", "value": "a-1" } })),
        ),
        op1(
            "create",
            create(json!({ "kind": "event", "type": "agent.failed",
                "condition": { "operator": "changed" },
                "fallback": { "kind": "tool", "name": "get_pipeline_status", "args": { "pipelineId": "p" },
                    "condition": { "path": "status", "operator": "contains", "value": "done" } } })),
        ),
        op(U1, S1, "watcher", "create", create(sched(equals.clone()))),
        // Refusals of the probe and the role.
        op(U1, S1, "coding", "create", create(sched(equals.clone()))),
        op(U1, S1, "coding", "create", create(browser())),
        op(
            U1,
            S1,
            "watcher",
            "create",
            create(
                json!({ "kind": "event", "type": "x", "condition": { "operator": "changed" },
                "fallback": { "kind": "tool", "name": "get_pipeline_status", "condition": { "operator": "changed" } } }),
            ),
        ),
        op(U1, S1, "ghost", "create", create(sched(equals.clone()))),
        op(U1, S1, "ghost", "create", create(time.clone())),
        op1(
            "create",
            create(
                json!({ "kind": "tool", "name": "scheduling__create_hook", "condition": equals }),
            ),
        ),
        op1(
            "create",
            create(
                json!({ "kind": "tool", "name": "browser-ext__screenshot", "condition": equals }),
            ),
        ),
        op1(
            "create",
            create(json!({ "kind": "tool", "name": "nope__list", "condition": equals })),
        ),
        op1(
            "create",
            create(json!({ "kind": "tool", "name": "scheduling", "condition": equals })),
        ),
        op1(
            "create",
            create(
                json!({ "kind": "tool", "name": "scheduling__list_hooks__x", "condition": equals }),
            ),
        ),
        // Wake time and deadline.
        op1(
            "create",
            create(json!({ "kind": "time", "at": "2020-01-01T00:00:00Z" })),
        ),
        op1(
            "create",
            create(json!({ "kind": "time", "at": "2099-01-01T00:00:00.123456Z" })),
        ),
        // Non-ASCII digits: JS `\d` is ASCII-only.
        op1(
            "create",
            create(json!({ "kind": "time", "at": "２０９９-01-01T00:00:00Z" })),
        ),
        op1(
            "create",
            create(json!({ "kind": "time", "at": "2099-01-01T00:00:00.１２Z" })),
        ),
        op1(
            "create",
            json!({ "name": "Soon", "continuation": "c", "timeoutSeconds": 30,
                "source": { "kind": "time", "at": in_hours(1) } }),
        ),
        // The session: paused, a room, another user's, the cap.
        op(U1, S2, "general", "create", create(time.clone())),
        op(U1, S3, "general", "create", create(time.clone())),
        op(U2, S1, "general", "create", create(time.clone())),
        op(U1, S4, "general", "create", create(time.clone())),
        op(
            U1,
            "dddddddd-dddd-4ddd-8ddd-dddddddddddd",
            "general",
            "create",
            create(time.clone()),
        ),
        // Size: within zod's limits, over the 32,000-character cap.
        op1(
            "create",
            create(sched(
                json!({ "operator": "in", "value": vec!["ten chars."; 3000] }),
            )),
        ),
        // Schema: zod's issues as the error.
        op1("create", json!({ "name": "x" })),
        op1(
            "create",
            json!({ "name": 1, "continuation": "c", "source": [], "intervalSeconds": "5", "zz": 1, "aa": 2 }),
        ),
        op1(
            "create",
            json!({ "name": " ", "continuation": "c", "source": { "kind": "nope" }, "timeoutSeconds": 1e300 }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "browser", "tabId": -1.5, "url": "nope",
                "selector": "", "condition": { "operator": "equals" } }, "intervalSeconds": 5 }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "browser", "tabId": -1, "url": "ftp://x",
                "selector": "s", "condition": { "operator": "equals" } }, "intervalSeconds": -1e300 }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "browser", "tabId": 1e20, "url": 5,
                "selector": "x".repeat(501), "condition": { "operator": "equals", "value": 1, "path": "p".repeat(201) } } }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "time", "at": "tomorrow", "x": 1 } }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "time", "at": "2026-01-01T00:00:00+01:00" } }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "event", "type": "", "condition": null,
                "fallback": { "kind": "time", "name": "", "args": [], "condition": { "operator": "bogus", "path": 3, "q": 1 } } } }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "source": { "kind": "event", "type": "t",
                "condition": { "operator": "equals" },
                "fallback": { "kind": "tool", "name": "n", "condition": { "operator": "in", "value": "x" } } } }),
        ),
        op1(
            "create",
            json!({ "name": "n", "continuation": "c", "x": 1,
                "source": { "kind": "tool", "name": "t", "condition": { "operator": "in" } } }),
        ),
        op1(
            "create",
            json!({ "name": "😀".repeat(101), "continuation": "c".repeat(8001), "source": {} }),
        ),
        // Control.
        op1("pause", json!({ "id": M_ARMED })),
        op1("pause", json!({ "id": M_ARMED })),
        op1("resume", json!({ "id": M_PAUSED })),
        op1("resume", json!({ "id": M_ARMED })),
        op1("cancel", json!({ "id": M_READY })),
        op1("cancel", json!({ "id": M_BLOCKED })),
        op1("cancel", json!({ "id": M_DONE })),
        op1("pause", json!({ "id": M_DONE })),
        op1("cancel", json!({ "id": M_OTHER })),
        op(U2, S1, "general", "cancel", json!({ "id": M_ARMED })),
        op1("cancel", json!({ "id": ABSENT })),
        op1("cancel", json!({})),
        op1("list", json!({})),
        op(U1, S4, "general", "list", json!({})),
        op1("nope", json!({})),
    ]
}

/// Calls where Rust deliberately differs from Node: `(op, Rust's answer)`.
fn fixed() -> Vec<(Value, Value)> {
    let time = json!({ "kind": "time", "at": in_hours(2) });
    vec![
        (
            op(U1, "", "general", "create", create(time)),
            json!({ "error": "Session not found" }),
        ),
        (
            op(U1, "", "general", "list", json!({})),
            json!({ "result": [] }),
        ),
        (
            op("system", S1, "general", "list", json!({})),
            json!({ "result": [] }),
        ),
        (
            op1("cancel", json!({ "id": "e975a9be" })),
            json!({ "error": "Monitor not found" }),
        ),
        (
            op1("pause", json!({ "id": 5 })),
            json!({ "error": "Monitor not found" }),
        ),
    ]
}

/// Fresh times masked, seeded ones (2020, 2099) kept. Each new id becomes
/// `<new N>` by first appearance within `v`, so identity survives: mask
/// answers and rows as ONE document.
fn mask(v: &Value) -> Value {
    let time =
        fancy_regex::Regex::new(r"20(?!20-|99-)\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let id = fancy_regex::Regex::new(
        r"(?!(?:11111111|22222222|bbbbbbbb|cccccccc|dddddddd)-)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
    )
    .unwrap();
    let text = v.to_string();
    let text = time.replace_all(&text, "<time>");
    let mut seen: Vec<String> = Vec::new();
    let text = id.replace_all(&text, |c: &fancy_regex::Captures<str>| {
        let id = &c[0];
        let n = seen.iter().position(|s| s == id).unwrap_or_else(|| {
            seen.push(id.to_owned());
            seen.len() - 1
        });
        format!("<new {}>", n + 1)
    });
    serde_json::from_str(&text).unwrap()
}

fn snapshot(answers: Vec<Value>, meta: Value, rows: Value) -> Value {
    mask(&json!({ "answers": answers, "meta": meta, "rows": rows }))
}

/// `got == want` for two snapshots; on failure names only the entries that
/// differ (first five per part) instead of dumping both (~40 KB each).
fn assert_same(got: &Value, want: &Value, what: &str) {
    if got == want {
        return;
    }
    let mut diffs = Vec::new();
    if got["meta"] != want["meta"] {
        diffs.push("meta differs".to_owned());
    }
    for (part, g, w) in [
        ("answers", &got["answers"], &want["answers"]),
        ("rows", &got["rows"]["monitors"], &want["rows"]["monitors"]),
    ] {
        let (g, w) = (
            g.as_array().map_or(&[][..], Vec::as_slice),
            w.as_array().map_or(&[][..], Vec::as_slice),
        );
        if g.len() != w.len() {
            diffs.push(format!("{part}: {} entries, want {}", g.len(), w.len()));
        }
        let differing: Vec<_> = g
            .iter()
            .zip(w)
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .collect();
        if !differing.is_empty() {
            diffs.push(format!("{part}: {} entries differ", differing.len()));
        }
        for (i, (a, b)) in differing.into_iter().take(5) {
            diffs.push(format!("{part}[{i}]\n  got:  {a}\n  want: {b}"));
        }
    }
    panic!("{what}\n{}", diffs.join("\n"));
}

/// `tsx` running the peer `script` against `url`, with `home` as `HOME`.
fn peer(script: &str, url: &str, home: &Path) -> Command {
    let root = common::node_reference();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests").join(script))
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("TMPDIR", "/tmp")
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .env("MASTER_KEY", "test-only-master-key-0123456789abcdef")
        .env("JWT_SECRET", "test-only-jwt-secret-0123456789abcdef")
        .env(
            "SESSION_SECRET",
            "test-only-session-secret-0123456789abcdef",
        )
        .env("NODE_ENV", "test")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url);
    cmd
}

fn node(url: &str, ops: &[Value]) -> (Vec<Value>, Value) {
    let home = tempfile::tempdir().unwrap();
    let out = peer("monitor-peer.ts", url, home.path())
        .arg(Value::Array(ops.to_vec()).to_string())
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "monitor peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut doc: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    let answers = doc["answers"].as_array().cloned().unwrap();
    (answers, doc["meta"].take())
}

/// The probe registry of the test: the real scheduling group, and the
/// browser-ext handlers a monitor may name with their permission actions
/// (`src/tools/browser-ext/index.ts`).
struct BrowserExtStub(Vec<Handler>);

impl ToolGroup for BrowserExtStub {
    fn id(&self) -> &'static str {
        "browser-ext"
    }
    fn handlers(&self) -> &[Handler] {
        &self.0
    }
    fn run(&self, _: &str, _: &Map<String, Value>, _: &ToolContext) -> Result<Value, ToolError> {
        Err(ToolError::Failed("not a probe run".into()))
    }
}

fn group(db: &PgPool) -> Arc<dyn ToolGroup> {
    let handler = |name, permission_action| Handler {
        name,
        description: "",
        parameters: json!({}),
        permission_action,
    };
    let browser_ext = BrowserExtStub(vec![
        handler("observe", "extract"),
        handler("screenshot", "screenshot"),
    ]);
    Arc::new(Monitor::new(
        db.clone(),
        vec![Arc::new(Scheduling::new(db.clone())), Arc::new(browser_ext)],
    ))
}

fn meta(group: &dyn ToolGroup) -> Value {
    let level = |l: Level| match l {
        Level::Allow => "ALLOW",
        Level::Ask => "ASK",
        Level::Deny => "DENY",
    };
    json!({
        "handlers": group.handlers().iter().map(|h| json!({
            "name": h.name, "description": h.description, "parameters": h.parameters,
            "permissionAction": h.permission_action,
        })).collect::<Vec<_>>(),
        "permissions": group.permissions().iter().map(|p| json!({
            "action": p.action, "description": p.description, "defaultLevel": level(p.default_level),
        })).collect::<Vec<_>>(),
    })
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let group = group(db);
    let mut answers = Vec::new();
    for op in ops {
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: op["ctx"]["userId"].as_str().unwrap().into(),
            session_id: op["ctx"]["sessionId"].as_str().unwrap().into(),
            role: op["ctx"]["role"].as_str().unwrap().into(),
            ..ToolContext::default()
        };
        let (g, name, args) = (
            Arc::clone(&group),
            op["tool"].as_str().unwrap().to_owned(),
            op["args"].as_object().cloned().unwrap(),
        );
        let answer = tokio::task::spawn_blocking(move || call(g.as_ref(), &name, &args, &ctx))
            .await
            .unwrap();
        answers.push(match answer {
            Ok(result) => json!({ "result": result }),
            Err(e) => json!({ "error": e.message() }),
        });
    }
    answers
}

async fn rows(db: &PgPool) -> Value {
    let rows = sqlx::query_scalar::<_, String>(
        r#"SELECT concat_ws(' | ', id::text, user_id::text, session_id::text, coalesce(generation, '-'), role,
                name, continuation, source::text, status, interval_seconds,
                to_char(deadline AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
                to_char(next_check_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
                coalesce(to_char(last_checked_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce(previous::text, '-'), coalesce(observation::text, '-'), coalesce(last_error, '-'),
                coalesce(lease_token::text, '-'),
                coalesce(to_char(lease_until AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                created_at > '2020-12-31', updated_at > '2020-12-31',
                deadline - created_at > interval '1 hour')
            FROM monitors ORDER BY session_id, name, status, role, source::text, created_at"#,
    )
    .fetch_all(db)
    .await
    .unwrap();
    json!({ "monitors": rows })
}

/// One seeded database per side, copied from the migrated one. Roles are
/// seeded by each side (Node's peer runs `seedRoles` itself).
async fn databases(url: &str, pool: PgPool) -> (String, String) {
    pool.close().await;
    let admin = PgPool::connect(&url.replace("/octipus", "/postgres"))
        .await
        .unwrap();
    for name in ["node_side", "rust_side"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE octipus"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let db = PgPool::connect(&url.replace("/octipus", &format!("/{name}")))
            .await
            .unwrap();
        sqlx::raw_sql(SEED).execute(&db).await.unwrap();
        if name == "rust_side" {
            assert!(octipus_db::seed::seed(&db).await.is_empty());
        }
        db.close().await;
    }
    admin.close().await;
    (
        url.replace("/octipus", "/node_side"),
        url.replace("/octipus", "/rust_side"),
    )
}

fn recorded() -> Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture())
            .expect("fixtures/monitor.json (record with RECORD_MONITOR_FIXTURE=1)"),
    )
    .unwrap()
}

/// The monitor row of `name` in a snapshot.
fn row<'a>(doc: &'a Value, name: &str) -> &'a str {
    doc["rows"]["monitors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|r| r.split(" | ").nth(5) == Some(name))
        .unwrap_or_else(|| panic!("no monitor {name}: {doc}"))
}

/// Facts the recorded result must show, whatever both sides agree on.
fn assert_semantics(doc: &Value) {
    // Trimmed, with the session's generation and the agent's role.
    let nightly = row(doc, "Nightly");
    assert!(
        nightly.contains("| gen-1 | general | Nightly | Report the build. |"),
        "{nightly}"
    );
    assert!(nightly.contains("| armed | 3600 |"), "{nightly}");
    // A browser source is stored trimmed, with the condition's default path.
    assert!(
        row(doc, "Browser").contains(r#""url": "https://ci.example/run/1""#),
        "{}",
        row(doc, "Browser")
    );
    // Pausing then resuming re-arms and drops the lease.
    let armed = row(doc, "Armed");
    assert!(armed.contains("| armed |"), "{armed}");
    assert!(armed.contains("| - | - | f | t |"), "{armed}");
    assert!(row(doc, "Ready").contains("| cancelled |"));
    assert!(row(doc, "Done").contains("| completed |"));
    assert!(row(doc, "Elsewhere").contains("| armed |"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let (node_answers, node_meta) = node(&node_url, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(node_answers, node_meta, rows(&node_db).await);

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_answers = rust(&rust_db, &ops).await;
    let rust_got = snapshot(
        rust_answers,
        meta(group(&rust_db).as_ref()),
        rows(&rust_db).await,
    );

    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_same(&rust_got, &got, "Rust differs from Node");
    assert_semantics(&got);

    // Node still leaks the query (#10).
    let (defects, _): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    for answer in node(&node_url, &defects).0 {
        assert!(
            answer["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Failed query")),
            "{answer}"
        );
    }

    if std::env::var_os("RECORD_MONITOR_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_same(
        &got,
        &recorded(),
        "Node no longer gives the recorded answers",
    );
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let got = snapshot(
        rust(&db, &ops()).await,
        meta(group(&db).as_ref()),
        rows(&db).await,
    );
    assert_same(
        &got,
        &recorded(),
        "Rust differs from the recorded Node result",
    );
}

/// Known issue #10: no SQL in an answer, and refused calls write nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let (ops, expected): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    assert_eq!(rust(&db, &ops).await, expected);
    assert_eq!(rows(&db).await, before, "a refused call wrote");
}

/// Exactly 19 active rows permit one create; all four active states count,
/// blocked/finished rows do not. Cancellation frees one slot again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cap_boundary_and_session_isolation_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    for db in [&node_db, &rust_db] {
        // Both were paused: 21 -> 19 active, while keeping all four active
        // states represented and adding excluded blocked rows.
        sqlx::query("UPDATE monitors SET status = 'blocked' WHERE session_id = $1::uuid AND name IN ('Filler 01', 'Filler 07')")
            .bind(S4)
            .execute(db)
            .await
            .unwrap();
    }
    let before = rows(&rust_db).await;
    let node_before = rows(&node_db).await;
    let denied = vec![
        op(U1, S4, "general", "pause", json!({ "id": M_ARMED })),
        op(U2, S4, "general", "resume", json!({ "id": M_PAUSED })),
        op(U1, S4, "general", "cancel", json!({ "id": M_READY })),
    ];
    let refused = rust(&rust_db, &denied).await;
    assert_eq!(refused, vec![json!({ "error": "Monitor not found" }); 3]);
    assert_eq!(node(&node_url, &denied).0, refused);
    assert_eq!(rows(&rust_db).await, before, "refused controls wrote rows");
    assert_eq!(
        rows(&node_db).await,
        node_before,
        "Node refused controls wrote rows"
    );

    let input = create(json!({ "kind": "event", "type": "agent.completed",
        "condition": { "operator": "changed" } }));
    // Unique stored names keep the row comparison independent of SQL tie order.
    let mut replacement = input.clone();
    replacement["name"] = json!("Replacement");
    let calls = vec![
        op(U1, S4, "general", "create", input.clone()),
        op(U1, S4, "general", "create", input.clone()),
        op(U1, S4, "general", "cancel", json!({ "id": M_OTHER })),
        op(U1, S4, "general", "create", replacement.clone()),
        op(U1, S4, "general", "create", replacement),
    ];
    let answers = rust(&rust_db, &calls).await;
    assert_eq!(answers[0]["result"]["status"], "armed");
    assert_eq!(answers[2]["result"]["status"], "cancelled");
    assert_eq!(answers[3]["result"]["status"], "armed");
    for i in [1, 4] {
        assert_eq!(
            answers[i],
            json!({ "error": "This session already has 20 active monitors" })
        );
    }
    let (node_answers, node_meta) = node(&node_url, &calls);
    assert_same(
        &snapshot(
            answers,
            meta(group(&rust_db).as_ref()),
            rows(&rust_db).await,
        ),
        &snapshot(node_answers, node_meta, rows(&node_db).await),
        "Rust differs from Node at the cap",
    );
}

/// A closed pool exercises real query failures: plain answer, no SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_failures_never_expose_queries() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let calls = vec![
        op1("list", json!({})),
        op1(
            "create",
            create(json!({ "kind": "time", "at": in_hours(2) })),
        ),
        op1("cancel", json!({ "id": M_ARMED })),
    ];
    assert_eq!(
        rust(&db, &calls).await,
        vec![json!({ "error": "Monitor query failed." }); calls.len()]
    );
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "Session not found",
        "This session already has 20 active monitors",
        "Probe is outside this agent’s tool scope",
        "Monitor probe must be a declared read-only action",
        "Unknown monitor probe",
        "is not registered",
        "Wake time must be in the future",
        "Monitor configuration is too large",
        "Missing required parameter",
        "unrecognized_keys",
        "invalid_union",
        "invalid_format",
        "safeint",
        "Monitor not found",
        "Monitor state changed or continuation has already started",
        "\"status\":\"cancelled\"",
        "<time>",
        "<new 1>",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
    assert_semantics(&recorded());
}

/// tests/monitor-events-peer.ts: Node's gateway subscriber, one step a line.
struct EventsPeer {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
    _home: tempfile::TempDir,
}

impl EventsPeer {
    fn start(url: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut child = peer("monitor-events-peer.ts", url, home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the repository's node_modules (tsx) is required");
        let out = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            out,
            _home: home,
        }
    }

    /// Sends `line`, answers the peer's reply line.
    fn step(&mut self, line: &str) -> String {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut reply = String::new();
        self.out.read_line(&mut reply).unwrap();
        assert!(!reply.is_empty(), "the events peer exited at {line}");
        reply.trim_end().to_owned()
    }
}

impl Drop for EventsPeer {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        if !matches!(self.child.wait(), Ok(s) if s.success()) {
            let _ = self.child.kill();
        }
    }
}

/// Deviation boundary (docs/handoffs/d0b6b649.md): Node's subscriber drops
/// a gateway event whose type is not in its in-process `eventTypes`, and a
/// monitor created through Rust does not add its type. So an event published
/// before Node's next tick with work is lost for good, not replayed; from
/// that tick on, the same event matches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_created_event_monitor_misses_events_until_nodes_refill() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, _) = databases(&url, pool).await;
    let db = PgPool::connect(&node_url).await.unwrap();
    let mut node = EventsPeer::start(&node_url);
    // No armed event monitor is seeded: Node's first tick learns no type.
    assert_eq!(node.step("start"), "ready");

    let source = json!({ "kind": "event", "type": "agent.completed",
        "condition": { "path": "payload.agentId", "operator": "equals", "value": "a-9" } });
    let created = rust(&db, &[op1("create", create(source))]).await;
    let id = created[0]["result"]["id"].as_str().unwrap().to_owned();
    let status = || {
        sqlx::query_scalar::<_, String>("SELECT status FROM monitors WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&db)
    };
    let event = json!({ "id": "e-1", "source": "agent", "type": "agent.completed", "userId": U1,
        "sessionId": S1, "timestamp": 0, "payload": { "agentId": "a-9" } });
    let publish = format!("publish {event}");

    assert_eq!(
        node.step(&publish),
        "published false",
        "matched before the refill"
    );
    assert_eq!(node.step("tick"), "ticked");
    assert_eq!(
        status().await.unwrap(),
        "armed",
        "the dropped event was replayed"
    );

    assert_eq!(node.step(&publish), "published true");
    for _ in 0..50 {
        if status().await.unwrap() == "ready" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the event after Node's refill did not match");
}
