//! Plan and task-state tool parity: the same calls run through Node's
//! handlers (tests/plan-peer.ts, src/tools/plan, src/tools/task-state) and
//! through [`octipus_tools::Plan`] / [`octipus_tools::TaskState`], each
//! against its own copy of one migrated and seeded database. Answers, the
//! handlers' schemas and the resulting `plan_items`, `pipelines.metadata`
//! and `sessions.metadata` (the projected visible work plan) must be equal,
//! with fresh times masked and new ids numbered by first appearance across
//! answers and rows together.
//! `fixtures/plan.json` is Node's result, recorded with
//! `RECORD_PLAN_FIXTURE=1`, so the check outlives src/.
//!
//! Deliberate fixes (known issue #10, no SQL text in errors) are checked by
//! `rust_fixes_node_defects`; the live test also asserts Node still leaks.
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

use octipus_tools::{Plan, TaskState, ToolContext, ToolGroup, call};
use serde_json::{Value, json};
use sqlx::PgPool;

const U1: &str = "11111111-1111-4111-8111-111111111111";
const U2: &str = "22222222-2222-4222-8222-222222222222";
// Sessions: S1 plain (PA's plan, taken over by the newer PD), S2 plan mode, S3 coordinator plan linked to PC,
// S4 task-state room, S5 plan handed over from a finished pipeline.
const S1: &str = "55555555-5555-4555-8555-555555555551";
const S2: &str = "55555555-5555-4555-8555-555555555552";
const S3: &str = "55555555-5555-4555-8555-555555555553";
const S4: &str = "55555555-5555-4555-8555-555555555554";
const S5: &str = "55555555-5555-4555-8555-555555555555";
const PA: &str = "66666666-6666-4666-8666-66666666666a";
const PB: &str = "66666666-6666-4666-8666-66666666666b";
const PC: &str = "66666666-6666-4666-8666-66666666666c";
const PD: &str = "66666666-6666-4666-8666-66666666666d";
const PG: &str = "66666666-6666-4666-8666-666666666660";
const PH: &str = "66666666-6666-4666-8666-666666666661";
const A1: &str = "77777777-7777-4777-8777-7777777777a1";
const A2: &str = "77777777-7777-4777-8777-7777777777a2";
const A3: &str = "77777777-7777-4777-8777-7777777777a3";
const A4: &str = "77777777-7777-4777-8777-7777777777a4";
const C1: &str = "77777777-7777-4777-8777-7777777777c1";
const G5: &str = "77777777-7777-4777-8777-777777000005";
const H1: &str = "77777777-7777-4777-8777-7777777777b1";
const T1: &str = "88888888-8888-4888-8888-888888888881";
const T3: &str = "88888888-8888-4888-8888-888888888883";
const T5: &str = "88888888-8888-4888-8888-888888888885";
const ABSENT: &str = "77777777-7777-4777-8777-777777777799";

const SEED: &str = r#"
INSERT INTO users (id, username, preferences) VALUES
  ('11111111-1111-4111-8111-111111111111', 'u1', '{}'),
  ('22222222-2222-4222-8222-222222222222', 'u2', '{}');
INSERT INTO sessions (id, user_id, channel_type, channel_id, context, metadata, created_at, updated_at) VALUES
  ('55555555-5555-4555-8555-555555555551', '11111111-1111-4111-8111-111111111111', 'webchat', 'c1', '{}', '{}', '2020-01-01', '2020-01-01'),
  ('55555555-5555-4555-8555-555555555552', '11111111-1111-4111-8111-111111111111', 'webchat', 'c2', '{"planMode": true}', NULL, '2020-01-01', '2020-01-01'),
  ('55555555-5555-4555-8555-555555555553', '11111111-1111-4111-8111-111111111111', 'webchat', 'c3', '{}',
   '{"keep": 1, "workPlan": {"revision": 4, "previous": [], "current": {"id": "wp-1", "revision": 4, "kind": "proposal",
     "title": "Coordinator plan", "goal": "Ship it", "details": "old", "updatedAt": "2020-01-01T00:00:00.000Z",
     "steps": [{"id": "s1", "title": "Step one", "status": "done", "evidence": "ok", "extra": 1}],
     "feedback": [{"id": "f1", "text": "please", "createdAt": "2020-01-01T00:00:00.000Z", "status": "pending"}],
     "history": [{"revision": 4, "summary": "made", "at": "2020-01-01T00:00:00.000Z"}]}}}', '2020-01-01', '2020-01-01'),
  ('55555555-5555-4555-8555-555555555554', '11111111-1111-4111-8111-111111111111', 'webchat', 'c4', '{}', '{}', '2020-01-01', '2020-01-01'),
  ('55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111', 'webchat', 'c5', '{}',
   '{"workPlan": {"revision": 2, "previous": [], "current": {"id": "66666666-6666-4666-8666-66666666666f", "revision": 2,
     "sourcePipelineId": "66666666-6666-4666-8666-66666666666f", "title": "Old run", "goal": "g", "updatedAt": "2020-01-01T00:00:00.000Z",
     "steps": [{"id": "x", "title": "Item 5", "status": "pending", "evidence": ""}], "feedback": [], "history": []}}}', '2020-01-01', '2020-01-01');
