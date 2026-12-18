//! Tasks tool parity: the same calls run through Node's handlers
//! (tests/tasks-peer.ts, src/tools/tasks/index.ts) and through
//! [`octipus_api::Tasks`], each against its own copy of one migrated and
//! seeded database. Answers and the resulting `tasks`, `task_user_state`,
//! `task_comments`, `task_note_links`, `task_mutated` audit and
//! `notifications` rows (the wakeups' §2.1 obligations) must be equal, with
//! write stamps (`<now>`), today's date and new ids masked (new ids numbered
//! by first appearance across answers and rows together, so a row pointing at
//! the wrong new id differs). Other fresh times keep their time of day and
//! their day relative to today, so scheduling differences still show. Seeded times (2020, 2030, 2099) are kept.
//! `fixtures/tasks.json` is Node's result, recorded with
//! `RECORD_TASKS_FIXTURE=1`, so the check outlives src/.
//!
//! Deliberate differences are checked by Rust-only tests below: a database
//! error answers `Task query failed.` (known issue #10), `dueToday` ends in
//! the user's zone, and the unported paths (`todos_from_note` in a space or
//! with an embedding model, a space turn without the front's state) say so.
//! Space turns run against Node below (`space_turns_match_node`). `todos_from_note` runs against Node
//! below, note body and links included. Personal note-line ticks also run against
//! Node below, including Markdown boundaries and unchanged lines.
//!
//! Needs Docker (label `octipus-rust-test=1`, removed on drop); the live
//! comparison also needs the repository's `node_modules`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::format_push_string
)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use octipus_api::pipeline::Native;
use octipus_api::{AppState, Tasks};
use octipus_core::config::Env;
use octipus_tools::{ToolContext, ToolError, ToolGroup, call};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
const S1: &str = "dddddddd-dddd-4ddd-8ddd-000000000001";
const N1: &str = "cccccccc-cccc-4ccc-8ccc-000000000001";
const N3: &str = "cccccccc-cccc-4ccc-8ccc-000000000003";
const ABSENT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-000000000099";

fn t(n: u8) -> String {
    format!("aaaaaaaa-aaaa-4aaa-8aaa-0000000000{n:02}")
}

fn seed() -> String {
    let row = |n: u8, user: &str, title: &str, extra: &str, values: &str| {
        format!(
            "INSERT INTO tasks (id, user_id, title, created_at, updated_at{extra}) VALUES ('{}', '{user}', '{title}', {values});\n",
            t(n)
        )
    };
    let at = |day: &str| format!("'2020-01-{day} 10:00:00+00', '2020-01-{day} 10:00:00+00'");
    let mut sql = format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}'), ('{U2}', 'u2', '{{}}');
         INSERT INTO sessions (id, user_id, channel_type, channel_id, protection_level, flow_label)
           VALUES ('{S1}', '{U1}', 'webchat', 'x', 3, '{{\"private\": \"Mail\"}}');
         INSERT INTO notes (id, user_id, slug, title, body_sha256, archived_at) VALUES
           ('{N1}', '{U1}', 'shopping', 'Shopping list', 'x', NULL),
           ('cccccccc-cccc-4ccc-8ccc-000000000002', '{U1}', 'ideas', 'Ideas', 'y', '2020-01-01'),
           ('{N3}', '{U2}', 'theirs', 'Theirs', 'z', NULL);\n"
    );
    sql += &row(
        1,
        U1,
        "Write report",
        ", status, priority, category, due_at",
        &format!("{}, 'open', 2, 'Work', '2099-01-01 10:00:00+00'", at("01")),
    );
    sql += &row(
        2,
        U1,
        "Buy milk",
        ", category",
        &format!("{}, 'Shopping'", at("02")),
    );
    sql += &row(
        3,
        U1,
        "Phase",
        ", category",
        &format!("{}, 'Work'", at("03")),
    );
    sql += &row(
        4,
        U1,
        "Step one",
        ", parent_id",
        &format!("{}, '{}'", at("04"), t(3)),
    );
    sql += &row(
        5,
        U1,
        "Step two",
        ", parent_id, status, completed_at",
        &format!("{}, '{}', 'done', '2020-01-05 11:00:00+00'", at("05"), t(3)),
    );
    sql += &row(
        6,
        U1,
        "Blocked task",
        ", blocked_by",
        &format!("{}, '{{{}}}'", at("06"), t(1)),
    );
    sql += &row(
        7,
        U1,
        "Old done",
        ", status, completed_at",
        &format!("{}, 'done', '2020-02-01 10:00:00.123+00'", at("07")),
    );
    sql += &row(
        8,
        U1,
        "Archived",
        ", status",
        &format!("{}, 'archived'", at("08")),
    );
    sql += &row(
        9,
        U1,
        "Held",
        ", status, checked_out_by, checked_out_at",
        &format!("{}, 'in_progress', 'other@s', now()", at("09")),
    );
    sql += &row(
        10,
        U1,
        "Stale hold",
        ", status, checked_out_by, checked_out_at",
        &format!("{}, 'in_progress', 'other@x', '2020-01-01'", at("10")),
    );
    sql += &row(
        11,
        U1,
        "Daily standup",
        ", repeat, due_at",
        &format!(
            "{}, '{{\"unit\": \"day\", \"interval\": 1, \"tz\": \"UTC\"}}', '2020-03-01 09:00:00+00'",
            at("11")
        ),
    );
    sql += &row(
        12,
        U1,
        "Future occurrence",
        ", repeat, due_at",
        &format!(
            "{}, '{{\"unit\": \"week\", \"interval\": 1, \"tz\": \"UTC\"}}', '2099-06-01 09:00:00+00'",
            at("12")
        ),
    );
    sql += &row(
        13,
        U1,
        "Overdue",
        ", due_at",
        &format!(
            "{}, date_trunc('day', now()) - interval '3 days' + interval '9 hours'",
            at("13")
        ),
    );
    sql += &row(
        14,
        U1,
        "Due today",
        ", due_at",
        &format!(
            "{}, date_trunc('day', now()) + interval '23:59:59.999'",
            at("14")
        ),
    );
    sql += &row(15, U1, "Earlier pick", "", &at("15"));
    sql += &row(16, U1, "Starred", "", &at("16"));
    sql += &row(
        17,
        U1,
        "Inbound mail",
        ", source",
        "now() - interval '1 hour', now() - interval '1 hour', 'email'",
    );
    sql += &row(
        18,
        U1,
        "Done today",
        ", status, completed_at",
        &format!("{}, 'done', now()", at("18")),
    );
    sql += &row(
        19,
        U1,
        "Waits on milk",
        ", blocked_by",
        &format!("{}, '{{{}}}'", at("19"), t(2)),
    );
    sql += &row(20, U2, "Other user task", "", &at("20"));
    sql += &format!(
        "INSERT INTO task_user_state (task_id, user_id, important, my_day_on, sort_order) VALUES
           ('{}', '{U1}', false, current_date - 1, NULL),
           ('{}', '{U1}', true, NULL, 5),
           ('{}', '{U1}', false, current_date, NULL);
         INSERT INTO task_note_links (task_id, note_id, anchor, created_by, created_at) VALUES
           ('{}', '{N1}', 'abc123', '{U1}', '2020-01-02'),
           ('{}', 'cccccccc-cccc-4ccc-8ccc-000000000002', NULL, '{U1}', '2020-01-03');",
        t(15),
        t(16),
        t(18),
        t(2),
        t(2)
    );
    sql
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tasks.json")
}

fn op(tool: &str, args: Value) -> Value {
    json!({ "ctx": { "userId": U1 }, "tool": tool, "args": args })
}

