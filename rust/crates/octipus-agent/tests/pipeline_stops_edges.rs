//! Boundary checks for the stop classifiers and token-pool gate. No shared
//! state, wall-clock thresholds, external services or real credentials.
use octipus_agent::handoff::StructuredHandoff;
use octipus_agent::pipeline_stops::{
    StageCounters, decision_declined, pending_decision, pipeline_budget, reply_answer,
    stage_environment_reason, stage_policy_repair_reason,
};
use octipus_agent::pipeline_walk::{NodeRow, PlanItem};
use serde_json::{Value, json};

fn item(id: &str, status: &str) -> PlanItem {
    PlanItem {
        id: id.into(),
        ordinal: 0,
        title: "User decision: test choice".into(),
        detail: None,
        acceptance: vec![],
        status: status.into(),
        completed: status == "done",
    }
}

fn node(tokens_used: i64) -> NodeRow {
    NodeRow {
        id: String::new(),
        node_key: String::new(),
        kind: "step".into(),
        name: String::new(),
        role: String::new(),
        requires_approval: false,
        ordinal: 0,
        visits: 0,
        tokens_used,
        max_tokens: None,
    }
}

#[test]
fn budget_warning_and_exhaustion_are_inclusive_at_their_boundaries() {
    for (spent, warning, exhausted) in [
        (799, false, false),
        (800, true, false),
        (999, true, false),
        (1000, true, true),
        (1001, true, true),
    ] {
        let b = pipeline_budget(&json!({"tokenBudget": 1000}), &[node(spent)], &[], 0);
        assert_eq!(b["warning"], warning, "spent={spent}");
        assert_eq!(b["exhausted"], exhausted, "spent={spent}");
        assert_eq!(b["spent"], spent);
    }
}

#[test]
fn projection_uses_only_completed_item_evidence_and_rounds_up() {
    let items = [
        item("a", "done"),
        item("b", "done"),
        item("missing", "done"),
        item("skip", "skipped"),
        item("next", "pending"),
    ];
    let meta = json!({"tokenBudget": 100, "tokensByItem": {"a": 10, "b": 11, "skip": 9999}});
    let b = pipeline_budget(&meta, &[node(89)], &items, 0);
    assert_eq!(b["remainingItems"], 1);
    assert_eq!(b["projectedRemainingTokens"], 11);
    assert_eq!(b["projectionBasis"], "2 completed items in this run");
    assert_eq!(b["projectionExceedsPool"], false, "exact fit must not ask");
    let over = pipeline_budget(&meta, &[node(90)], &items, 0);
    assert_eq!(over["projectionExceedsPool"], true);
}

#[test]
fn disabled_pool_and_missing_evidence_do_not_invent_a_projection() {
    for pool in [0, -1] {
        let b = pipeline_budget(
            &json!({"tokenBudget": pool}),
            &[node(1000)],
            &[item("a", "pending")],
            1,
        );
        assert_eq!(b["percent"], Value::Null);
        assert_eq!(b["projectedRemainingTokens"], Value::Null);
        for flag in ["warning", "exhausted", "projectionExceedsPool"] {
            assert_eq!(b[flag], false, "{flag}");
        }
    }
    assert_eq!(pipeline_budget(&json!({}), &[], &[], 123)["pool"], 123);
    assert_eq!(
        pipeline_budget(&json!({"tokenBudget": "invalid"}), &[], &[], 123)["pool"],
        123
    );
}

#[test]
fn free_text_decisions_require_an_answer_even_with_approval() {
    for response in [
        None,
        Some(""),
        Some(" \t\n"),
        Some("\u{feff}approve\u{a0}"),
        Some("APPROVED"),
        Some("Not Now"),
        Some("defer"),
        Some("cancel"),
    ] {
        assert!(decision_declined(true, response, false), "{response:?}");
    }
    assert!(!decision_declined(true, Some("approve"), true));
    assert!(!decision_declined(true, Some("blue"), false));
    assert!(decision_declined(false, Some("blue"), true));
}

#[test]
fn reply_words_do_not_match_longer_identifiers() {
    for text in [
        "yesterday",
        "notebook",
        "approvedness",
        "nopeish",
        "",
        " \n",
    ] {
        assert_eq!(reply_answer(text), None, "{text:?}");
    }
    assert_eq!(reply_answer("\u{feff}Go ahead!!\u{a0}"), Some(true));
    assert_eq!(reply_answer("no, keep paused."), Some(false));
}

#[test]
fn inference_excludes_own_and_settled_items_and_preserves_input_order() {
    let items = [
        item("11111111-own", "running"),
        item("22222222-done", "done"),
        item("33333333-skip", "skipped"),
        item("44444444-open", "pending"),
    ];
    let h = StructuredHandoff {
        open_questions: vec![
            "user decision 11111111".into(),
            "user decision 22222222".into(),
            "user decision 33333333".into(),
            "user decision 44444444".into(),
        ],
        ..StructuredHandoff::default()
    };
    let found = pending_decision(Some(&h), &items, Some("11111111-own"));
    assert_eq!(found.map(|d| d.item_id), Some("44444444-open".into()));
    assert_eq!(pending_decision(None, &items, None), None);
}

#[test]
fn explicit_policy_reason_wins_and_refusals_do_not_become_a_new_question() {
    let mut h = StructuredHandoff {
        blocked_on_policy: Some("repair configured binding".into()),
        ..StructuredHandoff::default()
    };
    let c = StageCounters {
        policy_refusals: vec!["refusal one".into(), "refusal two".into()],
        ..StageCounters::default()
    };
    assert_eq!(
        stage_policy_repair_reason(Some(&h), &c).as_deref(),
        Some("repair configured binding")
    );
    h.blocked_on_policy = None;
    // Refusals alone carry no structured policy-repair request.
    assert_eq!(stage_policy_repair_reason(Some(&h), &c), None);
    assert_eq!(stage_policy_repair_reason(None, &c), None);
}

#[test]
fn environment_classifier_caps_utf16_tail_and_rejects_near_misses() {
    let tail = "🦞".repeat(2000);
    let text = format!("ENVIRONMENT BLOCKED: missing service\n{tail}");
    assert_eq!(
        stage_environment_reason(&text).as_deref(),
        Some(tail.as_str())
    );
    for text in [
        "cargo test failed",
        "connection refused localhost:54320",
        "docker: permission denied",
        "",
    ] {
        assert_eq!(stage_environment_reason(text), None, "{text:?}");
    }
}

#[test]
fn benchmark_isolated_budget_and_decision_checks_without_a_timing_gate() {
    let started = std::time::Instant::now();
    for _ in 0..10_000 {
        let b = pipeline_budget(&json!({"tokenBudget": 1000}), &[node(800)], &[], 0);
        assert_eq!(b["warning"], true);
        assert!(decision_declined(true, Some("approve"), false));
        std::hint::black_box(b);
    }
    eprintln!(
        "10,000 isolated budget/decision checks: {:?}",
        started.elapsed()
    );
}
