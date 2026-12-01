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
    PlanUpdate, WorkPlanState, add_plan_feedback, format_work_plan, parse_work_plan_input,
    revise_work_plan,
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

/// Installed Zod measures schema strings in Unicode code points.
#[test]
fn unicode_update_boundaries_match_node() {
    for (field, limit) in [("title", 240), ("goal", 2000), ("summary", 1000)] {
        let mut valid = json!({"revision": 0, "title": "T", "goal": "G",
            "summary": "S", "steps": [step("a", "A", "pending", "")]});
        valid[field] = json!("😀".repeat(limit));
        let mut invalid = valid.clone();
        invalid[field] = json!(format!("{}x", valid[field].as_str().unwrap()));
        let sequence = vec![update("t0", invalid), update("t1", valid)];
        let actual = run_rust(&sequence);
        assert_eq!(actual[0], json!({"invalid": true}), "{field}");
        assert_eq!(actual[1]["state"]["revision"], 1, "{field}");
        assert_ops_equal(&actual, &node(&sequence), &sequence, field);
    }
    for (field, limit) in [("id", 80), ("title", 240), ("evidence", 2000)] {
        let mut valid = json!({"revision": 0, "title": "T", "goal": "G",
            "summary": "S", "steps": [step("a", "A", "pending", "")]});
        valid["steps"][0][field] = json!("😀".repeat(limit));
        let mut invalid = valid.clone();
        invalid["steps"][0][field] =
            json!(format!("{}x", valid["steps"][0][field].as_str().unwrap()));
        let sequence = vec![update("t0", invalid), update("t1", valid)];
        let actual = run_rust(&sequence);
        assert_eq!(actual[0], json!({"invalid": true}), "step {field}");
        assert_eq!(actual[1]["state"]["revision"], 1, "step {field}");
        assert_ops_equal(&actual, &node(&sequence), &sequence, field);
    }
}

/// Rejected replies cannot partially apply an earlier valid reply or step edit.
#[test]
fn feedback_failure_is_atomic_and_limit_matches_node() {
    let mut sequence = vec![update(
        "t0",
        json!({"revision": 0, "title": "T",
        "goal": "G", "summary": "S", "steps": [step("a", "A", "pending", "")]}),
    )];
    for i in 0..50 {
        sequence.push(json!({"fn": "feedback", "now": format!("t{i}"),
            "text": if i == 0 { "😀".repeat(1000) } else { format!("feedback-{i}") }}));
    }
    sequence.push(json!({"fn": "feedback", "now": "limit", "text": "overflow"}));
    sequence.push(update(
        "bad",
        json!({"revision": 51, "summary": "must fail",
        "stepUpdates": [{"id": "a", "status": "done"}],
        "feedbackResponses": [
            {"id": "id-2", "status": "applied", "response": "valid first"},
            {"id": "missing", "status": "applied", "response": "invalid second"}]}),
    ));
    sequence.push(update(
        "good",
        json!({"revision": 51, "summary": "retry",
        "feedbackResponses": [{"id": "id-2", "status": "applied", "response": "accepted"}]}),
    ));
    let actual = run_rust(&sequence);
    assert_eq!(
        actual[51],
        json!({"error": "This plan has reached its feedback limit."})
    );
    assert_eq!(
        actual[52],
        json!({"error": "Feedback is missing or already handled."})
    );
    let current = &actual[53]["state"]["current"];
    assert_eq!(actual[53]["state"]["revision"], 52);
    assert_eq!(current["steps"][0]["status"], "pending");
    assert_eq!(current["feedback"][0]["status"], "applied");
    assert_eq!(current["feedback"][1]["status"], "pending");
    assert_eq!(current["feedback"].as_array().unwrap().len(), 50);
    assert_ops_equal(&actual, &node(&sequence), &sequence, "Node feedback limits");
}

/// Retention drops oldest entries, preserving revision and newest evidence.
#[test]
fn history_and_previous_retention_match_node() {
    let mut sequence = vec![update(
        "t0",
        json!({"revision": 0, "title": "T",
        "goal": "G", "summary": "initial", "steps": [step("a", "A", "pending", "")]}),
    )];
    for revision in 1..=101 {
        sequence.push(update(
            "t",
            json!({"revision": revision,
            "summary": format!("revision-{revision}")}),
        ));
    }
    for revision in 102..=123 {
        sequence.push(update(
            "new",
            json!({"revision": revision, "newPlan": true,
            "title": "T", "goal": "G", "summary": "new",
            "steps": [step("a", "A", "pending", "")]}),
        ));
    }
    let actual = run_rust(&sequence);
    let history = actual[101]["state"]["current"]["history"]
        .as_array()
        .unwrap();
    assert_eq!(history.len(), 100);
    assert_eq!(history[0]["summary"], "revision-2");
    assert_eq!(history[99]["summary"], "revision-101");
    let state = &actual.last().unwrap()["state"];
    assert_eq!(state["revision"], 124);
    assert_eq!(state["previous"].as_array().unwrap().len(), 20);
    assert_eq!(state["previous"][0]["id"], "id-3");
    assert_eq!(state["current"]["id"], "id-23");
    assert_ops_equal(&actual, &node(&sequence), &sequence, "Node retention");
}

