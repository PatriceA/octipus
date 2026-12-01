//! Work-plan store parity: one scripted sequence of coordinator updates and
//! patches, user feedback, stored-state loads and terminal views runs through
//! Node (tests/work-plan-peer.ts, `src/shared/work-plan.ts`) and through
//! `octipus_agent::work_plan`; every resulting state (what
//! `sessions.metadata.workPlan` stores) and every answer must be equal.
//! `fixtures/work-plan.json` is Node's answer, recorded with
//! `RECORD_WORK_PLAN_FIXTURE=1`; it keeps the check alive once src/ is gone.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::needless_pass_by_value
)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;

use common::{node_command, repo_root};
use octipus_agent::work_plan::{
    WorkPlanState, add_plan_feedback, format_work_plan, parse_work_plan_input, revise_work_plan,
};
use serde_json::{Value, json};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/work-plan.json")
}

fn step(id: &str, title: &str, status: &str, evidence: &str) -> Value {
    json!({"id": id, "title": title, "status": status, "evidence": evidence})
}

fn update(now: &str, args: Value) -> Value {
    json!({"fn": "update", "now": now, "args": args})
}

fn ops() -> Vec<Value> {
    let long = "e".repeat(1990);
    let pipeline_state = json!({"revision": 7, "previous": [], "current": {
    "id": "pipe-1", "revision": 7, "kind": "execution", "sourcePipelineId": "pipe-1",
    "title": "Pipe", "goal": "Goal", "details": "- [done] A\n", "updatedAt": "t0",
    "feedback": [], "history": [{"revision": 7, "summary": "Updated from pipeline execution.", "at": "t0"}],
    "steps": [
        {"pipelineItemId": "item-a", "pipelineSnapshot": {"title": "A", "status": "done", "evidence": "ok"},
         "id": "item-a", "title": "  A  ", "status": "done", "evidence": "ok", "extra": 1},
        {"pipelineItemId": "item-b", "id": "item-b", "title": "B", "status": "pending"}
    ]}});
    vec![
        // Patching before any plan exists.
        update("t1", json!({"revision": 0, "summary": "x"})),
        // Invalid full updates.
        update(
            "t1",
            json!({"revision": 0, "title": " ", "goal": "g", "summary": "s", "steps": [step("a", "A", "pending", "")]}),
        ),
        update(
            "t1",
            json!({"revision": 0, "title": "t", "goal": "g", "summary": "s", "steps": []}),
        ),
        update(
            "t1",
            json!({"revision": 0, "title": "t", "goal": "g", "summary": "s",
            "steps": [step("a", "A", "pending", ""), step("a", "B", "pending", "")]}),
        ),
        update(
            "t1",
            json!({"revision": 0, "title": "t", "goal": "g", "summary": "s", "steps": [step("a", "A", "verified", "")]}),
        ),
        update(
            "t1",
            json!({"revision": -1, "title": "t", "goal": "g", "summary": "s", "steps": [step("a", "A", "pending", "")]}),
        ),
        update(
            "t1",
            json!({"revision": 0.5, "title": "t", "goal": "g", "summary": "s", "steps": [step("a", "A", "pending", "")]}),
        ),
        update(
            "t1",
            json!({"revision": 0, "title": "t", "goal": "g", "details": null, "summary": "s", "steps": [step("a", "A", "pending", "")]}),
        ),
        // The first plan: trimmed fields, defaulted evidence, a stripped key.
        update(
            "t1",
            json!({"revision": 0.0, "title": "  Review retries ", "goal": " Handle timeouts", "summary": "Initial",
            "details": "\r\n# Plan\r\n\tUse\x07 backoff\r",
            "steps": [
                {"id": "inspect", "title": " Inspect code ", "status": "done", "evidence": "Read retry.ts", "junk": true},
                {"id": "fix", "title": "Fix", "status": "working"},
                step("check", "Check \u{1b}[2J", "pending", "")
            ]}),
        ),
        json!({"fn": "format", "compact": true}),
        json!({"fn": "format"}),
        // Patches: stale, unknown step, duplicate ids, unknown keys, null.
        update(
            "t2",
            json!({"revision": 0, "summary": "s", "stepUpdates": [{"id": "fix", "status": "done"}]}),
        ),
        update(
            "t2",
            json!({"revision": 1, "summary": "s", "stepUpdates": [{"id": "missing"}]}),
        ),
        update(
            "t2",
            json!({"revision": 1, "summary": "s", "stepUpdates": [{"id": "fix"}, {"id": "fix"}]}),
        ),
        update("t2", json!({"revision": 1, "summary": "s", "foo": 1})),
        update(
            "t2",
            json!({"revision": 1, "summary": "s", "stepUpdates": [{"id": "fix", "note": "x"}]}),
        ),
        update("t2", json!({"revision": 1, "summary": "s", "title": null})),
        update(
            "t2",
            json!({"revision": 1, "summary": "s", "newPlan": false, "stepUpdates": [{"id": "fix", "evidence": "x".repeat(2001)}]}),
        ),
        // Reopening a completed step is refused, also through a patch.
        update(
            "t2",
            json!({"revision": 1, "summary": "s", "stepUpdates": [{"id": "inspect", "status": "working"}]}),
        ),
        update(
            "t2",
            json!({"revision": 1, "title": "t", "goal": "g", "summary": "s", "steps": [step("fix", "Fix", "done", "")]}),
        ),
        // A paraphrased full resend keeps the recorded title and evidence.
        update(
            "t2",
            json!({"revision": 1, "kind": "proposal", "title": "Review retries", "goal": "Handle timeouts", "summary": "Resend",
            "steps": [step("inspect", "Inspected the code", "done", "Tests passed"), step("fix", "Fix", "working", "")]}),
        ),
        // Patches keep omitted fields, kind and details.
        update(
            "t3",
            json!({"revision": 2, "summary": " Progress ", "goal": " All approved ",
            "stepUpdates": [{"id": "fix", "title": " Fix retries ", "status": "done", "evidence": "cargo test exit 0"}]}),
        ),
        // Explicit evidence appends to a completed step, then deduplicates.
        update(
            "t4",
            json!({"revision": 3, "summary": "Review", "stepUpdates": [{"id": "inspect", "evidence": "Review passed"}]}),
        ),
        update(
            "t5",
            json!({"revision": 4, "summary": "Retry", "stepUpdates": [{"id": "inspect", "evidence": "Review passed"}]}),
        ),
        update(
            "t6",
            json!({"revision": 5, "summary": "Superset", "stepUpdates": [{"id": "fix", "evidence": "cargo test exit 0; clippy exit 0"}]}),
        ),
        update(
            "t7",
            json!({"revision": 6, "summary": "Blank", "stepUpdates": [{"id": "inspect", "evidence": "  "}]}),
        ),
        update(
            "t7",
            json!({"revision": 7, "summary": "Too long", "stepUpdates": [{"id": "inspect", "evidence": long}]}),
        ),
        // Feedback: refusals, then two entries.
        json!({"fn": "feedback", "now": "f0", "text": "   "}),
        json!({"fn": "feedback", "now": "f0", "text": "x".repeat(2001)}),
        json!({"fn": "feedback", "now": "f0", "text": "ok", "planId": "other"}),
        json!({"fn": "feedback", "now": "f0", "text": "ok", "revision": 3}),
        json!({"fn": "feedback", "now": "f1", "text": "  Keep the API \u{7}  "}),
        json!({"fn": "feedback", "now": "f2", "text": "Drop step check"}),
        // A new plan waits for the pending feedback.
        update(
            "t8",
            json!({"revision": 9, "newPlan": true, "title": "Next", "goal": "g", "summary": "s", "steps": [step("n", "N", "pending", "")]}),
        ),
        update(
            "t8",
            json!({"revision": 9, "summary": "Replies", "feedbackResponses": [
                {"id": "id-2", "status": "applied", "response": " Kept "},
                {"id": "nope", "status": "applied", "response": "x"}]}),
        ),
        update(
            "t8",
            json!({"revision": 9, "summary": "Replies", "feedbackResponses": [
                {"id": "id-2", "status": "applied", "response": " Kept "},
                {"id": "id-3", "status": "needs_clarification", "response": "Which check?"}]}),
        ),
        update(
            "t9",
            json!({"revision": 10, "summary": "Again", "feedbackResponses": [{"id": "id-2", "status": "applied", "response": "x"}]}),
        ),
        json!({"fn": "format"}),
        update(
            "t9",
            json!({"revision": 10, "newPlan": true, "title": "Next", "goal": "g", "summary": "s",
            "steps": [step("n", "N", "blocked", "waiting")]}),
        ),
        json!({"fn": "format"}),
        // Stored state: a pipeline-projected plan, then patched by a coordinator.
        json!({"fn": "load", "stored": pipeline_state}),
        update(
            "u1",
            json!({"revision": 7, "summary": "Coordinator", "stepUpdates": [{"id": "item-b", "status": "skipped", "evidence": "dup"}]}),
        ),
        json!({"fn": "load", "stored": {"revision": 1, "previous": [], "current": null}}),
        json!({"fn": "load", "stored": {"revision": 2.0, "previous": [], "current": {
            "id": "x", "revision": 2, "title": "t", "goal": "g", "updatedAt": "u", "feedback": [], "history": [],
            "steps": [{"id": "a", "title": "t", "status": "done"}]}}}),
        json!({"fn": "load", "stored": {"revision": 2, "previous": [], "current": {
            "id": "x", "revision": 2, "title": "t", "goal": "g", "updatedAt": "u", "feedback": [], "history": [],
            "details": null, "steps": []}}}),
        json!({"fn": "load", "stored": {"revision": 2, "previous": [], "current": {
            "id": "x", "revision": 2, "title": "t", "goal": "g", "updatedAt": "u", "feedback": [], "history": [],
            "steps": [{"id": "a", "title": "   ", "status": "done"}]}}}),
        json!({"fn": "load", "stored": {"revision": 2, "previous": [], "current": {
            "id": "x", "revision": 2, "title": "t", "goal": "g", "updatedAt": "u", "feedback": [], "history": [],
            "steps": (0..21).map(|i| step(&format!("s{i}"), "S", "pending", "")).collect::<Vec<_>>()}}}),
    ]
}