fn op_as(ctx: Value, tool: &str, args: Value) -> Value {
    json!({ "ctx": ctx, "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let pm = json!({ "userId": U1, "sessionId": S1, "role": "pm", "agentId": "agent-2" });
    let session = json!({ "userId": U1, "sessionId": S1 });
    let pipeline = json!({ "userId": U1, "metadata": { "pipelineId": "p1", "nodeKey": "n1" } });
    vec![
        op("list_tasks", json!({})),
        op("list_tasks", json!({ "status": "all" })),
        op("list_tasks", json!({ "status": "done" })),
        op("list_tasks", json!({ "category": "Work" })),
        op("list_tasks", json!({ "category": "none" })),
        op("list_tasks", json!({ "view": "next" })),
        op(
            "list_tasks",
            json!({ "view": "next", "limit": 2, "category": "Work" }),
        ),
        op("list_tasks", json!({ "view": "today" })),
        op("list_tasks", json!({ "dueToday": true })),
        op("checkout_task", json!({ "id": t(12) })),
        op("checkout_task", json!({ "id": t(12), "now": true })),
        op(
            "create_task",
            json!({ "title": "New errand", "notes": "n", "priority": "2", "category": " Errands ",
                "dueAt": "2030-05-01", "remindAt": "2030-04-30", "estimate": " M ", "important": true,
                "myDay": true, "noteId": N1, "blockedBy": [t(1), t(1), " "], "parentId": t(16),
                "repeat": "every 2 weeks", "assigneeKind": "role", "assigneeRef": " pm ", "source": "email" }),
        ),
        op(
            "create_task",
            json!({ "title": "x", "remindAt": "garbage" }),
        ),
        op("create_task", json!({ "title": "x", "remindAt": 5 })),
        op("create_task", json!({ "title": "x", "repeat": "hourly" })),
        op("create_task", json!({ "title": "x", "parentId": t(20) })),
        op(
            "create_task",
            json!({ "title": "x", "blockedBy": ["not-a-uuid"] }),
        ),
        op(
            "create_task",
            json!({ "title": "x", "assigneeKind": "user", "assigneeRef": U2 }),
        ),
        op("create_task", json!({ "title": "x", "noteId": N3 })),
        op("create_task", json!({})),
        op_as(
            session.clone(),
            "create_task",
            json!({ "title": "From session", "dueAt": "2030-06-01T08:30:00Z" }),
        ),
        op(
            "create_task",
            json!({ "title": "Monthly", "repeat": "monthly", "dueAt": "2030-01-31T12:00:00Z" }),
        ),
        op(
            "create_task",
            json!({ "title": "Weekdays", "repeat": { "unit": "week", "weekdays": [5, 1, 1] },
                "assigneeKind": "user", "assigneeRef": U1 }),
        ),
        op(
            "add_tasks",
            json!({ "items": [
                { "title": "Plan", "phase": "Q1", "children": ["Design",
                    { "title": "Build", "blockedBy": ["design", t(1)], "estimate": " L ", "detail": " d " }] },
                { "title": "Ship", "dependsOn": "#3", "due": "2030-02-02", "priority": 3 },
            ] }),
        ),
        op(
            "add_tasks",
            json!({ "items": [{ "title": "x", "blockedBy": ["missing"] }] }),
        ),
        op(
            "add_tasks",
            json!({ "items": [{ "title": "x", "blockedBy": [t(20)] }] }),
        ),
        op("add_tasks", json!({ "items": [] })),
        op_as(
            session,
            "add_tasks",
            json!({ "items": ["Solo"], "source": "research" }),
        ),
        op(
            "update_task",
            json!({ "id": t(2), "title": "Buy oat milk", "dueAt": "", "category": "", "important": true }),
        ),
        op("update_task", json!({ "id": t(4), "parentId": t(4) })),
        op("update_task", json!({ "id": t(3), "parentId": t(4) })),
        op("update_task", json!({ "id": t(9), "title": "steal" })),
        op("update_task", json!({ "id": ABSENT, "title": "x" })),
        op(
            "update_task",
            json!({ "id": t(1), "status": "in_progress", "assigneeKind": "", "myDay": false, "priority": 9 }),
        ),
        op("update_task", json!({ "id": t(7), "status": "open" })),
        op("update_task", json!({ "id": t(12), "repeat": "none" })),
        op(
            "update_task",
            json!({ "id": t(16), "dueAt": "2030-03-03", "remindAt": "2030-03-02T10:00:00Z",
                "estimate": "", "blockedBy": [t(19)] }),
        ),
        op("complete_task", json!({ "id": t(4) })),
        op("complete_task", json!({ "id": t(1) })),
        op("complete_task", json!({ "id": t(11) })),
        op("complete_task", json!({ "id": t(11) })),
        op("update_task", json!({ "id": t(11), "status": "open" })),
        op("complete_task", json!({ "id": t(9) })),
        op("complete_task", json!({ "id": ABSENT })),
        op_as(pm.clone(), "checkout_task", json!({ "id": t(2) })),
        op_as(pm.clone(), "checkout_task", json!({ "id": t(2) })),
        op("checkout_task", json!({ "id": t(2) })),
        op("checkout_task", json!({ "id": t(19) })),
        op("checkout_task", json!({ "id": t(8) })),
        op("checkout_task", json!({ "id": t(10) })),
        op("checkout_task", json!({ "id": t(2), "release": true })),
        op_as(
            pm.clone(),
            "checkout_task",
            json!({ "id": t(2), "release": true }),
        ),
        op_as(pm, "checkout_task", json!({ "id": t(2), "release": true })),
        op("checkout_task", json!({ "id": ABSENT, "release": true })),
        op_as(pipeline, "checkout_task", json!({ "id": t(15) })),
        op(
            "add_task_comment",
            json!({ "id": t(2), "body": "  progress  " }),
        ),
        op("add_task_comment", json!({ "id": t(2), "body": "   " })),
        op("add_task_comment", json!({ "id": t(20), "body": "x" })),
        op("add_task_comment", json!({ "id": t(2), "body": 5 })),
        op("list_tasks", json!({})),
        op("list_tasks", json!({ "view": "today" })),
        op(
            "list_tasks",
            json!({ "status": "all", "assigneeKind": "role", "assigneeRef": "pm" }),
        ),
        op_as(json!({ "userId": U2 }), "list_tasks", json!({})),
        op("nope", json!({})),
    ]
}

/// Whether `b` at `i` has the shape `pattern` (`9` a digit, `x` lower hex,
/// anything else itself).
fn shaped(b: &[u8], i: usize, pattern: &str) -> bool {
    b.len() >= i + pattern.len()
        && pattern.bytes().zip(&b[i..]).all(|(p, c)| match p {
            b'9' => c.is_ascii_digit(),
            b'x' => c.is_ascii_digit() || (b'a'..=b'f').contains(c),
            _ => p == *c,
        })
}

const ISO: &str = "9999-99-99T99:99:99.999Z";
const UUID: &str = "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx";
const WRITE_STAMPS: [&str; 4] = ["completedAt", "createdAt", "updatedAt", "checkedOutAt"];

/// Whether the time following `before` is a write stamp: its field name
/// (`"completedAt":"`, escaped `\"completedAt\": \"`, or `completedAt=`)
/// is one of `WRITE_STAMPS`.
fn write_stamp(before: &str) -> bool {
    let quoted = |s: &str| s.trim_end_matches(['"', '\\', ' ']).len();
    let k = &before[..quoted(before)];
    let Some(k) = k.strip_suffix(':').or_else(|| k.strip_suffix('=')) else {
        return false;
    };
    let k = &k[..quoted(k)];
    let name = k
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or("");
    WRITE_STAMPS.contains(&name)
}

const SEEDED: [&str; 5] = ["11111111", "22222222", "aaaaaaaa", "cccccccc", "dddddddd"];

/// Fresh times (years other than the seeded 2020, 2030, 2099), today's and
/// yesterday's date and new ids masked: each new id becomes `<new N>`, N
/// counting distinct ids in order of first appearance, so mask answers and
/// rows as ONE document. A write stamp (a `WRITE_STAMPS` field, in rows
/// `completedAt=`) within ten minutes of now becomes `<now>`; any other time,
/// scheduled ones included however close to now, keeps its time of day and
/// its day relative to today (`<day+1>T09:00:00.000Z`), so a scheduling
/// difference such as a due time minutes off still differs. Row lists are
/// sorted after masking (their raw order follows random ids).
fn mask(v: &Value) -> Value {
    let text = v.to_string();
    let b = text.as_bytes();
    let mut out = String::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if shaped(b, i, ISO) && !["2020-", "2030-", "2099-"].contains(&&text[i..i + 5]) {
            let at = chrono::DateTime::parse_from_rfc3339(&text[i..i + ISO.len()]).unwrap();
            let now = chrono::Utc::now();
            if write_stamp(&text[..i]) && (now - at.to_utc()).num_seconds().abs() <= 600 {
                out.push_str("<now>");
            } else {
                let days = (at.date_naive() - now.date_naive()).num_days();
                out.push_str(&format!("<day{days:+}>{}", &text[i + 10..i + ISO.len()]));
            }
            i += ISO.len();
        } else if shaped(b, i, UUID) && !SEEDED.contains(&&text[i..i + 8]) {
            let id = &text[i..i + UUID.len()];
            let n = seen.iter().position(|s| *s == id).unwrap_or_else(|| {
                seen.push(id);
                seen.len() - 1
            });
            out.push_str(&format!("<new {}>", n + 1));
            i += UUID.len();
        } else {
            let c = text[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    let today = chrono::Utc::now().date_naive();
    let out = mask_standup_age(&out, today)
        .replace(&today.format("%Y-%m-%d").to_string(), "<today>")
        .replace(
            &today.pred_opt().unwrap().format("%Y-%m-%d").to_string(),
            "<yesterday>",
        );
    let mut doc: Value = serde_json::from_str(&out).unwrap();
    if let Some(Value::Object(tables)) = doc.get_mut("rows") {
        for rows in tables.values_mut() {
            if let Value::Array(list) = rows {
                list.sort_by_key(Value::to_string);
            }
        }
    }
    doc
}

/// Daily standup is seeded due 2020-03-01 09:00 UTC, so its overdue reason
/// counts days since then and grows each day. Only the exact count for
/// `today` (UTC, the seeded users' timezone) becomes `<days since 2020-03-01>`;
/// any other count, an off-by-one included, stays as it is and still differs.
fn mask_standup_age(text: &str, today: chrono::NaiveDate) -> String {
    let seeded = chrono::NaiveDate::from_ymd_opt(2020, 3, 1).unwrap();
    let days = (today - seeded).num_days();
    text.replace(
        &format!("was due {days} days ago"),
        "was due <days since 2020-03-01> days ago",
    )
}

fn snapshot(answers: Vec<Value>, rows: Value) -> Value {
    mask(&json!({ "answers": answers, "rows": rows }))
}

fn node(url: &str, ops: &[Value]) -> Vec<Value> {
    node_with(url, ops, &[])
}

/// `node` with extra `--import` preloads, run before the peer.
fn node_with(url: &str, ops: &[Value], preloads: &[&Path]) -> Vec<Value> {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(root.join("node_modules/.bin/tsx"));
    for preload in preloads {
        cmd.arg("--import").arg(preload);
    }
    let out = cmd
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-api/tests/tasks-peer.ts"))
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
        .env("TZ", "UTC")
        .env("LOG_LEVEL", "fatal")
        .env("STORAGE_MODE", "external")
        .env("DATABASE_URL", url)
        .output()
        .expect("the repository's node_modules (tsx) is required");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "tasks peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn context(ctx: &Value) -> ToolContext {
    let s = |k: &str| ctx.get(k).and_then(Value::as_str).map(str::to_owned);
    ToolContext {
        agent_id: s("agentId").unwrap_or_else(|| "agent-1".into()),
        user_id: s("userId").unwrap_or_default(),
        session_id: s("sessionId").unwrap_or_default(),
        role: s("role").unwrap_or_else(|| "general".into()),
        pipeline_id: ctx["metadata"]["pipelineId"].as_str().map(str::to_owned),
        node_key: ctx["metadata"]["nodeKey"].as_str().map(str::to_owned),
        ..ToolContext::default()
    }
}

async fn run_one(group: Arc<dyn ToolGroup>, op: &Value, ctx: ToolContext) -> Value {
    let (name, args) = (
        op["tool"].as_str().unwrap().to_owned(),
        op["args"].as_object().cloned().unwrap(),
    );
    let answer = tokio::task::spawn_blocking(move || call(group.as_ref(), &name, &args, &ctx))
        .await
        .unwrap();
    match answer {
        Ok(result) => json!({ "result": result }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let group: Arc<dyn ToolGroup> = Arc::new(Tasks::new(db.clone()));
    let mut answers = Vec::new();
    for op in ops {
        answers.push(run_one(Arc::clone(&group), op, context(&op["ctx"])).await);
    }
    answers
}

async fn rows(db: &PgPool) -> Value {
    let q = |sql: &'static str| async move {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_all(db)
            .await
            .unwrap()
    };
    json!({
        "tasks": q(r#"SELECT concat_ws(' | ', id, user_id, title, coalesce(notes, '-'), status, priority,
                coalesce(category, '-'), coalesce(parent_id::text, '-'), blocked_by::text, coalesce(estimate, '-'),
                coalesce(assignee_kind, '-'), coalesce(assignee_ref, '-'), coalesce(checked_out_by, '-'),
                checked_out_at IS NOT NULL, coalesce(checkout_run_id, '-'),
                coalesce(to_char(due_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce(to_char(remind_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce(to_char(reminded_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce('completedAt=' || to_char(completed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'), '-'),
                coalesce(repeat::text, '-'), coalesce(repeat_next_id::text, '-'), source,
                coalesce(source_ref::text, '-'), updated_at <> created_at) FROM tasks"#).await,
        "states": q(r"SELECT concat_ws(' | ', task_id, user_id, important, coalesce(my_day_on::text, '-'),
                coalesce(sort_order::text, '-')) FROM task_user_state").await,
        "comments": q(r"SELECT concat_ws(' | ', task_id, user_id, author_kind, author_ref, body) FROM task_comments").await,
        "links": q(r"SELECT concat_ws(' | ', task_id, note_id, coalesce(anchor, '-'), coalesce(pending_checked::text, '-'))
                FROM task_note_links").await,
        "audit": q(r"SELECT concat_ws(' | ', user_id, resource_type, resource_id, coalesce(session_id::text, '-'), details::text)
                FROM audit_log WHERE action = 'task_mutated'").await,
        "notifications": q(r"SELECT concat_ws(' | ', user_id, coalesce(workspace_id::text, '-'), type, title,
                coalesce(body, '-'), coalesce(metadata::text, '-')) FROM notifications").await,
    })
}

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
        sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
            .execute(&db)
            .await
            .unwrap();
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
            .expect("fixtures/tasks.json (record with RECORD_TASKS_FIXTURE=1)"),
    )
    .unwrap()
}

/// The parameter schemas of the Rust handlers, by name (Node's `__schemas`).
fn rust_schemas() -> Value {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    let group = Tasks::new(db);
    Value::Object(
        group
            .handlers()
            .iter()
            .map(|h| (h.name.to_owned(), h.parameters.clone()))
            .collect::<Map<_, _>>(),
    )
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
    for table in got["rows"].as_object().unwrap().keys() {
        assert_eq!(
            rust_got["rows"][table], got["rows"][table],
            "the {table} rows differ"
        );
    }

    let schemas = node(
        &node_url,
        &[json!({ "tool": "__schemas", "args": {}, "ctx": {} })],
    );
    assert_eq!(rust_schemas(), schemas[0]["result"], "the schemas differ");

    if std::env::var_os("RECORD_TASKS_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&got).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(recorded(), got, "Node no longer gives the recorded answers");
}

/// The peer's answer outgrows the 64 KiB pipe buffer and still arrives whole
/// and parseable before it exits. A preload defers every stdout write by one
/// event-loop turn, so a peer that exits right after `console.log` loses its
/// output every time, not only under load (C2 run 20261211T190053Z: "EOF
/// while parsing a string" at column 8192).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_answer_above_pipe_buffer_arrives_whole() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, _) = databases(&url, pool).await;
    let dir = tempfile::tempdir().unwrap();
    let defer = dir.path().join("defer-stdout.mjs");
    std::fs::write(
        &defer,
        "const write = process.stdout.write.bind(process.stdout);\n\
         process.stdout.write = (...args) => { setImmediate(() => write(...args)); return false; };\n",
    )
    .unwrap();
    let ops = vec![json!({ "tool": "__schemas", "args": {}, "ctx": {} }); 64];
    let answers = node_with(&node_url, &ops, &[&defer]);
    let bytes = Value::Array(answers.clone()).to_string().len();
    assert!(
        bytes > 2 * 65_536,
        "answer too small to cross the pipe buffer: {bytes}"
    );
    assert_eq!(answers.len(), ops.len());
    let schemas = rust_schemas();
    for (i, answer) in answers.iter().enumerate() {
        assert_eq!(answer["result"], schemas, "answer {i} differs");
    }
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let got = snapshot(rust(&db, &ops()).await, rows(&db).await);
    let want = recorded();
    for (i, answer) in want["answers"].as_array().unwrap().iter().enumerate() {
        assert_eq!(&got["answers"][i], answer, "op {i}: {}", ops()[i]);
    }
    assert_eq!(got["rows"], want["rows"]);
}

/// The fixture exercises the outcomes the test claims to cover.
/// Distinct scheduled times close to now stay distinct after masking; only
/// write stamps collapse to `<now>` (review finding on 3d28c55f).
#[test]
fn mask_keeps_near_term_schedules_apart() {
    let at = |mins: i64| {
        (chrono::Utc::now() + chrono::Duration::minutes(mins))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    };
    let (soon, later, done) = (at(2), at(7), at(-1));
    let doc = mask(&json!({
        "answers": [
            { "dueAt": soon, "completedAt": done },
            { "dueAt": later, "remindAt": soon },
            format!("{{\"dueAt\": \"{soon}\", \"updatedAt\": \"{done}\"}}"),
        ],
        "rows": { "tasks": [format!("x | {soon} | completedAt={done}")] },
    }));
    let a = &doc["answers"];
    assert_ne!(a[0]["dueAt"], a[1]["dueAt"], "{doc}");
    assert!(a[0]["dueAt"].as_str().unwrap().starts_with("<day"), "{doc}");
    assert_eq!(a[1]["remindAt"], a[0]["dueAt"], "{doc}");
    assert_eq!(a[0]["completedAt"], "<now>", "{doc}");
    let text = a[2].as_str().unwrap();
    assert!(
        text.contains("\"updatedAt\": \"<now>\"") && text.contains("\"dueAt\": \"<day"),
        "{text}"
    );
    let row = doc["rows"]["tasks"][0].as_str().unwrap();
    assert!(
        row.contains("| <day") && row.ends_with("completedAt=<now>"),
        "{row}"
    );
}

#[test]
fn write_stamp_accepts_only_exact_write_field_names() {
    for name in WRITE_STAMPS {
        for before in [
            format!("\"{name}\":\""),
            format!("\\\"{name}\\\": \\\""),
            format!("row | {name}="),
        ] {
            assert!(write_stamp(&before), "{before:?}");
        }
    }
    for before in [
        "",
        "completedAt",
        "completedAtSuffix=",
        "lastCompletedAt=",
        "completed_at=",
        "CompletedAt=",
        "\"dueAt\":\"",
        "\"remindAt\":\"",
        "\"completedAt\":null,\"dueAt\":\"",
    ] {
        assert!(!write_stamp(before), "{before:?}");
    }
}

#[test]
fn mask_preserves_identity_links_and_detects_changed_references() {
    let first = "12345678-1234-4234-8234-123456789abc";
    let second = "87654321-4321-4321-8321-cba987654321";
    let doc = json!({
        "answers": [{ "id": first, "parentId": second, "title": "Überfällig 🦞" }],
        "rows": { "tasks": [second, first, first, U1] },
    });
    let before = doc.clone();
    let masked = mask(&doc);
    assert_eq!(doc, before, "mask must not mutate its input");
    assert_eq!(masked["answers"][0]["id"], "<new 1>");
    assert_eq!(masked["answers"][0]["parentId"], "<new 2>");
    assert_eq!(masked["answers"][0]["title"], "Überfällig 🦞");
    assert_eq!(
        masked["rows"]["tasks"],
        json!([U1, "<new 1>", "<new 1>", "<new 2>"])
    );
    let mut changed = doc.clone();
    changed["rows"]["tasks"][0] = json!(first);
    assert_ne!(
        mask(&changed),
        masked,
        "wrong row reference must remain visible"
    );
    assert_eq!(
        mask(&doc),
        masked,
        "independent calls must reset identity state"
    );
    assert_eq!(
        mask(&json!({"answers": [], "rows": {"tasks": []}})),
        json!({"answers": [], "rows": {"tasks": []}})
    );
}

/// The standup age mask holds on any day and keeps a wrong count visible.
#[test]
fn standup_age_masks_only_the_exact_count() {
    let day = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
    for (today, days) in [(day(2026, 12, 2), 2467), (day(2026, 12, 3), 2468)] {
        let masked = "\"was due <days since 2020-03-01> days ago\"";
        let exact = format!("\"was due {days} days ago\"");
        assert_eq!(mask_standup_age(&exact, today), masked);
        for wrong in [days - 1, days + 1] {
            let text = format!("\"was due {wrong} days ago\"");
            assert_eq!(mask_standup_age(&text, today), text);
        }
        // The stable relative case (task 13, seeded relative to now) is untouched.
        assert_eq!(
            mask_standup_age("was due 3 days ago", today),
            "was due 3 days ago"
        );
    }
}

/// Calendar boundaries must count UTC days, including leap day and year end.
#[test]
fn standup_age_counts_calendar_boundaries() {
    let day = |y, m, d| chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap();
    for (today, days) in [
        (day(2020, 3, 2), 1),
        (day(2020, 12, 31), 305),
        (day(2021, 1, 1), 306),
        (day(2024, 2, 28), 1459),
        (day(2024, 2, 29), 1460),
        (day(2024, 3, 1), 1461),
    ] {
        let exact = format!("was due {days} days ago");
        let masked = "was due <days since 2020-03-01> days ago";
        assert_eq!(mask_standup_age(&exact, today), masked);
        assert_eq!(mask_standup_age(masked, today), masked);
        for wrong in [days - 1, days + 1] {
            let text = format!("was due {wrong} days ago");
            assert_eq!(mask_standup_age(&text, today), text);
        }
        for text in ["", "was due garbage days ago", "is due tomorrow"] {
            assert_eq!(mask_standup_age(text, today), text);
        }
    }
}

#[test]
fn fixture_is_not_degenerate() {
    let text = recorded().to_string();
    for needle in [
        "task.unblocked",
        "task.children_completed",
        "\"next\":",
        "is not due until 2099-06-01T09:00:00.000Z",
        "Task is checked out by pm@",
        "Task is checked out by other@s",
        "Task is blocked: blocked by \\\"Buy oat milk\\\"",
        "Task is archived",
        "pipeline:p1/n1",
        "\"released\":true",
        "Parent task not found",
        "Blocking task not found: not-a-uuid",
        "A personal task can be assigned only to its owner",
        "Note not found",
        "Invalid remindAt \\\"garbage\\\"",
        "remindAt must be an ISO 8601 date-time",
        "Invalid repeat \\\"hourly\\\"",
        "A task cannot be its own parent",
        "That parent would make the task its own ancestor",
        "is blocked by \\\"missing\\\"",
        "No items with a title were provided.",
        "Comment body is required",
        "\\\"protectionLevel\\\": 3",
        "\"anchorDay\":31",
        "\"linkedNotes\":[{",
        "\"line\":true",
        "\"archived\":true",
        "\"earlierMyDay\":[{",
        "\"doneToday\":[{",
        "\"bucket\":\"overdue\"",
        "\"bucket\":\"inbound\"",
        "\"waiting\":\"1 sub-task open\"",
        "2030-05-01T23:59:59.999Z",
        "2030-04-30T00:00:00.000Z",
        "<today>",
        "<new 1>",
        "<now>",
        "<day-3>T09:00:00.000Z",
        "<day+0>T23:59:59.999Z",
        "<day+0>T09:00:00.000Z", // Daily standup's next occurrence: today 09:00
        "was due <days since 2020-03-01> days ago",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}

/// Paths deliberately not ported answer so instead of acting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unported_paths_refuse_before_acting() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let group: Arc<dyn ToolGroup> = Arc::new(Tasks::new(db));
    // D14: a personal todos_from_note is Rust's even with an embedding
    // model; the gone database is a plain query failure, not a hand-over.
    let from_note = op("todos_from_note", json!({ "noteId": N1 }));
    let answer = run_one(Arc::clone(&group), &from_note, context(&from_note["ctx"])).await;
    assert_eq!(answer, json!({ "error": "Task query failed." }));
    let list = op("list_tasks", json!({}));
    let mut ctx = context(&list["ctx"]);
    ctx.in_space = true;
    let group2 = Arc::clone(&group);
    let args = list["args"].as_object().cloned().unwrap();
    let refused =
        tokio::task::spawn_blocking(move || call(group2.as_ref(), "list_tasks", &args, &ctx))
            .await
            .unwrap();
    // D14: no hand-over; a group built without the front's state cannot
    // resolve the space and fails the call (nothing written).
    assert_eq!(
        refused,
        Err(ToolError::Failed(
            "The tasks tool was built without the app state, so it cannot act in a shared space"
                .into()
        ))
    );
    let nobody = op_as(json!({ "userId": "" }), "list_tasks", json!({}));
    assert_eq!(
        run_one(group, &nobody, context(&nobody["ctx"])).await,
        json!({ "error": "Agent context has no userId: a tool reading user data needs the user it works for" })
    );
}

/// Known issue #10: a database error never shows the query.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn database_failures_never_expose_queries() {
    let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
    db.close().await;
    let calls = vec![
        op("list_tasks", json!({})),
        op("create_task", json!({ "title": "private-title" })),
        op("update_task", json!({ "id": t(1), "title": "private" })),
        op("complete_task", json!({ "id": t(1) })),
        op("checkout_task", json!({ "id": t(1) })),
        op("add_task_comment", json!({ "id": t(1), "body": "private" })),
    ];
    let answers = rust(&db, &calls).await;
    assert_eq!(answers[0], json!({ "error": "Task query failed." }));
    assert_eq!(
        answers[1],
        json!({ "result": { "error": "Task query failed." } })
    );
    for a in &answers[2..] {
        assert_eq!(a, &json!({ "error": "Task query failed." }));
    }
}

/// `dueToday` ends today in the user's zone (Node: the server's zone): a
/// task due late in the user's day is listed whatever the server's date.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn due_today_is_the_users_day() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{\"timezone\": \"Pacific/Kiritimati\"}}');
         INSERT INTO tasks (id, user_id, title, due_at) VALUES
           ('{}', '{U1}', 'Late in my day',
            (date_trunc('day', now() AT TIME ZONE 'Pacific/Kiritimati') + interval '23 hours') AT TIME ZONE 'Pacific/Kiritimati'),
           ('{}', '{U1}', 'My tomorrow',
            (date_trunc('day', now() AT TIME ZONE 'Pacific/Kiritimati') + interval '25 hours') AT TIME ZONE 'Pacific/Kiritimati');",
        t(1),
        t(2)
    )))
    .execute(&db)
    .await
    .unwrap();
    let answer = rust(&db, &[op("list_tasks", json!({ "dueToday": true }))]).await;
    let titles: Vec<&str> = answer[0]["result"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert_eq!(titles, ["Late in my day"]);
}

/// Counts the statements sqlx runs on the current thread.
struct Statements(std::sync::atomic::AtomicUsize);

impl tracing::Subscriber for Statements {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        if e.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// `view: "next"` checks whether each repeating row's occurrence started in
/// one query, not one per row before the limit applies (review finding):
/// 150 future occurrences cost no more statements than none.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn next_view_checks_occurrences_in_one_query() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username) VALUES ('{U1}', 'u1');
         INSERT INTO tasks (id, user_id, title, repeat, due_at)
           SELECT gen_random_uuid(), '{U1}', 'Future ' || n,
                  '{{\"unit\": \"week\", \"interval\": 1, \"tz\": \"UTC\"}}', now() + interval '3 days'
             FROM generate_series(1, 150) n;
         INSERT INTO tasks (id, user_id, title, repeat, due_at) VALUES
           ('{}', '{U1}', 'Started', '{{\"unit\": \"day\", \"interval\": 1, \"tz\": \"UTC\"}}', now() - interval '1 day');",
        t(1)
    )))
    .execute(&db)
    .await
    .unwrap();
    let group: Arc<dyn ToolGroup> = Arc::new(Tasks::new(db.clone()));
    let ctx = context(&json!({ "userId": U1 }));
    let (answer, statements) = tokio::task::spawn_blocking(move || {
        let counter = Arc::new(Statements(std::sync::atomic::AtomicUsize::new(0)));
        let args = json!({ "view": "next", "limit": 5 });
        let answer = tracing::subscriber::with_default(Arc::clone(&counter), || {
            call(
                group.as_ref(),
                "list_tasks",
                args.as_object().unwrap(),
                &ctx,
            )
        });
        (
            answer.unwrap(),
            counter.0.load(std::sync::atomic::Ordering::Relaxed),
        )
    })
    .await
    .unwrap();
    let titles: Vec<&str> = answer["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["title"].as_str())
        .collect();
    assert_eq!(titles, ["Started"]);
    assert!(statements > 0, "the counter sees sqlx statements");
    assert!(statements < 20, "{statements} statements for one next view");
}

/// `syncNoteLines`: completing a to-do made from a note line ticks that line
/// in the owner's note, reopening unticks it; attachments are left alone.
/// With an embedding model the save's re-index is Node's: the tick is owed
/// (`pending_checked`, Node's fallback, made when the note is next opened).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_line_todo_ticks_its_line() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO notes (id, user_id, slug, title, body, body_sha256) VALUES
           ('{N1}', '{U1}', 'n', 'N', '- [ ] From a line ^todo-abc123', 'x'),
           ('{N3}', '{U1}', 'm', 'M', '- [ ] attached', 'y');
         INSERT INTO tasks (id, user_id, title) VALUES ('{}', '{U1}', 'From a line');
         INSERT INTO task_note_links (task_id, note_id, anchor, created_by) VALUES
           ('{}', '{N1}', 'abc123', '{U1}'), ('{}', '{N3}', NULL, '{U1}');",
        t(1),
        t(1),
        t(1)
    )))
    .execute(&db)
    .await
    .unwrap();
    let state = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT n.body || ' ' || coalesce(l.pending_checked::text, '-')
               FROM task_note_links l JOIN notes n ON n.id = l.note_id ORDER BY l.note_id",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let done = rust(&db, &[op("complete_task", json!({ "id": t(1) }))]).await;
    assert_eq!(done[0]["result"]["completed"], json!(true), "{done:?}");
    assert_eq!(
        state().await,
        ["- [x] From a line ^todo-abc123 -", "- [ ] attached -"]
    );
    rust(
        &db,
        &[op("update_task", json!({ "id": t(1), "status": "open" }))],
    )
    .await;
    assert_eq!(
        state().await,
        ["- [ ] From a line ^todo-abc123 -", "- [ ] attached -"]
    );
    sqlx::raw_sql(
        "INSERT INTO model_config (name, provider, model_id, topic_roles) VALUES ('e', 'openai', 'qa', '{\"embedding\":\"primary\"}')",
    )
    .execute(&db)
    .await
    .unwrap();
    // With an embedding model the line follows at once, as in Node: the
    // save's re-index is native since the C5 transfer (29c7ff8e).
    rust(&db, &[op("complete_task", json!({ "id": t(1) }))]).await;
    assert_eq!(
        state().await,
        ["- [x] From a line ^todo-abc123 -", "- [ ] attached -"]
    );
}

/// Compare persisted note bodies as well as tool replies. A response-only
/// comparison would miss a dropped tick, a changed fenced example or a
/// pending tick that was never cleared. Both sides use isolated databases.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn note_line_close_and_reopen_match_node_at_markdown_boundaries() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let state_sql = "SELECT jsonb_build_object(
        'body', body, 'sha', body_sha256, 'tags', tags,
        'validSha', body_sha256 = encode(sha256(body::bytea), 'hex'),
        'pending', (SELECT pending_checked FROM task_note_links
                    WHERE task_id = $1::uuid AND note_id = notes.id))::text
        FROM notes WHERE id = $2::uuid";
    for (body, closed) in [
        (
            "# Grüße 🐙\n> 2) [ ] café ^todo-abc123\n- [ ] copy ^todo-abc123\n- [ ] stray ^todo-zzz999\n```\n- [ ] sample ^todo-abc123\n```",
            "# Grüße 🐙\n> 2) [x] café ^todo-abc123\n- [ ] copy\n- [ ] stray\n```\n- [ ] sample ^todo-abc123\n```",
        ),
        ("- [ ] missing ^todo-def456", "- [ ] missing ^todo-def456"),
        (
            "~~~\n- [ ] example ^todo-abc123\n~~~",
            "~~~\n- [ ] example ^todo-abc123\n~~~",
        ),
        (
            "- [ ] CRLF ^todo-abc123\r\nplain",
            "- [ ] CRLF ^todo-abc123\r\nplain",
        ),
    ] {
        for db in [&node_db, &rust_db] {
            sqlx::query("UPDATE notes SET body = $1, body_sha256 = encode(sha256($1::bytea), 'hex'), tags = '{keep}' WHERE id = $2::uuid")
                .bind(body).bind(N1).execute(db).await.unwrap();
            sqlx::query(
                "UPDATE tasks SET status = 'open', completed_at = NULL WHERE id = $1::uuid",
            )
            .bind(t(2))
            .execute(db)
            .await
            .unwrap();
            sqlx::query("UPDATE task_note_links SET pending_checked = false WHERE task_id = $1::uuid AND note_id = $2::uuid")
                .bind(t(2)).bind(N1).execute(db).await.unwrap();
        }
        for (status, expected) in [("done", closed), ("open", body), ("in_progress", body)] {
            let call = op("update_task", json!({ "id": t(2), "status": status }));
            let want = node(&node_url, std::slice::from_ref(&call));
            let got = rust(&rust_db, std::slice::from_ref(&call)).await;
            assert_eq!(mask(&json!(got)), mask(&json!(want)), "{status}: {body}");
            let mut states = Vec::new();
            for db in [&node_db, &rust_db] {
                let raw = sqlx::query_scalar::<_, String>(state_sql)
                    .bind(t(2))
                    .bind(N1)
                    .fetch_one(db)
                    .await
                    .unwrap();
                states.push(serde_json::from_str::<Value>(&raw).unwrap());
            }
            assert_eq!(states[1], states[0], "{status}: {body}");
            // After a real save duplicate and stray markers stay removed.
            let expected = if status == "done" || body == closed {
                expected.to_owned()
            } else {
                closed.replacen("[x]", "[ ]", 1)
            };
            assert_eq!(states[1]["body"], expected, "{status}: {body}");
            assert_eq!(states[1]["validSha"], true);
            assert_eq!(states[1]["tags"], json!(["keep"]));
            assert_eq!(states[1]["pending"], Value::Null);
        }
    }
    node_db.close().await;
    rust_db.close().await;
}

/// Every public mutation must scope its lookup before writing or emitting
/// audit/notification rows, including a structurally valid foreign task id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_tasks_are_invisible_to_every_mutation() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(&db)
        .await
        .unwrap();
    let before = rows(&db).await;
    let calls = vec![
        op(
            "update_task",
            json!({ "id": t(20), "title": "stolen", "important": true, "myDay": true }),
        ),
        op("complete_task", json!({ "id": t(20) })),
        op("checkout_task", json!({ "id": t(20) })),
        op("checkout_task", json!({ "id": t(20), "release": true })),
        op(
            "add_task_comment",
            json!({ "id": t(20), "body": "foreign" }),
        ),
    ];
    for (call, answer) in calls.iter().zip(rust(&db, &calls).await) {
        assert_eq!(
            answer,
            json!({ "result": { "error": "Task not found" } }),
            "{call}"
        );
    }
    assert_eq!(
        rows(&db).await,
        before,
        "refused calls changed persistent state"
    );
}

