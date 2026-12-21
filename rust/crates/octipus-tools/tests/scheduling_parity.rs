//! Scheduling tool parity: the same calls run through Node's handlers
//! (tests/scheduling-peer.ts, src/tools/scheduling/index.ts over
//! `HookManager`) and through [`octipus_tools::Scheduling`], each against its
//! own copy of one migrated and seeded database. Answers and the resulting
//! `hooks` rows must be equal, with fresh times masked and new ids numbered
//! by first appearance across answers and rows together. Seeded times (2020)
//! and the stored one-shot time (2099) are kept, so the millisecond cut and
//! the `scheduledAt` branch are checked.
//! `fixtures/scheduling.json` is Node's result, recorded with
//! `RECORD_SCHEDULING_FIXTURE=1`, so the check outlives src/.
//!
//! The deliberate fix (known issue #10, no SQL in errors) is checked by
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

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_tools::{Scheduling, ToolContext, ToolGroup, call};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const U3: &str = "33333333-3333-4333-8333-333333333333";
const H1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
const H2: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
const H3: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3";
const H4: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4";
const H5: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa5";
const ABSENT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa9";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}'),
  ('33333333-3333-4333-8333-333333333333', 'u3', '{}');
INSERT INTO hooks (id, user_id, name, description, trigger, trigger_config, action, action_config,
    is_enabled, priority, max_executions, execution_count, last_executed_at, next_run_at, last_error,
    created_at, updated_at) VALUES
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1', '11111111-1111-4111-8111-111111111111', 'Morning brief', 'daily',
   'schedule', '{"cronExpression": "0 9 * * *", "timezone": "Europe/Berlin", "heartbeatDayKey": "2020-01-01", "watchState": {"fp": "x"}}',
   'notify', '{"notifyOwner": true, "notifyMessage": "hi {{name}}"}',
   true, 9, NULL, 4, '2020-01-01 09:00:00.123456+00', '2020-01-02 09:00:00+00', NULL,
   '2020-01-01 08:00:00+00', '2020-01-01 08:00:00+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2', '11111111-1111-4111-8111-111111111111', 'Agent run', NULL,
   'agent_completed', '{}', 'spawn_agent', '{"agentPrompt": "old", "orchestrated": true, "notifyOwner": true}',
   false, 5, 3, 0, NULL, NULL, 'boom',
   '2020-01-02 08:00:00+00', '2020-01-02 08:00:00+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3', '22222222-2222-4222-8222-222222222222', 'Other user', NULL,
   'webhook', '{"webhookPath": "/x"}', 'webhook', '{"url": "http://example.invalid"}',
   true, 0, NULL, 0, NULL, NULL, NULL,
   '2020-01-03 08:00:00+00', '2020-01-03 08:00:00+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4', '11111111-1111-4111-8111-111111111111', 'One shot', NULL,
   'schedule', '{"scheduledAt": "2099-01-01T08:00:00.000Z"}', 'notify', '{"notifyOwner": true}',
   true, 3, 1, 0, NULL, '2099-01-01 08:00:00+00', NULL,
   '2020-01-04 08:00:00+00', '2020-01-04 08:00:00+00'),
  ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa5', '11111111-1111-4111-8111-111111111111', 'Doomed', NULL,
   'message_received', '{}', 'notify', '{}',
   true, 1, NULL, 0, NULL, NULL, NULL,
   '2020-01-05 08:00:00+00', '2020-01-05 08:00:00+00');
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scheduling.json")
}