/// A schema-valid astral string can still exceed Node's explicit JS guard.
#[test]
fn completed_evidence_uses_utf16_even_without_concatenation() {
    for evidence in ["😀".repeat(1001), format!("old{}", "😀".repeat(999))] {
        let sequence = vec![
            update(
                "t0",
                json!({"revision": 0, "title": "T", "goal": "G",
                "summary": "S", "steps": [step("a", "A", "done", "old")]}),
            ),
            update(
                "bad",
                json!({"revision": 1, "summary": "append",
                "stepUpdates": [{"id": "a", "evidence": evidence}]}),
            ),
            update("retry", json!({"revision": 1, "summary": "unchanged"})),
        ];
        let actual = run_rust(&sequence);
        assert_eq!(
            actual[1],
            json!({"error":
            "Step \"a\" evidence exceeds 2000 characters. Add a follow-up step instead."})
        );
        assert_eq!(actual[2]["state"]["current"]["steps"][0]["evidence"], "old");
        assert_ops_equal(&actual, &node(&sequence), &sequence, "Node evidence guard");
    }
}

/// Stored state accepts exact collection caps and rejects one extra atomically.
#[test]
fn stored_collection_boundaries_match_node() {
    let initial = run_rust(&[update(
        "t0",
        json!({"revision": 0, "title": "T",
        "goal": "G", "summary": "S", "steps": [step("a", "A", "pending", "")]}),
    )]);
    let base = initial[0]["state"].clone();
    for (field, limit, entry) in [
        ("steps", 20, step("a", "A", "pending", "")),
        (
            "feedback",
            50,
            json!({"id": "f", "text": "F", "createdAt": "t", "status": "pending"}),
        ),
        (
            "history",
            100,
            json!({"revision": 1, "summary": "S", "at": "t"}),
        ),
    ] {
        let mut valid = base.clone();
        valid["current"][field] = json!(vec![entry.clone(); limit]);
        let mut invalid = valid.clone();
        invalid["current"][field]
            .as_array_mut()
            .unwrap()
            .push(entry);
        let sequence = vec![
            json!({"fn": "load", "stored": valid}),
            json!({"fn": "load", "stored": invalid}),
            json!({"fn": "format"}),
        ];
        let actual = run_rust(&sequence);
        assert!(actual[0].get("state").is_some(), "{field}");
        assert_eq!(actual[1], json!({"invalid": true}), "{field}");
        assert_ops_equal(&actual, &node(&sequence), &sequence, field);
    }
    let mut valid = base.clone();
    valid["previous"] = json!(vec![base["current"].clone(); 20]);
    let mut invalid = valid.clone();
    invalid["previous"]
        .as_array_mut()
        .unwrap()
        .push(base["current"].clone());
    let sequence = vec![
        json!({"fn": "load", "stored": valid}),
        json!({"fn": "load", "stored": invalid}),
    ];
    let actual = run_rust(&sequence);
    assert!(actual[0].get("state").is_some());
    assert_eq!(actual[1], json!({"invalid": true}));
    assert_ops_equal(&actual, &node(&sequence), &sequence, "previous plans");
}

/// Required nullable current is distinct from an absent key; empty stored
/// details must not introduce a terminal section that Node does not show.
#[test]
fn stored_optional_and_empty_fields_match_node() {
    let initial = run_rust(&[update(
        "t0",
        json!({"revision": 0, "title": "T",
        "goal": "G", "summary": "S", "steps": [step("a", "A", "pending", "")]}),
    )]);
    let mut stored = initial[0]["state"].clone();
    stored["current"]["details"] = json!("");
    let sequence = vec![
        json!({"fn": "load", "stored": {"revision": 0, "previous": []}}),
        json!({"fn": "load", "stored": stored}),
        json!({"fn": "format"}),
        json!({"fn": "format", "compact": true}),
    ];
    assert_ops_equal(
        &run_rust(&sequence),
        &node(&sequence),
        &sequence,
        "Node stored fields",
    );
}