/// The SQL lease guard must choose exactly one holder even when two turns
/// read an unclaimed task together. No sleeps or scheduler-order assumptions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_checkout_has_one_holder_and_guards_writes() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(&db)
        .await
        .unwrap();
    let a = op_as(
        json!({ "userId": U1, "sessionId": "a", "agentId": "run-a" }),
        "checkout_task",
        json!({ "id": t(2) }),
    );
    let b = op_as(
        json!({ "userId": U1, "sessionId": "b", "agentId": "run-b" }),
        "checkout_task",
        json!({ "id": t(2) }),
    );
    let group: Arc<dyn ToolGroup> = Arc::new(Tasks::new(db.clone()));
    let (a_result, b_result) = tokio::join!(
        run_one(Arc::clone(&group), &a, context(&a["ctx"])),
        run_one(group, &b, context(&b["ctx"]))
    );
    let won = |r: &Value| r["result"]["checkedOut"] == json!(true);
    assert_ne!(won(&a_result), won(&b_result), "{a_result}; {b_result}");
    let (winner, loser, denied) = if won(&a_result) {
        (&a, &b, &b_result)
    } else {
        (&b, &a, &a_result)
    };
    let holder = format!("general@{}", winner["ctx"]["sessionId"].as_str().unwrap());
    assert_eq!(denied["result"]["holder"], holder);
    let before = rows(&db).await;
    for (tool, args) in [
        ("update_task", json!({ "id": t(2), "title": "stolen" })),
        ("complete_task", json!({ "id": t(2) })),
        ("checkout_task", json!({ "id": t(2), "release": true })),
    ] {
        let denied = rust(&db, &[op_as(loser["ctx"].clone(), tool, args)]).await;
        assert_eq!(denied[0]["result"]["holder"], holder, "{denied:?}");
    }
    assert_eq!(rows(&db).await, before);
    let renewed = rust(&db, std::slice::from_ref(winner)).await;
    assert_eq!(renewed[0]["result"]["checkedOut"], true);
    let released = rust(
        &db,
        &[op_as(
            winner["ctx"].clone(),
            "checkout_task",
            json!({ "id": t(2), "release": true }),
        )],
    )
    .await;
    assert_eq!(released[0]["result"]["released"], true);
    let taken = rust(&db, std::slice::from_ref(loser)).await;
    assert_eq!(taken[0]["result"]["checkedOut"], true);
    let stored: (String, String, String) = sqlx::query_as(
        "SELECT checked_out_by, checkout_run_id, status FROM tasks WHERE id = $1::uuid",
    )
    .bind(t(2))
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            format!("general@{}", loser["ctx"]["sessionId"].as_str().unwrap()),
            loser["ctx"]["agentId"].as_str().unwrap().to_owned(),
            "in_progress".to_owned()
        )
    );
}