INSERT INTO pipelines (id, root_agent_id, session_id, user_id, title, type, description, status, summary, metadata, created_at, updated_at) VALUES
  ('66666666-6666-4666-8666-66666666666a', 'r', '55555555-5555-4555-8555-555555555551', '11111111-1111-4111-8111-111111111111',
   'Port the tools', 'development', E'First line of goal\nsecond', 'failed', 'It broke', '{}', '2020-01-01 10:00:00.5+00', '2020-01-01'),
  ('66666666-6666-4666-8666-66666666666b', 'r', '55555555-5555-4555-8555-555555555552', '11111111-1111-4111-8111-111111111111',
   'Plan mode', 'development', NULL, 'running', NULL, '{}', '2020-01-01', '2020-01-01'),
  ('66666666-6666-4666-8666-66666666666c', 'r', '55555555-5555-4555-8555-555555555553', '11111111-1111-4111-8111-111111111111',
   'Linked', 'development', NULL, 'running', NULL, '{"workPlanId": "wp-1"}', '2020-01-01', '2020-01-01'),
  ('66666666-6666-4666-8666-66666666666d', 'r', '55555555-5555-4555-8555-555555555551', '11111111-1111-4111-8111-111111111111',
   'Intruder', 'development', NULL, 'running', NULL, '{}', '2020-01-02', '2020-01-02'),
  ('66666666-6666-4666-8666-66666666666f', 'r', '55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111',
   'Old run', 'development', NULL, 'completed', NULL, '{}', '2020-01-01 10:00:00.0004+00', '2020-01-01'),
  ('66666666-6666-4666-8666-666666666660', 'r', '55555555-5555-4555-8555-555555555555', '11111111-1111-4111-8111-111111111111',
   'New run', 'development', '', 'running', NULL, '{}', '2020-01-01 10:00:00.0012+00', '2020-01-01'),
  ('66666666-6666-4666-8666-666666666661', 'r', '55555555-5555-4555-8555-555555555551', '11111111-1111-4111-8111-111111111111',
   'Env', 'development', NULL, 'running', NULL,
   '{"environmentBlock": {"itemId": "77777777-7777-4777-8777-7777777777b1", "nodeKey": "n"}, "pendingItemEdits": [{"skip": ["77777777-7777-4777-8777-7777777777b2"], "evidence": "user asked"}]}',
   '2020-01-01', '2020-01-01');
INSERT INTO plan_items (id, pipeline_id, ordinal, title, detail, acceptance, status, result, created_at, updated_at) VALUES
  ('77777777-7777-4777-8777-7777777777a1', '66666666-6666-4666-8666-66666666666a', 0, 'Port plan tool', 'the plan group', '["equal answers"]', 'done', 'Did it', '2020-01-01', '2020-01-01'),
  ('77777777-7777-4777-8777-7777777777a2', '66666666-6666-4666-8666-66666666666a', 1, 'Port task state', NULL, '[]', 'running', NULL, '2020-01-01', '2020-01-01'),
  ('77777777-7777-4777-8777-7777777777a3', '66666666-6666-4666-8666-66666666666a', 2, 'Gate', NULL, '"x"', 'failed', NULL, '2020-01-01', '2020-01-01'),
  ('77777777-7777-4777-8777-7777777777a4', '66666666-6666-4666-8666-66666666666a', 3, 'Write   Docs', 'docs', NULL, 'pending', NULL, '2020-01-01', '2020-01-01'),
  ('77777777-7777-4777-8777-7777777777c1', '66666666-6666-4666-8666-66666666666c', 0, 'Step one', NULL, NULL, 'pending', NULL, '2020-01-01', '2020-01-01'),
  ('77777777-7777-4777-8777-7777777777b1', '66666666-6666-4666-8666-666666666661', 0, 'Blocked env', NULL, NULL, 'running', NULL, '2020-01-01', '2020-01-01'),
  ('77777777-7777-4777-8777-7777777777b2', '66666666-6666-4666-8666-666666666661', 1, 'Queued skip', NULL, NULL, 'pending', 'partial', '2020-01-01', '2020-01-01');
INSERT INTO plan_items (id, pipeline_id, ordinal, title, status, created_at, updated_at)
  SELECT ('77777777-7777-4777-8777-7777770000' || lpad(n::text, 2, '0'))::uuid, '66666666-6666-4666-8666-666666666660', n,
         'Item ' || n, (CASE WHEN n % 7 = 0 THEN 'done' WHEN n = 21 THEN 'skipped' ELSE 'pending' END)::plan_item_status,
         '2020-01-01', '2020-01-01'
  FROM generate_series(0, 21) n;