/// The Rust side of one op, on the same evolving state as the peer.
fn rust(state: &mut WorkPlanState, ids: &mut u32, op: &Value) -> Value {
    let now = op["now"].as_str().unwrap_or_default();
    let mut new_id = || {
        *ids += 1;
        format!("id-{ids}")
    };
    let next = match op["fn"].as_str().unwrap() {
        "load" => WorkPlanState::from_stored(Some(&op["stored"])),
        "update" => parse_work_plan_input(state, &op["args"])
            .and_then(|input| revise_work_plan(state, input, now, new_id)),
        "feedback" => {
            let plan_id = op["planId"].as_str().map_or_else(
                || {
                    state
                        .current
                        .as_ref()
                        .map(|c| c.id.clone())
                        .unwrap_or_default()
                },
                str::to_owned,
            );
            let revision = op["revision"].as_u64().unwrap_or(state.revision);
            let text = op["text"].as_str().unwrap();
            // Node draws the id only once the checks pass.
            add_plan_feedback(state, &plan_id, revision, text, now, String::new()).map(|mut s| {
                let f = s.current.as_mut().unwrap().feedback.last_mut().unwrap();
                f.id = new_id();
                s
            })
        }
        "format" => {
            return json!({"text": format_work_plan(state, op["compact"] == true)});
        }
        other => panic!("unknown op {other}"),
    };
    match next {
        Ok(next) => {
            *state = next;
            json!({"state": state})
        }
        Err(e) if e.starts_with("Invalid ") => json!({"invalid": true}),
        Err(e) => json!({"error": e}),
    }
}