/// Reopening a repeating task may retract only an untouched successor.
/// A comment is durable work even when successor itself was never edited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopening_preserves_a_commented_successor() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(&db)
        .await
        .unwrap();
    let done = rust(&db, &[op("complete_task", json!({ "id": t(11) }))]).await;
    let next = done[0]["result"]["next"]["id"].as_str().unwrap();
    let commented = rust(
        &db,
        &[op(
            "add_task_comment",
            json!({ "id": next, "body": "Keep this work" }),
        )],
    )
    .await;
    assert_eq!(commented[0]["result"]["commented"], true);
    let reopened = rust(
        &db,
        &[op("update_task", json!({ "id": t(11), "status": "open" }))],
    )
    .await;
    assert_eq!(reopened[0]["result"]["updated"], true);
    let linked: Option<String> =
        sqlx::query_scalar("SELECT repeat_next_id::text FROM tasks WHERE id = $1::uuid")
            .bind(t(11))
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(linked.as_deref(), Some(next));
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_comments WHERE task_id = $1::uuid AND body = 'Keep this work'",
    )
    .bind(next)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(count, 1);
}

/// Invalid ids are absence, not database cast failures; the comment
/// length cap includes its exact boundary and applies before persistence.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_ids_and_comment_length_boundaries() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(&db)
        .await
        .unwrap();
    for id in ["", "not-a-uuid", ABSENT] {
        for tool in [
            "update_task",
            "complete_task",
            "checkout_task",
            "add_task_comment",
        ] {
            let answer = rust(
                &db,
                &[op(tool, json!({ "id": id, "body": "x", "title": "x" }))],
            )
            .await;
            assert_eq!(
                answer[0],
                json!({ "result": { "error": "Task not found" } }),
                "{tool}({id}): {answer:?}"
            );
        }
    }
    for length in [1, 9_999, 10_000, 10_001] {
        let body = "x".repeat(length);
        let answer = rust(
            &db,
            &[op("add_task_comment", json!({ "id": t(2), "body": body }))],
        )
        .await;
        assert_eq!(answer[0]["result"]["commented"], true);
        assert_eq!(
            answer[0]["result"]["comment"]["body"]
                .as_str()
                .unwrap()
                .len(),
            length.min(10_000)
        );
    }
    let lengths: Vec<i32> =
        sqlx::query_scalar("SELECT length(body) FROM task_comments ORDER BY length(body)")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(lengths, [1, 9_999, 10_000, 10_000]);
}