INSERT INTO task_state (id, session_id, user_id, owner_agent, task_kind, status, inputs, outputs, error, created_at, updated_at) VALUES
  ('88888888-8888-4888-8888-888888888881', '55555555-5555-4555-8555-555555555554', '11111111-1111-4111-8111-111111111111',
   'coding', 'agent_output', 'done', '{"task": "x"}', '{"text": "short"}', NULL, '2020-01-01 10:00:01.123456+00', '2020-01-01 10:00:02.999999+00'),
  ('88888888-8888-4888-8888-888888888882', '55555555-5555-4555-8555-555555555554', '22222222-2222-4222-8222-222222222222',
   'research', 'agent_output', 'done', '{}', '{"b": [1, 2.50], "2": null, "1": "one", "a": {"z": 1, "y": 2}}', NULL, '2020-01-01 10:00:02+00', '2020-01-01 10:00:02+00'),
  ('88888888-8888-4888-8888-888888888883', '55555555-5555-4555-8555-555555555554', '22222222-2222-4222-8222-222222222222',
   'coding', 'review', 'failed', '{}', '{}', 'boom', '2020-01-01 10:00:03+00', '2020-01-01 10:00:03+00'),
  ('88888888-8888-4888-8888-888888888884', '55555555-5555-4555-8555-555555555554', '11111111-1111-4111-8111-111111111111',
   'coding', 'finding', 'in_progress', '{}', '{"text": 5}', NULL, '2020-01-01 10:00:04+00', '2020-01-01 10:00:04+00'),
  ('88888888-8888-4888-8888-888888888885', '55555555-5555-4555-8555-555555555551', '11111111-1111-4111-8111-111111111111',
   'coding', 'agent_output', 'done', '{}', '{}', NULL, '2020-01-01 10:00:05+00', '2020-01-01 10:00:05+00');
INSERT INTO task_state (session_id, user_id, owner_agent, task_kind, status, outputs, created_at, updated_at) VALUES
  ('55555555-5555-4555-8555-555555555554', '11111111-1111-4111-8111-111111111111', 'writer', 'agent_output', 'done',
   jsonb_build_object('text', repeat('é😀', 130)), '2020-01-01 10:00:06+00', '2020-01-01 10:00:06+00');
"#;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plan.json")
}

fn plan(pipeline: Option<&str>, tool: &str, args: Value) -> Value {
    let mut ctx = json!({ "userId": U1, "sessionId": S1, "nodeKey": "planner" });
    if let Some(p) = pipeline {
        ctx["pipelineId"] = json!(p);
    }
    json!({ "group": "plan", "ctx": ctx, "tool": tool, "args": args })
}

fn tasks(user: &str, session: &str, guest: bool, tool: &str, args: Value) -> Value {
    json!({ "group": "task_state", "ctx": { "userId": user, "sessionId": session, "guest": guest },
        "tool": tool, "args": args })
}