fn op(user: &str, tool: &str, args: Value) -> Value {
    json!({ "ctx": { "userId": user }, "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    vec![
        op(U1, "list_hooks", json!({})),
        op(U2, "list_hooks", json!({})),
        op(U3, "list_hooks", json!({})),
        op(
            U1,
            "create_hook",
            json!({ "name": "Every quarter", "trigger": "schedule", "cron_expression": "*/15 * * * *",
                "action": "notify", "notify_message": "tick {{time}}" }),
        ),
        op(
            U1,
            "create_hook",
            json!({ "name": "Worker", "description": "runs an agent", "trigger": "agent_failed",
                "action": "spawn_agent", "agent_prompt": "fix it", "orchestrated": false,
                "max_executions": 3, "cron_expression": "0 9 * * *" }),
        ),
        op(
            U1,
            "create_hook",
            json!({ "name": "Off", "trigger": "webhook", "action": "notify", "notify_message": "",
                "is_enabled": false, "max_executions": null, "description": "" }),
        ),
        // Integral floats and exponent notation are plain integers in
        // JavaScript: 3.0 must reach the integer column (and jsonb) as 3.
        op(
            U1,
            "create_hook",
            json!({ "name": "Float max", "trigger": "webhook", "action": "spawn_agent",
                "agent_prompt": 2.0, "max_executions": 3.0 }),
        ),
        op(
            U1,
            "create_hook",
            json!({ "name": "Exp max", "trigger": "webhook", "action": "notify",
                "max_executions": 3e0 }),
        ),
        op(
            U2,
            "create_hook",
            json!({ "name": "No cron", "trigger": "schedule", "action": "spawn_agent" }),
        ),
        op(
            U2,
            "create_hook",
            json!({ "name": "Daily", "trigger": "schedule", "cron_expression": "30 7 * * *",
                "action": "execute_tool" }),
        ),
        op(
            U1,
            "create_hook",
            json!({ "name": "Bad cron", "trigger": "schedule", "cron_expression": "*/0 * * * *",
                "action": "notify" }),
        ),
        op(
            U1,
            "create_hook",
            json!({ "trigger": "schedule", "action": "notify" }),
        ),
        op(U1, "create_hook", json!({ "name": "x" })),
        op(
            U1,
            "update_hook",
            json!({ "id": H1, "cron_expression": "0 */2 * * *", "name": "Brief" }),
        ),
        op(
            U1,
            "update_hook",
            json!({ "id": H1, "notify_message": null }),
        ),
        op(
            U1,
            "update_hook",
            json!({ "id": H2, "notify_message": "done", "agent_prompt": "new",
                "description": null, "is_enabled": true, "name": "" }),
        ),
        op(
            U1,
            "update_hook",
            json!({ "id": H4, "cron_expression": "5 5 * * *" }),
        ),
        op(U1, "update_hook", json!({ "id": H2 })),
        op(U2, "update_hook", json!({ "id": H1, "name": "stolen" })),
        op(U1, "update_hook", json!({ "id": ABSENT, "name": "x" })),
        op(U1, "update_hook", json!({})),
        op(U1, "toggle_hook", json!({ "id": H2, "enabled": false })),
        op(U2, "toggle_hook", json!({ "id": H3, "enabled": "no" })),
        op(U1, "toggle_hook", json!({ "id": H3, "enabled": true })),
        op(U1, "toggle_hook", json!({ "id": H1 })),
        op(U1, "delete_hook", json!({ "id": H5 })),
        op(U1, "delete_hook", json!({ "id": H5 })),
        op(U1, "delete_hook", json!({ "id": H3 })),
        op(U1, "list_hooks", json!({})),
        op(U2, "list_hooks", json!({})),
        op(U1, "nope", json!({})),
    ]
}

/// Calls where Rust deliberately differs from Node: `(op, Rust's answer)`.
fn fixed() -> Vec<(Value, Value)> {
    let failed = json!({ "error": "Hook query failed." });
    let missing = json!({ "result": { "error": "Hook not found" } });
    vec![
        (op("system", "list_hooks", json!({})), failed.clone()),
        (
            op(
                U1,
                "create_hook",
                json!({ "name": "x", "trigger": "bogus", "action": "notify" }),
            ),
            failed,
        ),
        (
            op(U1, "update_hook", json!({ "id": "e975a9be", "name": "x" })),
            missing.clone(),
        ),
        (
            op(U1, "delete_hook", json!({ "id": "e975a9be" })),
            missing.clone(),
        ),
        (
            op(
                U1,
                "toggle_hook",
                json!({ "id": "e975a9be", "enabled": true }),
            ),
            missing,
        ),
    ]
}

/// Fresh times masked, seeded ones (2020, 2099) kept; `Date.toString` text
/// masked too, with or without the zone name (Rust has only UTC's; plan
/// deviation of item #56). Each new id becomes `<new N>` by first appearance within `v`,
/// so identity survives: mask answers and rows as ONE document.
fn mask(v: &Value) -> Value {
    let time =
        fancy_regex::Regex::new(r"20(?!20-|99-)\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let date = fancy_regex::Regex::new(
        r"[A-Z][a-z]{2} [A-Z][a-z]{2} \d\d \d{4} \d\d:\d\d:\d\d GMT[+-]\d{4}(?: \([^)]*\))?",
    )
    .unwrap();
    let id = fancy_regex::Regex::new(
        r"(?!(?:11111111|22222222|33333333|aaaaaaaa)-)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
    )
    .unwrap();
    let text = v.to_string();
    let text = time.replace_all(&text, "<time>");
    let text = date.replace_all(&text, "<date>");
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

fn snapshot(answers: Vec<Value>, rows: Value) -> Value {
    mask(&json!({ "answers": answers, "rows": rows }))
}

fn node(url: &str, ops: &[Value]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    cmd.arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/scheduling-peer.ts"))
        .arg(Value::Array(ops.to_vec()).to_string())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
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
    // The same local clock as this process (cron runs on wall-clock time):
    // the host zone, unless TZ names another.
    if let Some(tz) = std::env::var_os("TZ") {
        cmd.env("TZ", tz);
    }
    let out = cmd
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "scheduling peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let group: Arc<dyn ToolGroup> = Arc::new(Scheduling::new(db.clone()));
    let mut answers = Vec::new();
    for op in ops {
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: op["ctx"]["userId"].as_str().unwrap().into(),
            role: "general".into(),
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
        r#"SELECT concat_ws(' | ', id::text, user_id::text, name, coalesce(description, '-'), trigger::text,
                trigger_config::text, action::text, action_config::text, is_enabled, priority,
                coalesce(max_executions::text, '-'), execution_count,
                coalesce(to_char(last_executed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce(to_char(next_run_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce(last_error, '-'), coalesce(conditions::text, '-'), coalesce(cooldown_ms::text, '-'),
                coalesce(metadata::text, '-'), updated_at > '2020-12-31')
            FROM hooks ORDER BY user_id, name"#,
    )
    .fetch_all(db)
    .await
    .unwrap();
    json!({ "hooks": rows })
}

/// One seeded database per side, copied from the migrated one.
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
            .expect("fixtures/scheduling.json (record with RECORD_SCHEDULING_FIXTURE=1)"),
    )
    .unwrap()
}

/// The hook row of `name` in a snapshot.
fn row<'a>(doc: &'a Value, name: &str) -> &'a str {
    doc["rows"]["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|r| r.split(" | ").nth(2) == Some(name))
        .unwrap_or_else(|| panic!("no hook {name}: {doc}"))
}

/// Facts the recorded result must show, whatever both sides agree on.
fn assert_semantics(doc: &Value) {
    // A cron change keeps the server-owned keys and recomputes the next run.
    let brief = row(doc, "Brief");
    assert!(
        brief.contains(r#""heartbeatDayKey": "2020-01-01""#),
        "{brief}"
    );
    assert!(brief.contains(r#""watchState": {"fp": "x"}"#), "{brief}");
    assert!(
        brief.contains(r#""cronExpression": "0 */2 * * *""#),
        "{brief}"
    );
    // The stored one-shot time wins over a new cron expression.
    assert!(row(doc, "One shot").contains("2099-01-01T08:00:00.000Z"));
    // The other user's hook is untouched by U1's refused calls.
    assert!(
        row(doc, "Other user").contains("| f |"),
        "toggled by its owner"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_answers = node(&node_url, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(node_answers, rows(&node_db).await);

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let rust_answers = rust(&rust_db, &ops).await;
    let rust_got = snapshot(rust_answers, rows(&rust_db).await);

    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    assert_eq!(rust_got["rows"], got["rows"], "the rows differ");
    assert_semantics(&got);

    // Node still leaks the query (#10).
    let (defects, _): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    for answer in node(&node_url, &defects) {
        assert!(
            answer["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Failed query")),
            "{answer}"
        );
    }

    if std::env::var_os("RECORD_SCHEDULING_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let got = snapshot(rust(&db, &ops()).await, rows(&db).await);
    assert_eq!(got, recorded());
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

/// A closed pool exercises real query failures: plain answer, no SQL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_failures_never_expose_queries() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let calls = vec![
        op(U1, "list_hooks", json!({})),
        op(
            U1,
            "create_hook",
            json!({ "name": "private", "trigger": "webhook", "action": "notify" }),
        ),
        op(U1, "update_hook", json!({ "id": H1, "name": "private" })),
        op(U1, "delete_hook", json!({ "id": H1 })),
        op(U1, "toggle_hook", json!({ "id": H1, "enabled": true })),
    ];
    assert_eq!(
        rust(&db, &calls).await,
        vec![json!({ "error": "Hook query failed." }); calls.len()]
    );
}

/// The fixture exercises every outcome the test claims to cover.
#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "No hooks configured.",
        "next run: <date>",
        "Invalid time value",
        "Missing required parameter",
        "Not authorized",
        "Hook not found",
        "Deleted hook",
        "disabled",
        "2020-01-01T09:00:00.123Z",
        "<time>",
        "<new 1>",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
    assert_semantics(&recorded());
}

/// Refusals must leave every column untouched, including `updated_at`.
/// Compare Node's answers too: a masked final snapshot alone can hide writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_updates_are_atomic_and_owner_scoped() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let calls = vec![
        op(
            U2,
            "update_hook",
            json!({"id": H1, "cron_expression": "*/0 * * * *", "name": "stolen"}),
        ),
        op(U2, "delete_hook", json!({"id": H1})),
        op(U2, "toggle_hook", json!({"id": H1, "enabled": false})),
        op(
            U1,
            "update_hook",
            json!({"id": H1, "name": "partial", "description": null, "notify_message": "partial", "cron_expression": "*/0 * * * *"}),
        ),
        op(
            U1,
            "create_hook",
            json!({"name": "partial", "trigger": "schedule", "action": "notify", "cron_expression": "*/0 * * * *"}),
        ),
        op(U1, "toggle_hook", json!({"id": ABSENT, "enabled": true})),
        op(U1, "delete_hook", json!({"id": ABSENT})),
    ];
    let expected = vec![
        json!({"result": {"error": "Not authorized"}}),
        json!({"result": {"error": "Not authorized"}}),
        json!({"result": {"error": "Not authorized"}}),
        json!({"error": "Invalid time value"}),
        json!({"error": "Invalid time value"}),
        json!({"result": {"error": "Hook not found"}}),
        json!({"result": {"error": "Hook not found"}}),
    ];
    for (url, is_node) in [(&node_url, true), (&rust_url, false)] {
        let db = PgPool::connect(url).await.unwrap();
        let sql = "SELECT jsonb_agg(to_jsonb(h) ORDER BY id)::text FROM hooks h";
        let before: String = sqlx::query_scalar(sql).fetch_one(&db).await.unwrap();
        let answers = if is_node {
            node(url, &calls)
        } else {
            rust(&db, &calls).await
        };
        assert_eq!(answers, expected, "Node peer: {is_node}");
        let after: String = sqlx::query_scalar(sql).fetch_one(&db).await.unwrap();
        assert_eq!(after, before, "refusal mutated a row; Node peer: {is_node}");
    }
}

/// Diagnostic timings only; isolated databases and equal answers/state.
/// Includes Node peer startup, so this is not an API latency benchmark.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "explicit Node/Rust scheduling read benchmark"]
async fn benchmark_hook_reads() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let calls: Vec<_> = (0..30).map(|_| op(U1, "list_hooks", json!({}))).collect();
    let start = std::time::Instant::now();
    let node_answers = node(&node_url, &calls);
    let node_elapsed = start.elapsed();
    let db = PgPool::connect(&rust_url).await.unwrap();
    let start = std::time::Instant::now();
    let rust_answers = rust(&db, &calls).await;
    let rust_elapsed = start.elapsed();
    assert_eq!(rust_answers, node_answers);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    assert_eq!(rows(&db).await, rows(&node_db).await);
    eprintln!(
        "30 hook reads including Node peer startup: Node {node_elapsed:?}; Rust {rust_elapsed:?}"
    );
}