/// Lease age is set in SQL well away from its boundary, so this test never
/// sleeps and cannot pass or fail according to scheduling speed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkout_takes_over_only_an_expired_lease() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(&db)
        .await
        .unwrap();
    for (age, allowed) in [("1 minute", false), ("31 minutes", true)] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE tasks SET checked_out_by = 'other@turn', checked_out_at = now() - interval '{age}',
             checkout_run_id = 'old-run', status = 'in_progress' WHERE id = $1::uuid"
        ))).bind(t(2)).execute(&db).await.unwrap();
        let answer = rust(&db, &[op("checkout_task", json!({ "id": t(2) }))]).await;
        if allowed {
            assert_eq!(answer[0]["result"]["checkedOut"], true, "{answer:?}");
        } else {
            assert_eq!(answer[0]["result"]["holder"], "other@turn", "{answer:?}");
        }
    }
}

/// Small repeatable benchmark of the critical write flow. Timing is
/// diagnostic only: a machine-load-dependent deadline is not correctness.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn benchmark_create_checkout_complete() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::query("INSERT INTO users (id, username, preferences) VALUES ($1::uuid, 'bench', '{}')")
        .bind(U1)
        .execute(&db)
        .await
        .unwrap();
    let start = std::time::Instant::now();
    for i in 0..20 {
        let created = rust(
            &db,
            &[op(
                "create_task",
                json!({ "title": format!("Benchmark {i}") }),
            )],
        )
        .await;
        let id = created[0]["result"]["task"]["id"].as_str().unwrap();
        let answers = rust(
            &db,
            &[
                op("checkout_task", json!({ "id": id })),
                op("complete_task", json!({ "id": id })),
            ],
        )
        .await;
        assert_eq!(answers[0]["result"]["checkedOut"], true);
        assert_eq!(answers[1]["result"]["completed"], true);
    }
    eprintln!("20 create/checkout/complete flows: {:?}", start.elapsed());
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tasks WHERE status = 'done' AND checked_out_by IS NULL",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(count, 20);
}