fn ops() -> Vec<Value> {
    let list = "list_recent_session_tasks";
    vec![
        plan(None, "list_items", json!({})),
        plan(None, "add_items", json!({ "items": ["x"] })),
        plan(None, "update_item", json!({ "id": A1 })),
        plan(Some(PA), "list_items", json!({})),
        plan(
            Some(PA),
            "add_items",
            json!({ "items": [
                "  New string item ",
                { "title": "write docs", "detail": "dup of an existing title" },
                { "title": "Object item", "detail": 42, "acceptance": [" passes ", "", 7] },
                { "title": "object   ITEM" },
                { "title": "   " },
                { "title": 12, "acceptance": "one criterion" },
                null,
                5,
            ] }),
        ),
        plan(
            Some(PA),
            "add_items",
            json!({ "items": ["Port plan tool", "port  TASK state"] }),
        ),
        plan(
            Some(PA),
            "add_items",
            json!({ "items": [{ "title": "Coordinator", "acceptance": ["Visible plan step g12 is done"] }] }),
        ),
        plan(Some(PA), "add_items", json!({ "items": [] })),
        plan(Some(PA), "add_items", json!({ "items": "not a list" })),
        plan(Some(PA), "add_items", json!({})),
        plan(
            Some(PA),
            "add_items",
            json!({ "beforeItemId": A2, "items": ["Prerequisite one", { "title": "Prerequisite two" }] }),
        ),
        plan(
            Some(PA),
            "add_items",
            json!({ "beforeItemId": ABSENT, "items": ["Never added"] }),
        ),
        plan(
            Some(PA),
            "add_items",
            json!({ "beforeItemId": 5, "items": ["Number before is ignored"] }),
        ),
        plan(Some(PA), "update_item", json!({ "id": C1, "title": "x" })),
        plan(Some(PA), "update_item", json!({ "id": A1, "title": "x" })),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A3, "status": "pending" }),
        ),
        plan(Some(PA), "update_item", json!({ "id": A4 })),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A4, "title": "  ", "status": "done" }),
        ),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A4, "title": "  Docs  ", "status": "done" }),
        ),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A2, "detail": "", "status": "skipped" }),
        ),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A2, "status": "pending" }),
        ),
        plan(Some(PA), "list_items", json!({})),
        plan(Some(PB), "add_items", json!({ "items": ["In plan mode"] })),
        plan(Some(PC), "add_items", json!({ "items": ["Second linked"] })),
        plan(
            Some(PD),
            "add_items",
            json!({ "items": ["Intruding item"] }),
        ),
        plan(
            Some(PG),
            "update_item",
            json!({ "id": G5, "status": "skipped" }),
        ),
        plan(
            Some(PH),
            "update_item",
            json!({ "id": H1, "status": "skipped" }),
        ),
        plan(Some(PH), "list_items", json!({})),
        plan(Some(PA), "nope", json!({})),
        tasks(U1, S4, false, list, json!({})),
        tasks(U1, S4, false, list, json!({ "limit": 2 })),
        tasks(U1, S4, false, list, json!({ "limit": "1" })),
        tasks(U1, S4, false, list, json!({ "limit": 0, "status": "done" })),
        tasks(
            U1,
            S4,
            false,
            list,
            json!({ "limit": 500, "owner_agent": "coding" }),
        ),
        tasks(U1, S4, false, list, json!({ "limit": -4 })),
        tasks(U1, S4, false, list, json!({ "limit": "many" })),
        tasks(U1, S4, false, list, json!({ "status": 5 })),
        tasks(
            U1,
            S4,
            false,
            list,
            json!({ "status": "", "owner_agent": "research" }),
        ),
        tasks(U1, S4, true, list, json!({})),
        tasks(U2, S4, true, list, json!({ "owner_agent": "coding" })),
        tasks(U1, S2, false, list, json!({})),
        tasks(U1, S4, false, "read_task_state", json!({ "id": T1 })),
        tasks(U2, S4, false, "read_task_state", json!({ "id": T1 })),
        tasks(U2, S4, true, "read_task_state", json!({ "id": T1 })),
        tasks(U2, S4, true, "read_task_state", json!({ "id": T3 })),
        tasks(U1, S4, false, "read_task_state", json!({ "id": T5 })),
        tasks(
            U1,
            S4,
            false,
            "read_task_state",
            json!({ "id": "88888888-8888-4888-8888-888888888882" }),
        ),
        tasks(
            U1,
            S4,
            false,
            "read_task_state",
            json!({ "id": "88888888-8888-4888-8888-888888888899" }),
        ),
        tasks(U1, S4, false, "read_task_state", json!({})),
        tasks(U1, S4, false, "nope", json!({})),
        // Parallel lanes (R1, Node 0213): lane fields validated and stored in
        // the plan_items columns; update_item ignores them.
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [
                { "title": "Lane A", "touches": ["./src//a.rs/", "src\\a.rs", "."] },
                { "title": "Lane B", "dependsOn": ["Lane A"], "touches": ["src/b/**"], "parallel": "serial" },
                { "title": "Lane C", "dependsOn": [], "touches": null, "parallel": null },
            ] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane D", "dependsOn": ["nope"] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane E", "touches": "src" }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane F", "parallel": "sometimes" }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane G", "dependsOn": null }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane H", "touches": ["../x"] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane I", "touches": ["~/x", 5] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane I2", "touches": [5] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "  ", "touches": 5 }, "Lane never"] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane I3", "dependsOn": ["Lane A", 3] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane J", "dependsOn": ["Lane K"] }, { "title": "Lane K", "dependsOn": ["Lane J"] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane Self", "dependsOn": ["Lane Self"] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane L", "dependsOn": ["Lane A", "Lane B"], "touches": ["db-schema"] }] }),
        ),
        plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Lane M", "dependsOn": [A4] }] }),
        ),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A4, "dependsOn": [A2], "touches": ["x"], "parallel": "serial" }),
        ),
        plan(Some(PB), "list_items", json!({})),
        // Node's `if (beforeItemId)` treats "" as absent: append, no error.
        plan(
            Some(PA),
            "add_items",
            json!({ "beforeItemId": "", "items": ["Empty before appends"] }),
        ),
    ]
}

/// Calls where Rust deliberately differs from Node (known issue #10: Node
/// throws Drizzle's `Failed query: …` with the SQL): `(op, Rust's answer)`.
fn fixed() -> Vec<(Value, Value)> {
    let query = json!({ "error": "Task state query failed." });
    vec![
        (
            tasks(U1, "", false, "list_recent_session_tasks", json!({})),
            query.clone(),
        ),
        (
            tasks(
                U1,
                S4,
                false,
                "list_recent_session_tasks",
                json!({ "limit": 2.5 }),
            ),
            query,
        ),
        (
            tasks(
                U1,
                S4,
                false,
                "read_task_state",
                json!({ "id": "e975a9be" }),
            ),
            json!({ "result": { "error": "Task not found." } }),
        ),
    ]
}