fn run_rust(ops: &[Value]) -> Vec<Value> {
    let mut state = WorkPlanState::default();
    let mut ids = 0;
    ops.iter()
        .map(|op| rust(&mut state, &mut ids, op))
        .collect()
}

fn node(ops: &[Value]) -> Vec<Value> {
    let out = node_command(
        "postgres://unused@127.0.0.1:1/unused",
        &repo_root().join("rust/crates/octipus-agent/tests/work-plan-peer.ts"),
    )
    .arg(Value::Array(ops.to_vec()).to_string())
    .output()
    .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "work plan peer failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn recorded() -> Vec<Value> {
    let text = std::fs::read_to_string(fixture())
        .expect("fixtures/work-plan.json (record with RECORD_WORK_PLAN_FIXTURE=1)");
    serde_json::from_str(&text).unwrap()
}

fn assert_ops_equal(got: &[Value], want: &[Value], ops: &[Value], what: &str) {
    assert_eq!(got.len(), ops.len(), "{what} and ops out of step");
    for (i, op) in ops.iter().enumerate() {
        assert_eq!(got[i], want[i], "op {i} differs from {what}: {op}");
    }
}

/// Node and Rust give equal answers; Node's answer is still the fixture.
#[test]
fn rust_matches_node() {
    let ops = ops();
    let from_node = node(&ops);
    assert_ops_equal(&run_rust(&ops), &from_node, &ops, "Node");
    if std::env::var_os("RECORD_WORK_PLAN_FIXTURE").is_some() {
        let mut text = serde_json::to_string_pretty(&from_node).unwrap();
        text.push('\n');
        std::fs::write(fixture(), text).unwrap();
    }
    assert_eq!(
        from_node,
        recorded(),
        "Node moved away from the recorded fixture"
    );
}

/// The crate alone against the recorded fixture (survives phase 6).
#[test]
fn rust_matches_the_recorded_fixture() {
    let ops = ops();
    assert_ops_equal(&run_rust(&ops), &recorded(), &ops, "the fixture");
}

/// The fixture exercises every refusal and merge it claims to.
#[test]
fn fixture_is_not_degenerate() {
    let text = Value::Array(recorded()).to_string();
    for needle in [
        "Publish a full plan before patching steps.",
        "Plan changed: the current revision is 1. Resend with revision 1.",
        "Unknown plan step \\\"missing\\\"",
        "is completed and must stay in the plan as done",
        "evidence exceeds 2000 characters",
        "Feedback must contain 1–2000 characters.",
        "Plan changed. Refresh and try again.",
        "Handle pending feedback before starting a new plan.",
        "Feedback is missing or already handled.",
        "Read retry.ts\\n\\nReview passed",
        "cargo test exit 0; clippy exit 0",
        "\"invalid\":true",
        "\"pipelineItemId\":\"item-b\"",
        "Detailed plan:",
        "Feedback (needs_clarification): Drop step check",
    ] {
        assert!(text.contains(needle), "fixture lacks {needle}");
    }
}