/// The note body `todos_from_note` runs on: unticked lines, a line already a
/// to-do (`abc123`, seeded), a ticked line, a marker without a link here, a
/// fenced example, emphasis and a wikilink, an empty task line, a plain item.
const FROM_NOTE_BODY: &str = "# Shop\n- [ ] eggs\n- [ ] milk ^todo-abc123\n- [x] bread\n- [ ] stray ^todo-zzz999\n```\n- [ ] fenced\n```\n- [ ] **cheese** [[Deli|deli]]\n- [ ]   \n* plain\n- [ ] eggs";

/// The note, its links and the task rows, with each new anchor numbered by
/// its first appearance in the note (`<anchor N>`): anchors are random.
async fn note_state(db: &PgPool) -> Value {
    let (body, valid): (String, bool) = sqlx::query_as(
        "SELECT body, body_sha256 = encode(sha256(body::bytea), 'hex') FROM notes WHERE id = $1::uuid",
    )
    .bind(N1)
    .fetch_one(db)
    .await
    .unwrap();
    let mut rows = rows(db).await;
    rows["note"] = json!([body, valid]);
    let mut text = rows.to_string();
    let mut n = 0;
    let mut at = 0;
    while let Some(i) = body[at..].find("^todo-") {
        let start = at + i + "^todo-".len();
        let len = body[start..]
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(body.len() - start);
        let anchor = &body[start..start + len];
        if !["abc123", "zzz999"].contains(&anchor) && !anchor.starts_with('<') {
            n += 1;
            text = text.replace(anchor, &format!("<anchor {n}>"));
        }
        at = start + len;
    }
    serde_json::from_str(&text).unwrap()
}