/// Fresh times masked (seeded 2020 kept); each new id becomes `<new N>` by
/// first appearance within `v`, so references between new ids are compared.
fn mask(v: &Value) -> Value {
    let time = fancy_regex::Regex::new(r"20(?!20-)\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z").unwrap();
    let id = fancy_regex::Regex::new(
        r"(?!(?:11111111|22222222|55555555|66666666|77777777|88888888)-)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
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

fn snapshot(answers: Vec<Value>, rows: Value) -> Value {
    mask(&json!({ "answers": answers, "rows": rows }))
}

#[test]
fn snapshot_mask_preserves_new_id_references() {
    let first = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let second = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let original = json!({ "created": [first, second], "target": first });
    let renamed = json!({
        "created": ["cccccccc-cccc-4ccc-8ccc-cccccccccccc", "dddddddd-dddd-4ddd-8ddd-dddddddddddd"],
        "target": "cccccccc-cccc-4ccc-8ccc-cccccccccccc"
    });
    assert_eq!(mask(&original), mask(&renamed));
    assert_ne!(
        mask(&original),
        mask(&json!({ "created": [first, second], "target": second }))
    );
}

fn node(url: &str, ops: &[Value]) -> Value {
    let root = common::node_reference();
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg("--import")
        .arg(root.join("scripts/md-loader.mjs"))
        .arg(root.join("rust/crates/octipus-tools/tests/plan-peer.ts"))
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
        "plan peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn groups(db: &PgPool) -> [(&'static str, Arc<dyn ToolGroup>); 2] {
    [
        ("plan", Arc::new(Plan::new(db.clone()))),
        ("task_state", Arc::new(TaskState::new(db.clone()))),
    ]
}

fn schemas(db: &PgPool) -> Value {
    let mut out = serde_json::Map::new();
    for (id, g) in groups(db) {
        let handlers: serde_json::Map<String, Value> = g
            .handlers()
            .iter()
            .map(|h| {
                (
                    h.name.to_owned(),
                    json!({ "description": h.description, "parameters": h.parameters }),
                )
            })
            .collect();
        out.insert(id.into(), Value::Object(handlers));
    }
    Value::Object(out)
}

async fn rust(db: &PgPool, ops: &[Value]) -> Vec<Value> {
    let groups = groups(db);
    let mut answers = Vec::new();
    for op in ops {
        let c = &op["ctx"];
        let ctx = ToolContext {
            agent_id: "agent-1".into(),
            user_id: c["userId"].as_str().unwrap().into(),
            session_id: c["sessionId"].as_str().unwrap_or_default().into(),
            role: "general".into(),
            pipeline_id: c["pipelineId"].as_str().map(Into::into),
            node_key: c["nodeKey"].as_str().map(Into::into),
            own_turns_only: c["guest"].as_bool().unwrap_or_default(),
            ..ToolContext::default()
        };
        let g = Arc::clone(
            &groups
                .iter()
                .find(|(id, _)| *id == op["group"].as_str().unwrap())
                .unwrap()
                .1,
        );
        let (name, args) = (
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
    let q = |sql: &'static str| async move {
        sqlx::query_scalar::<_, String>(sql)
            .fetch_all(db)
            .await
            .unwrap()
    };
    json!({
        "plan_items": q(r"SELECT concat_ws(' | ', id::text, pipeline_id::text, ordinal, title, coalesce(detail, '-'),
                coalesce(acceptance::text, 'null'), depends_on::text, coalesce(touches::text, 'null'), parallel,
                status, coalesce(created_by_node_key, '-'),
                updated_at > '2020-12-31', created_at > '2020-12-31')
            FROM plan_items ORDER BY pipeline_id, ordinal, title").await,
        "pipelines": q(r"SELECT concat_ws(' | ', id::text, coalesce(metadata::text, 'null')) FROM pipelines ORDER BY id").await,
        "sessions": q(r"SELECT concat_ws(' | ', id::text, coalesce(metadata::text, 'null'), updated_at > '2020-12-31')
            FROM sessions ORDER BY id").await,
    })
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
            .expect("fixtures/plan.json (record with RECORD_PLAN_FIXTURE=1)"),
    )
    .unwrap()
}

/// Known issue #48 (accepted deviation): `update_item` applies `dependsOn`
/// where Node answered "Nothing to update." The recorded result with that
/// one change: the answer, A4 in the next listing, and A4's row.
fn with_issue48(recorded: &Value, got: &Value) -> Value {
    let i = ops()
        .iter()
        .position(|o| o["tool"] == "update_item" && o["args"]["dependsOn"].is_array())
        .unwrap();
    let mut want = recorded.clone();
    assert_eq!(want["answers"][i]["result"]["error"], "Nothing to update.");
    assert_eq!(
        got["answers"][i]["result"]["id"], A4,
        "{}",
        got["answers"][i]
    );
    want["answers"][i] = got["answers"][i].clone();
    for item in want["answers"][i + 1]["result"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        if item["id"] == A4 {
            item["dependsOn"] = json!([A2]);
        }
    }
    let row = |v: &Value| {
        v["rows"]["plan_items"]
            .as_array()
            .unwrap()
            .iter()
            .position(|r| r.as_str().is_some_and(|r| r.starts_with(A4)))
    };
    if let (Some(w), Some(g)) = (row(&want), row(got)) {
        let fixed = got["rows"]["plan_items"][g].clone();
        assert!(fixed.as_str().unwrap().contains(A2), "{fixed}");
        want["rows"]["plan_items"][w] = fixed;
    }
    want
}

/// Facts the recorded result must show, so a fixture that drifts into a
/// wrong-but-equal state still fails: the prerequisites land before A2, a
/// plan-mode session is untouched, the linked coordinator plan is updated
/// in place, and the environment block is cleared.
fn assert_projection(doc: &Value) {
    let sessions = doc["rows"]["sessions"].as_array().unwrap();
    let session = |id: &str| -> Value {
        let row = sessions
            .iter()
            .find_map(|r| r.as_str().unwrap().strip_prefix(&format!("{id} | ")))
            .unwrap();
        let (meta, _) = row.rsplit_once(" | ").unwrap();
        serde_json::from_str(meta).unwrap()
    };
    assert_eq!(session(S2), Value::Null, "plan mode session synced");
    let linked = &session(S3)["workPlan"]["current"];
    assert_eq!(
        (&linked["id"], &linked["title"], &linked["kind"]),
        (
            &json!("wp-1"),
            &json!("Coordinator plan"),
            &json!("execution")
        )
    );
    assert_eq!(linked["feedback"][0]["status"], "pending");
    assert_eq!(session(S3)["keep"], 1);
    // PA failed and PD is newer: PD takes S1's plan over, PH (older) cannot.
    let s1 = &session(S1)["workPlan"];
    assert_eq!(s1["current"]["sourcePipelineId"], PD);
    assert_eq!(s1["previous"][0]["sourcePipelineId"], PA);
    let handed = &session(S5)["workPlan"];
    assert_eq!(handed["current"]["id"], PG);
    assert_eq!(handed["previous"][0]["title"], "Old run");
    assert_eq!(
        handed["current"]["steps"].as_array().unwrap().len(),
        20,
        "22 items fold to 19 + remaining"
    );
    let prereq = &doc["answers"][10]["result"]["items"];
    assert_eq!(
        (&prereq[0]["ordinal"], &prereq[1]["ordinal"]),
        (&json!(1), &json!(2))
    );
    let appended = doc["answers"].as_array().unwrap().last().unwrap();
    assert_eq!(
        appended["result"]["added"], 1,
        "empty beforeItemId: {appended}"
    );
    let pipelines = doc["rows"]["pipelines"].to_string();
    assert!(!pipelines.contains("environmentBlock"), "{pipelines}");
    assert!(pipelines.contains("pendingItemEdits"), "{pipelines}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_node() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let ops = ops();

    let node_out = node(&node_url, &ops);
    let node_db = PgPool::connect(&node_url).await.unwrap();
    let got = snapshot(
        node_out["answers"].as_array().unwrap().clone(),
        rows(&node_db).await,
    );

    let rust_db = PgPool::connect(&rust_url).await.unwrap();
    assert_eq!(
        schemas(&rust_db),
        node_out["schemas"],
        "handler schemas differ"
    );
    let rust_got = snapshot(rust(&rust_db, &ops).await, rows(&rust_db).await);

    assert_eq!(got["answers"].as_array().unwrap().len(), ops.len());
    // Node's answers with the accepted #48 deviation applied.
    let want = with_issue48(&got, &rust_got);
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(
            rust_got["answers"][i], want["answers"][i],
            "op {i} differs from Node: {op}"
        );
    }
    for table in ["plan_items", "pipelines", "sessions"] {
        assert_eq!(
            rust_got["rows"][table], want["rows"][table],
            "{table} rows differ"
        );
    }
    assert_projection(&got);

    // Node still leaks the query text where Rust answers plainly (#10).
    let (defects, _): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let node_defects = node(&node_url, &defects);
    for (i, d) in node_defects["answers"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        assert!(
            d["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("Failed query")),
            "defect {i}: {d}"
        );
    }

    let doc = json!({ "result": got, "schemas": node_out["schemas"] });
    if std::env::var_os("RECORD_PLAN_FIXTURE").is_some() {
        let text = serde_json::to_string_pretty(&doc).unwrap();
        std::fs::write(fixture(), format!("{text}\n")).unwrap();
    }
    assert_eq!(recorded(), doc, "Node no longer gives the recorded answers");
}

/// The recorded Node result, replayed against Rust alone (no Node needed).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_matches_the_recorded_fixture() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let recorded = recorded();
    assert_eq!(schemas(&db), recorded["schemas"]);
    let got = snapshot(rust(&db, &ops()).await, rows(&db).await);
    assert_projection(&got);
    assert_eq!(got, with_issue48(&recorded["result"], &got));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_fixes_node_defects() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let (ops, want): (Vec<Value>, Vec<Value>) = fixed().into_iter().unzip();
    let got = rust(&db, &ops).await;
    for (i, (g, w)) in got.iter().zip(&want).enumerate() {
        assert_eq!(g, w, "fixed op {i}: {}", ops[i]);
        assert!(!g.to_string().contains("SELECT"), "{g}");
    }
}

/// Rejections must not reorder items, clear a block, or revise a session plan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_plan_writes_leave_all_snapshots_unchanged() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(SEED).execute(&db).await.unwrap();
    let before = rows(&db).await;
    let rejected = vec![
        plan(
            Some(PH),
            "add_items",
            json!({ "beforeItemId": C1, "items": ["Never inserted"] }),
        ),
        plan(
            Some(PH),
            "update_item",
            json!({ "id": A2, "status": "skipped" }),
        ),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A1, "title": "Reopen done", "status": "pending" }),
        ),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A3, "detail": "Rewrite failed", "status": "pending" }),
        ),
        plan(
            Some(PH),
            "update_item",
            json!({ "id": H1, "title": " ", "status": "done" }),
        ),
        plan(
            Some(PH),
            "add_items",
            json!({ "items": [{ "title": "", "detail": "ignored" }] }),
        ),
        plan(
            Some(PH),
            "add_items",
            json!({ "items": [{
            "title": "Coordinator criterion", "acceptance": ["Visible plan step g12 is done"]
        }] }),
        ),
    ];
    for op in rejected {
        let got = rust(&db, std::slice::from_ref(&op)).await;
        assert!(
            got[0].get("error").is_some() || got[0]["result"].get("error").is_some(),
            "{op}: {got:?}"
        );
        assert_eq!(
            rows(&db).await,
            before,
            "rejected write mutated storage: {op}"
        );
    }
}

