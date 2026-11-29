//! Checkpoint and retry boundaries without a database or shared mutable state.
#![allow(clippy::unwrap_used)]

use octipus_agent::pipeline_walk::{
    Verdict, WalkState, expand_prompt_template, pool_exhausted_summary,
};
use serde_json::json;

#[test]
fn checkpoint_filters_invalid_counters_without_losing_valid_entries() {
    let state = WalkState::hydrate(&json!({
        "cursor": "n2",
        "steps": 4_294_967_295_u64,
        "traversals": {"valid": 4_294_967_295_u64, "negative": -1, "overflow": 4_294_967_296_u64, "fraction": 1.5, "string": "2"},
        "contractRetries": {"item:n2": 2, "bad": null},
        "pipelineSources": ["stage one", 12, null, "stage two"],
        "attemptId": "",
        "previousOutput": false
    })).unwrap();
    assert_eq!(state.steps, u32::MAX);
    assert_eq!(state.traversals.len(), 1);
    assert_eq!(state.traversals["valid"], u32::MAX);
    assert_eq!(state.contract_retries.len(), 1);
    assert_eq!(state.contract_retries["item:n2"], 2);
    assert_eq!(state.pipeline_sources, ["stage one", "stage two"]);
    assert_eq!(state.attempt_id, None);
    assert_eq!(state.previous_output, "");
    assert_eq!(WalkState::hydrate(&state.to_json()), Some(state));
}

#[test]
fn checkpoint_rejects_unreadable_identity_and_handoffs() {
    for raw in [
        json!(null),
        json!([]),
        json!({}),
        json!({"cursor": 1}),
        json!({"cursor": ""}),
        json!({"cursor": "n0", "handoffChain": [null]}),
        json!({"cursor": "n0", "handoffChain": [{"timestamp": 1}]}),
        json!({"cursor": "n0", "handoffChain": [{"timestamp": "2026-13-01T00:00:00Z"}]}),
    ] {
        assert!(WalkState::hydrate(&raw).is_none(), "accepted {raw}");
    }
    let overflow =
        WalkState::hydrate(&json!({"cursor": "n0", "steps": 4_294_967_296_u64})).unwrap();
    assert_eq!(overflow.steps, 0);
}

#[test]
fn only_report_and_unparseable_audit_failures_use_repair_budget() {
    for (reason, repair) in [
        ("unparseable", true),
        ("report", true),
        ("evidence", false),
        ("", false),
    ] {
        let mut verdict = Verdict {
            audit_gate_failed: true,
            audit_gate_reason: Some(reason.into()),
            ..Verdict::default()
        };
        assert_eq!(verdict.is_repair(), repair, "{reason}");
        verdict.audit_gate_failed = false;
        assert!(!verdict.is_repair(), "{reason}");
    }
    assert!(
        !Verdict {
            audit_gate_failed: true,
            ..Verdict::default()
        }
        .is_repair()
    );
}

#[test]
fn token_pool_stops_at_exact_boundary_and_zero_disables_it() {
    for pool in [i64::MIN, -1, 0] {
        assert!(pool_exhausted_summary(pool, i64::MAX, "QA").is_none());
    }
    assert!(pool_exhausted_summary(1, 0, "QA").is_none());
    assert!(pool_exhausted_summary(1, 1, "QA").is_some());
    assert!(pool_exhausted_summary(i64::MAX, i64::MAX - 1, "QA").is_none());
    assert!(
        pool_exhausted_summary(i64::MAX, i64::MAX, "QA")
            .unwrap()
            .contains("9,223,372,036,854,775,807-token pool")
    );
}

#[test]
fn prompt_values_are_literal_and_replacements_follow_variable_order() {
    let vars = [
        ("description", "{{param.x}} $& $1 \\ 😀"),
        ("param.x", "chosen"),
    ];
    assert_eq!(
        expand_prompt_template("{{ description }} / {{unknown}} / {{param.x}}", &vars),
        "chosen $& $1 \\ 😀 / {{unknown}} / chosen"
    );
    assert_eq!(expand_prompt_template("{{x}}", &[("x", "{{x}}")]), "{{x}}");
    assert_eq!(expand_prompt_template("{{x}} {{", &[("x", "")]), " {{");
}

#[test]
#[ignore = "manual checkpoint serialization benchmark; no wall-clock pass threshold"]
fn checkpoint_round_trip_benchmark() {
    let raw = json!({
        "cursor": "qa", "steps": 499,
        "traversals": {"qa->implement:qa_fail": 2},
        "previousOutput": "evidence".repeat(1000),
        "handoffChain": [{"timestamp": "2026-11-29T00:00:00Z", "completedWork": "done"}],
        "currentItemId": "item-two", "attemptId": "attempt"
    });
    let start = std::time::Instant::now();
    for _ in 0..10_000 {
        let state = WalkState::hydrate(std::hint::black_box(&raw)).unwrap();
        std::hint::black_box(state.to_json());
    }
    println!(
        "10000 checkpoint hydrate/serialize round trips: {:?}",
        start.elapsed()
    );
}