/// `makeTodosFromNote` through the tool: answers, the note's body and
/// sha, links (anchors) and task rows equal Node's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn todos_from_note_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    for db in [&node_db, &rust_db] {
        sqlx::query("UPDATE notes SET body = $1, body_sha256 = encode(sha256($1::bytea), 'hex'), tags = '{keep}' WHERE id = $2::uuid")
            .bind(FROM_NOTE_BODY)
            .bind(N1)
            .execute(db)
            .await
            .unwrap();
    }
    let session = json!({ "userId": U1, "sessionId": S1 });
    let ops = vec![
        op_as(session, "todos_from_note", json!({ "noteId": N1 })),
        // A ticked line becomes a done to-do; linked lines, plain items and
        // bad numbers make nothing.
        op(
            "todos_from_note",
            json!({ "noteId": N1, "lines": [3, 2, 10, -1, "x", 1.7, null] }),
        ),
        op("todos_from_note", json!({ "noteId": N1 })),
        op("todos_from_note", json!({ "noteId": N1, "lines": [] })),
        op("todos_from_note", json!({ "noteId": ABSENT })),
        op("todos_from_note", json!({ "noteId": N3 })),
        op("todos_from_note", json!({})),
        op("list_tasks", json!({ "status": "all" })),
    ];
    let node_answers = node(&node_url, &ops);
    let want = snapshot(node_answers, note_state(&node_db).await);
    let rust_answers = rust(&rust_db, &ops).await;
    let got = snapshot(rust_answers, note_state(&rust_db).await);
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(got["answers"][i], want["answers"][i], "op {i}: {op}");
    }
    for table in want["rows"].as_object().unwrap().keys() {
        assert_eq!(
            got["rows"][table], want["rows"][table],
            "the {table} rows differ"
        );
    }
    // The run is not degenerate: lines were made and marked.
    assert_eq!(want["answers"][0]["result"]["created"], json!(4), "{want}");
    assert_eq!(want["answers"][1]["result"]["created"], json!(1), "{want}");
    let body = want["rows"]["note"][0].as_str().unwrap();
    assert!(body.contains("- [ ] eggs ^todo-<anchor 1>"), "{body}");
    assert!(body.ends_with("- [ ] eggs ^todo-<anchor 5>"), "{body}");
    assert!(body.contains("- [x] bread ^todo-<anchor"), "{body}");
    node_db.close().await;
    rust_db.close().await;
}

/// A line made a to-do here and then completed ticks its line in the note
/// (no owed tick left), as a line linked by hand does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_made_here_ticks_when_completed() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, preferences) VALUES ('{U1}', 'u1', '{{}}');
         INSERT INTO notes (id, user_id, slug, title, body, body_sha256) VALUES
           ('{N1}', '{U1}', 'n', 'N', '- [ ] call mum', 'x');"
    )))
    .execute(&db)
    .await
    .unwrap();
    let made = rust(&db, &[op("todos_from_note", json!({ "noteId": N1 }))]).await;
    assert_eq!(made[0]["result"]["linesMarked"], json!(true), "{made:?}");
    let id = made[0]["result"]["tasks"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done = rust(&db, &[op("complete_task", json!({ "id": id }))]).await;
    assert_eq!(done[0]["result"]["completed"], json!(true), "{done:?}");
    let (body, owed): (String, Option<bool>) = sqlx::query_as(
        "SELECT n.body, l.pending_checked FROM notes n JOIN task_note_links l ON l.note_id = n.id WHERE n.id = $1::uuid",
    )
    .bind(N1)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(body.starts_with("- [x] call mum ^todo-"), "{body}");
    assert_eq!(owed, None);
}

const SPACE: &str = "dddddddd-dddd-4ddd-8ddd-00000000000a";
const SPACE_TASK: &str = "aaaaaaaa-aaaa-4aaa-8aaa-0000000000a1";

/// A space with U1 as owner and U2 as commenter, and one task U2 raised in it.
const SPACE_SEED: &str = "INSERT INTO workspaces (id, slug, name, files_dir, kind)
       VALUES ('dddddddd-dddd-4ddd-8ddd-00000000000a', 'team', 'Team', 'team', 'shared');
     INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
       ('dddddddd-dddd-4ddd-8ddd-00000000000a', '11111111-1111-4111-8111-111111111111', 'owner'),
       ('dddddddd-dddd-4ddd-8ddd-00000000000a', '22222222-2222-4222-8222-222222222222', 'commenter');
     INSERT INTO tasks (id, user_id, workspace_id, title, created_at, updated_at)
       VALUES ('aaaaaaaa-aaaa-4aaa-8aaa-0000000000a1', '22222222-2222-4222-8222-222222222222',
               'dddddddd-dddd-4ddd-8ddd-00000000000a', 'Team chore', '2020-01-01 10:00:00+00', '2020-01-01 10:00:00+00');";

async fn space_test_group(db: &PgPool) -> Arc<dyn ToolGroup> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(seed()))
        .execute(db)
        .await
        .unwrap();
    sqlx::raw_sql(SPACE_SEED).execute(db).await.unwrap();
    let state = AppState::new(None, &"http://127.0.0.1:9".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(db.clone(), Env::default()));
    Arc::new(Tasks::new(db.clone()).with_state(Arc::new(state)))
}

/// A long-lived group must not retain a turn's stale role or active-account
/// flag. Every refused call must leave tasks, comments, audit and notices alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_tool_rechecks_role_membership_and_account_state() {
    let (_pg, _url, db) = common::start_pg().await;
    let group = space_test_group(&db).await;
    // The supplied role claims owner; the database initially says commenter.
    let ctx = space_context(&json!({"userId": U2, "space": {"role": "owner"}}));
    let update = op("update_task", json!({"id": SPACE_TASK, "title": "allowed"}));
    let before = rows(&db).await;
    let denied = run_one(Arc::clone(&group), &update, ctx.clone()).await;
    assert!(
        denied["result"]["error"]
            .as_str()
            .is_some_and(|s| s.contains("commenter")),
        "{denied}"
    );
    assert_eq!(rows(&db).await, before);

    sqlx::query("UPDATE workspace_members SET role = 'editor' WHERE workspace_id = $1::uuid AND user_id = $2::uuid")
        .bind(SPACE).bind(U2).execute(&db).await.unwrap();
    let allowed = run_one(Arc::clone(&group), &update, ctx.clone()).await;
    assert_eq!(allowed["result"]["updated"], true, "{allowed}");
    let title: String = sqlx::query_scalar("SELECT title FROM tasks WHERE id = $1::uuid")
        .bind(SPACE_TASK)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(title, "allowed");
    let saved = rows(&db).await;

    sqlx::query("UPDATE users SET is_active = false WHERE id = $1::uuid")
        .bind(U2)
        .execute(&db)
        .await
        .unwrap();
    let denied = run_one(Arc::clone(&group), &update, ctx.clone()).await;
    assert_eq!(denied, json!({"error": "Space not found"}));
    assert_eq!(rows(&db).await, saved);
    sqlx::query("UPDATE users SET is_active = true WHERE id = $1::uuid")
        .bind(U2)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM workspace_members WHERE workspace_id = $1::uuid AND user_id = $2::uuid",
    )
    .bind(SPACE)
    .bind(U2)
    .execute(&db)
    .await
    .unwrap();
    for action in [
        update,
        op("list_tasks", json!({})),
        op(
            "add_task_comment",
            json!({"id": SPACE_TASK, "body": "refused"}),
        ),
    ] {
        assert_eq!(
            run_one(Arc::clone(&group), &action, ctx.clone()).await,
            json!({"error": "Space not found"})
        );
        assert_eq!(rows(&db).await, saved);
    }
    db.close().await;
}