/// Projection is inside the same transaction as inserts, renumbering and block clearing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn projection_failure_rolls_back_plan_and_environment_changes() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(SEED).execute(&db).await.unwrap();
    sqlx::query("UPDATE pipelines SET title = ' ', description = ' ' WHERE id = $1::uuid")
        .bind(PH)
        .execute(&db)
        .await
        .unwrap();
    let before = rows(&db).await;
    for op in [
        plan(
            Some(PH),
            "add_items",
            json!({ "beforeItemId": H1, "items": ["Rollback insert"] }),
        ),
        plan(
            Some(PH),
            "update_item",
            json!({ "id": H1, "status": "skipped", "detail": "Rollback update" }),
        ),
    ] {
        let got = rust(&db, std::slice::from_ref(&op)).await;
        assert!(
            got[0]["error"]
                .as_str()
                .is_some_and(|s| s.contains("title")),
            "{got:?}"
        );
        assert_eq!(
            rows(&db).await,
            before,
            "projection failure committed a partial write: {op}"
        );
    }
}

/// Filtering happens after LIMIT, but guest ownership is applied before LIMIT.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_limit_and_guest_boundaries_match_node_without_writes() {
    let (_pg, url, pool) = common::start_pg().await;
    let (node_url, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let before = rows(&db).await;
    let task_rows: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(t)::text FROM task_state t ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    let list = "list_recent_session_tasks";
    let calls = vec![
        tasks(
            U1,
            S4,
            false,
            list,
            json!({ "limit": 1, "owner_agent": "coding" }),
        ),
        tasks(
            U1,
            S4,
            false,
            list,
            json!({ "limit": 2, "owner_agent": "coding" }),
        ),
        tasks(U2, S4, true, list, json!({ "limit": 1 })),
        tasks(U1, S4, true, "read_task_state", json!({ "id": T3 })),
        tasks(U1, S4, true, "read_task_state", json!({ "id": T5 })),
        tasks(U1, S4, false, list, json!({ "limit": 100 })),
        tasks(U1, S4, false, list, json!({ "limit": 101 })),
        tasks(U1, S4, false, list, json!({ "limit": "0" })),
        tasks(U1, S4, false, list, json!({ "limit": null })),
        tasks(U1, S4, false, list, json!({ "limit": "NaN" })),
    ];
    let got = rust(&db, &calls).await;
    let peer = node(&node_url, &calls);
    assert_eq!(mask(&json!(got)), mask(&peer["answers"]));
    assert_eq!(got[0]["result"], json!({ "count": 0, "tasks": [] }));
    assert_eq!(got[1]["result"]["tasks"][0]["owner_agent"], "coding");
    assert_eq!(got[2]["result"]["tasks"][0]["id"], T3);
    for denied in [&got[3], &got[4]] {
        assert_eq!(
            denied,
            &json!({ "result": { "error": "Task is not in the current session." } })
        );
    }
    assert_eq!(got[5]["result"]["count"], 5);
    assert_eq!(got[6], got[5]);
    assert_eq!(got[7]["result"]["count"], 1);
    assert_eq!(got[8], got[5]);
    assert_eq!(got[9], got[5]);
    assert_eq!(rows(&db).await, before);
    let after: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(t)::text FROM task_state t ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(after, task_rows);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_pool_errors_are_sanitized_for_both_tool_groups() {
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .unwrap();
    db.close().await;
    let calls = vec![
        plan(Some(PA), "list_items", json!({})),
        plan(Some(PA), "add_items", json!({ "items": ["Cannot write"] })),
        plan(
            Some(PA),
            "update_item",
            json!({ "id": A2, "status": "skipped" }),
        ),
        tasks(U1, S4, false, "list_recent_session_tasks", json!({})),
        tasks(U1, S4, false, "read_task_state", json!({ "id": T1 })),
    ];
    assert_eq!(
        rust(&db, &calls).await,
        vec![
            json!({ "error": "Plan query failed." }),
            json!({ "error": "Plan query failed." }),
            json!({ "error": "Plan query failed." }),
            json!({ "error": "Task state query failed." }),
            json!({ "error": "Task state query failed." }),
        ]
    );
}

/// Timing evidence only: no wall-clock threshold can make this correctness test flaky.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn benchmark_plan_projection_and_task_reads() {
    let (_pg, _url, db) = common::start_pg().await;
    sqlx::raw_sql(SEED).execute(&db).await.unwrap();
    let cycle = vec![
        plan(
            Some(PH),
            "update_item",
            json!({ "id": H1, "detail": "Benchmark projection" }),
        ),
        plan(Some(PH), "list_items", json!({})),
        tasks(U1, S4, false, "list_recent_session_tasks", json!({})),
        tasks(U1, S4, false, "read_task_state", json!({ "id": T1 })),
    ];
    let warmup = rust(&db, &cycle).await;
    let start = std::time::Instant::now();
    for _ in 0..25 {
        assert_eq!(rust(&db, &cycle).await, warmup);
    }
    println!(
        "plan/task-state benchmark: 25 projection/list/list/read cycles (100 calls), warmup excluded: {:?}",
        start.elapsed()
    );
}