/// serde also reads a struct from a JSON array and a unit enum from a
/// one-key object; Node's schemas take only objects and strings.
#[test]
fn malformed_shapes_are_rejected_like_node() {
    let first = update(
        "t0",
        json!({"revision": 0, "title": "T", "goal": "G", "summary": "S",
        "steps": [step("a", "A", "pending", "")]}),
    );
    let good = run_rust(std::slice::from_ref(&first))[0]["state"].clone();
    let mut sequence = vec![first];
    let stored = |path: &[&str], v: Value| {
        let mut s = good.clone();
        let mut at = &mut s;
        for key in path {
            at = match key.parse::<usize>() {
                Ok(i) => &mut at[i],
                Err(_) => &mut at[*key],
            };
        }
        *at = v;
        json!({"fn": "load", "stored": s})
    };
    let full = |steps: Value, extra: Value| {
        let mut args =
            json!({"revision": 1, "title": "T", "goal": "G", "summary": "S", "steps": steps});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        update("t1", args)
    };
    let patch = |extra: Value| {
        let mut args = json!({"revision": 1, "summary": "S"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        update("t1", args)
    };
    sequence.extend([
        json!({"fn": "load", "stored": [1, null, []]}),
        stored(&["current"], json!(["x", 1, "T", "G", [], "t", [], []])),
        stored(&["previous"], json!([["x", 1, "T", "G", [], "t", [], []]])),
        stored(&["current", "steps", "0"], json!([null, null, "a", "A", "pending", ""])),
        stored(&["current", "steps", "0", "status"], json!({"done": null})),
        stored(&["current", "steps", "0", "pipelineSnapshot"], json!(["A", "done", ""])),
        stored(&["current", "kind"], json!({"proposal": null})),
        stored(&["current", "history", "0"], json!([1, "S", "t0"])),
        stored(&["current", "feedback"], json!([["f", "x", "t", "pending"]])),
        stored(&["current", "feedback"],
            json!([{"id": "f", "text": "x", "createdAt": "t", "status": {"applied": null}}])),
        full(json!([[null, null, "a", "A", "pending", ""]]), json!({})),
        full(json!([{"id": "a", "title": "A", "status": {"working": null}}]), json!({})),
        full(json!([step("a", "A", "pending", "")]), json!({"kind": {"proposal": null}})),
        full(json!([step("a", "A", "pending", "")]),
            json!({"feedbackResponses": [["f", "applied", "ok"]]})),
        patch(json!({"stepUpdates": [["a", "A", "done", "e"]]})),
        patch(json!({"stepUpdates": [{"id": "a", "status": {"done": null}}]})),
        patch(json!({"kind": {"proposal": null}})),
        patch(json!({"feedbackResponses": [{"id": "f", "status": {"applied": null}, "response": "ok"}]})),
        // The state is still the first one: every malformed op failed.
        json!({"fn": "format"}),
    ]);
    let actual = run_rust(&sequence);
    assert!(
        actual[1..actual.len() - 1]
            .iter()
            .all(|r| r.get("state").is_none()),
        "a malformed op was accepted: {actual:?}"
    );
    assert_ops_equal(
        &actual,
        &node(&sequence),
        &sequence,
        "Node malformed shapes",
    );
}

/// Large details are checked locally without exceeding argv's per-argument
/// limit in the Node peer. Updates trim details; persisted details do not.
#[test]
fn details_limits_and_trim_are_distinct_for_updates_and_storage() {
    let mut args = json!({"revision": 0, "title": "T", "goal": "G", "summary": "S",
        "details": "😀".repeat(50_000), "steps": [step("a", "A", "pending", "")]});
    let parsed = PlanUpdate::parse(&args).unwrap();
    let state = revise_work_plan(&WorkPlanState::default(), parsed, "t", || "id".into()).unwrap();
    let mut stored = serde_json::to_value(state).unwrap();
    assert!(WorkPlanState::from_stored(Some(&stored)).is_ok());
    args["details"] = json!(format!("{}x", "😀".repeat(50_000)));
    assert!(PlanUpdate::parse(&args).is_err());
    stored["current"]["details"] = args["details"].clone();
    assert!(WorkPlanState::from_stored(Some(&stored)).is_err());
    args["details"] = json!(" \n ");
    assert!(PlanUpdate::parse(&args).is_err());
    stored["current"]["details"] = args["details"].clone();
    assert!(WorkPlanState::from_stored(Some(&stored)).is_ok());
    args["details"] = json!(" \nkept\t ");
    assert_eq!(
        PlanUpdate::parse(&args).unwrap().details.as_deref(),
        Some("kept")
    );
}

/// Informational benchmark: bounded-size patch/revision/format flow. Timing is
/// reported, never used as a flaky wall-clock assertion.
#[test]
fn benchmark_maximum_step_plan() {
    let initial = update(
        "t0",
        json!({"revision": 0, "title": "T", "goal": "G",
        "summary": "S", "steps": (0..20).map(|i| step(&format!("s{i}"), "A", "pending", "")).collect::<Vec<_>>()}),
    );
    let mut state = WorkPlanState::default();
    let mut ids = 0;
    assert!(rust(&mut state, &mut ids, &initial).get("state").is_some());
    let start = std::time::Instant::now();
    for revision in 1..=1000 {
        let input = parse_work_plan_input(
            &state,
            &json!({"revision": revision,
            "summary": "benchmark", "stepUpdates": [{"id": "s19", "status": "working"}]}),
        )
        .unwrap();
        state =
            revise_work_plan(&state, input, "t", || panic!("existing plan needs no id")).unwrap();
        assert!(format_work_plan(&state, true).contains("0/20 steps done"));
    }
    eprintln!(
        "1000 maximum-step patch/revision/compact-format iterations: {:?}",
        start.elapsed()
    );
    assert_eq!(state.revision, 1001);
    assert_eq!(state.current.unwrap().history.len(), 100);
}