/// An archive during a turn permits reads but refuses every mutation. Invalid
/// or missing space ids must never fall back to the caller's personal tasks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_tool_archive_and_invalid_context_do_not_write_or_leak_personal_tasks() {
    let (_pg, _url, db) = common::start_pg().await;
    let group = space_test_group(&db).await;
    let ctx = space_context(&json!({"userId": U1, "space": {"role": "owner"}}));
    let started = std::time::Instant::now();
    for _ in 0..10 {
        let answer = run_one(
            Arc::clone(&group),
            &op("list_tasks", json!({})),
            ctx.clone(),
        )
        .await;
        let text = answer.to_string();
        assert!(text.contains("Team chore"), "{answer}");
        assert!(!text.contains("Write report"), "{answer}");
    }
    eprintln!(
        "10 isolated shared-space task reads: {:?} (observational)",
        started.elapsed()
    );
    sqlx::query("UPDATE workspaces SET archived_at = now() WHERE id = $1::uuid")
        .bind(SPACE)
        .execute(&db)
        .await
        .unwrap();
    let before = rows(&db).await;
    for action in [
        op("create_task", json!({"title": "refused"})),
        op("update_task", json!({"id": SPACE_TASK, "title": "refused"})),
        op("complete_task", json!({"id": SPACE_TASK})),
        op("checkout_task", json!({"id": SPACE_TASK})),
        op(
            "add_task_comment",
            json!({"id": SPACE_TASK, "body": "refused"}),
        ),
    ] {
        let answer = run_one(Arc::clone(&group), &action, ctx.clone()).await;
        let error = answer
            .get("error")
            .or_else(|| answer["result"].get("error"));
        assert!(
            error
                .and_then(Value::as_str)
                .is_some_and(|s| s.to_lowercase().contains("archived")),
            "{action}: {answer}"
        );
        assert_eq!(rows(&db).await, before, "{action}");
    }
    let read = run_one(
        Arc::clone(&group),
        &op("list_tasks", json!({})),
        ctx.clone(),
    )
    .await;
    assert!(read.to_string().contains("Team chore"), "{read}");
    for id in ["", "not-a-uuid", ABSENT, S1] {
        let mut invalid = ctx.clone();
        invalid.space.as_mut().unwrap().workspace_id = id.into();
        let answer = run_one(Arc::clone(&group), &op("list_tasks", json!({})), invalid).await;
        assert_eq!(answer, json!({"error": "Space not found"}), "{id}");
    }
    let unresolved = ToolContext {
        user_id: U1.into(),
        in_space: true,
        ..ToolContext::default()
    };
    let answer = run_one(group, &op("list_tasks", json!({})), unresolved).await;
    assert_eq!(answer, json!({"error": "Space not found"}));
    assert_eq!(rows(&db).await, before);
    db.close().await;
}

fn space_ops() -> Vec<Value> {
    let ctx = |user: &str, role: &str| json!({ "userId": user, "workspaceId": SPACE, "space": { "workspaceId": SPACE, "role": role } });
    let (owner, commenter) = (ctx(U1, "owner"), ctx(U2, "commenter"));
    vec![
        op_as(owner.clone(), "list_tasks", json!({})),
        op_as(
            owner.clone(),
            "create_task",
            json!({ "title": "For bob", "assigneeKind": "user", "assigneeRef": U2 }),
        ),
        // The next / today views read the space's rows: another member's
        // task is in them, the caller's personal ones are not.
        op_as(owner.clone(), "list_tasks", json!({ "view": "next" })),
        op_as(
            owner.clone(),
            "list_tasks",
            json!({ "view": "next", "category": "none", "limit": 1 }),
        ),
        op_as(owner.clone(), "list_tasks", json!({ "view": "today" })),
        op_as(commenter.clone(), "list_tasks", json!({ "view": "next" })),
        op_as(
            owner.clone(),
            "create_task",
            json!({ "title": "x", "assigneeKind": "role", "assigneeRef": "pm" }),
        ),
        op_as(
            owner.clone(),
            "create_task",
            json!({ "title": "x", "assigneeKind": "user", "assigneeRef": ABSENT }),
        ),
        op_as(
            owner.clone(),
            "update_task",
            json!({ "id": SPACE_TASK, "priority": 3 }),
        ),
        op_as(
            owner.clone(),
            "add_task_comment",
            json!({ "id": SPACE_TASK, "body": "on it" }),
        ),
        op_as(owner.clone(), "checkout_task", json!({ "id": SPACE_TASK })),
        op_as(owner.clone(), "complete_task", json!({ "id": SPACE_TASK })),
        op_as(owner.clone(), "list_tasks", json!({ "view": "today" })),
        op_as(owner, "list_tasks", json!({ "status": "all" })),
        // A personal turn never reaches the space's tasks.
        op("update_task", json!({ "id": SPACE_TASK, "title": "mine" })),
        op_as(
            commenter.clone(),
            "create_task",
            json!({ "title": "not allowed" }),
        ),
        op_as(
            commenter.clone(),
            "add_task_comment",
            json!({ "id": SPACE_TASK, "body": "noted" }),
        ),
        op_as(
            commenter.clone(),
            "update_task",
            json!({ "id": SPACE_TASK, "title": "no" }),
        ),
        op_as(commenter, "list_tasks", json!({ "status": "all" })),
    ]
}

fn space_context(ctx: &Value) -> ToolContext {
    let mut c = context(ctx);
    if let Some(space) = ctx.get("space") {
        c.in_space = true;
        c.workspace_id = Some(SPACE.into());
        c.space = Some(octipus_tools::environment::SpaceRun {
            workspace_id: SPACE.into(),
            may_write: matches!(space["role"].as_str(), Some("owner" | "editor")),
            ..Default::default()
        });
    }
    c
}

/// A turn in a shared space: the space's `TaskRepo` scope (role rights,
/// member assignees, the assignee's notice) equals Node's, answers and rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn space_turns_match_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    for side in [&node_url, &rust_url] {
        let db = PgPool::connect(side).await.unwrap();
        sqlx::raw_sql(SPACE_SEED).execute(&db).await.unwrap();
        db.close().await;
    }
    let ops = space_ops();
    let node_answers = node(&node_url, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(node_answers, rows(&node_db).await);

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    let state = AppState::new(None, &"http://127.0.0.1:9".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(rust_db.clone(), Env::default()));
    let group: Arc<dyn ToolGroup> =
        Arc::new(Tasks::new(rust_db.clone()).with_state(Arc::new(state)));
    let mut answers = Vec::new();
    for op in &ops {
        answers.push(run_one(Arc::clone(&group), op, space_context(&op["ctx"])).await);
    }
    let rust_got = snapshot(answers, rows(&rust_db).await);
    // The space's next view holds another member's task and no personal one.
    let next = got["answers"][2].to_string();
    assert!(
        next.contains("Team chore") && next.contains("For bob") && !next.contains("error"),
        "{next}"
    );
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], got["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    for table in got["rows"].as_object().unwrap().keys() {
        assert_eq!(
            rust_got["rows"][table], got["rows"][table],
            "the {table} rows differ"
        );
    }
    // The ops above wrote: an assignee notice, a comment each, a completion.
    assert!(
        got["rows"]["notifications"]
            .to_string()
            .contains("task_assigned"),
        "{}",
        got["rows"]["notifications"]
    );
    // D14: nothing is handed to Node. A group without the front's state
    // cannot resolve a space; todos_from_note in a space without the live
    // document hub (no gateway in this state) cannot read the live text.
    // Both fail before anything is written.
    let plain: Arc<dyn ToolGroup> = Arc::new(Tasks::new(rust_db.clone()));
    for (g, tool, why) in [
        (
            &plain,
            "list_tasks",
            "The tasks tool was built without the app state, so it cannot act in a shared space",
        ),
        (
            &group,
            "todos_from_note",
            "todos_from_note in a space needs the live document hub, which this server is not running",
        ),
    ] {
        let op = op_as(
            json!({ "userId": U1, "space": { "role": "owner" } }),
            tool,
            json!({ "noteId": N1 }),
        );
        let ctx = space_context(&op["ctx"]);
        let g = Arc::clone(g);
        let args = op["args"].as_object().cloned().unwrap();
        let name = tool.to_owned();
        let refused = tokio::task::spawn_blocking(move || call(g.as_ref(), &name, &args, &ctx))
            .await
            .unwrap();
        assert_eq!(refused, Err(ToolError::Failed(why.into())), "{tool}");
    }
}