/// #48: `splitOf` makes the split item wait for its parts, and
/// `update_item` sets an item's dependencies, refusing a cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn split_holds_the_parent_and_update_item_sets_dependencies_issue48() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let parent = rust(
        &db,
        &[plan(
            Some(PB),
            "add_items",
            json!({ "items": [{ "title": "Parent" }, { "title": "Gate" }] }),
        )],
    )
    .await;
    let ids: Vec<String> = parent[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    let (p, gate) = (&ids[0], &ids[1]);
    let answers = rust(
        &db,
        &[
            plan(
                Some(PB),
                "add_items",
                json!({ "splitOf": p, "items": [{ "title": "Half A" }, { "title": "Half B" }] }),
            ),
            plan(
                Some(PB),
                "update_item",
                json!({ "id": gate, "dependsOn": [p] }),
            ),
            plan(
                Some(PB),
                "update_item",
                json!({ "id": p, "dependsOn": [gate] }),
            ),
            plan(
                Some(PB),
                "add_items",
                json!({ "splitOf": p, "items": [{ "title": "Loop", "dependsOn": [p] }] }),
            ),
        ],
    )
    .await;
    let halves: Vec<String> = answers[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        answers[0]["result"]["parentDependsOn"],
        json!(halves),
        "{answers:?}"
    );
    assert_eq!(answers[1]["result"]["id"], json!(gate), "{answers:?}");
    assert!(
        answers[2]["error"]
            .as_str()
            .or(answers[2]["result"]["error"].as_str())
            .is_some_and(|e| e.contains("cycle")),
        "{answers:?}"
    );
    assert!(
        answers[3]
            .to_string()
            .contains("cannot depend on the item it splits"),
        "{answers:?}"
    );
    let deps = |id: &str| {
        let db = db.clone();
        let id = id.to_owned();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT depends_on::text FROM plan_items WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let parsed = |t: String| serde_json::from_str::<Value>(&t).unwrap();
    assert_eq!(parsed(deps(p).await), json!(halves));
    assert_eq!(parsed(deps(gate).await), json!([p]));
}

/// Parallel lanes R1: `add_items` resolves `dependsOn` titles of the same
/// batch to the new ids and stores the lane fields in the `plan_items`
/// columns (Node migration 0213), not in pipeline metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_add_items_stores_lane_fields_in_plan_item_columns() {
    let (_pg, url, pool) = common::start_pg().await;
    let (_, rust_url) = databases(&url, pool).await;
    let db = PgPool::connect(&rust_url).await.unwrap();
    let added = rust(
        &db,
        &[plan(
            Some(PB),
            "add_items",
            json!({ "items": [
                { "title": "A", "touches": ["src/a.rs"] },
                { "title": "B", "dependsOn": ["A"], "touches": ["src/b.rs"] },
                { "title": "C", "parallel": "serial" },
            ] }),
        )],
    )
    .await;
    let ids: Vec<String> = added[0]["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 3, "{added:?}");
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT concat_ws(' | ', title, depends_on::text, coalesce(touches::text, 'null'), parallel)
           FROM plan_items WHERE pipeline_id = $1::uuid ORDER BY ordinal",
    )
    .bind(PB)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            r#"A | [] | ["src/a.rs"] | auto"#.to_owned(),
            format!(r#"B | ["{}"] | ["src/b.rs"] | auto"#, ids[0]),
            "C | [] | null | serial".to_owned(),
        ]
    );
    let meta: String =
        sqlx::query_scalar("SELECT metadata::text FROM pipelines WHERE id = $1::uuid")
            .bind(PB)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(!meta.contains("itemLanes"), "{meta}");
}
