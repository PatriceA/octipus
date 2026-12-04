//! Boundary checks for the decision effect and verdict-to-ledger integration.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use octipus_agent::qa_gate::{
    GateScope, QaAttempt, attempt_from_verdict, describe_best_attempt, gate_qa_verdict,
};
use serde_json::json;

fn pass() -> String {
    json!({
        "passed": true, "issues": [], "feedback": "Implementation checked",
        "whatIDidNotCheck": ["load"], "confidence": "high"
    })
    .to_string()
}

#[tokio::test]
async fn decision_threshold_is_strict_and_records_real_failure() {
    for (probability, passed) in [
        (None, true),
        (Some(0.0), false),
        (Some(0.5 - f64::EPSILON), false),
        (Some(0.5), true),
        (Some(1.0), true),
    ] {
        let calls = AtomicUsize::new(0);
        let at = GateScope {
            check_scope: Some("item:boundary:node:qa".into()),
            repair_attempt: Some(2),
        };
        let result = gate_qa_verdict(&pass(), &[], &[], &at, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move { probability }
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(result.verdict.passed, passed, "{probability:?}");
        assert_eq!(result.evidence[0].kind, "qa_verdict");
        assert_eq!(result.evidence[0].passed, passed);
        assert_eq!(
            result.evidence[0].detail["checkScope"],
            "item:boundary:node:qa"
        );
        if passed {
            assert_eq!(result.evidence.len(), 2);
            assert_eq!(result.evidence[1].detail["repairAttempt"], 2);
        } else {
            assert_eq!(result.evidence.len(), 1);
            assert_eq!(result.verdict.audit_gate_failed, None);
            assert_eq!(result.verdict.issues.len(), 1);
        }
    }
}

#[tokio::test]
async fn failed_and_unparseable_reports_never_call_decision_effect() {
    for report in [
        "",
        "Nothing to report yet.",
        r#"{"passed":false,"issues":["broken"],"feedback":"no"}"#,
    ] {
        let result = gate_qa_verdict(report, &[], &[], &GateScope::default(), |_| async {
            panic!("a failing or unreadable report must not ask the decision model")
        })
        .await;
        assert!(!result.verdict.passed);
        assert_eq!(result.evidence.len(), 1);
        assert!(!result.evidence[0].passed);
    }
}

#[tokio::test]
async fn decision_receives_last_twelve_thousand_utf16_units() {
    let tail = format!("{}\n{}", "😀".repeat(100), pass());
    let report = format!("prefix that must be omitted\n{}{tail}", "x".repeat(13_000));
    let result = gate_qa_verdict(&report, &[], &[], &GateScope::default(), |input| {
        // Cut inside ASCII; supplementary scalars in the tail still count twice.
        assert!(!input.contains("prefix that must be omitted"));
        assert!(input.ends_with(&pass()));
        assert_eq!(input.encode_utf16().count(), 12_000);
        async { None }
    })
    .await;
    assert!(result.verdict.passed);
}

#[tokio::test]
async fn explicit_unmet_criterion_is_failure_and_not_double_counted_in_ledger() {
    let report = json!({
        "passed": true, "issues": ["independent bug"],
        "feedback": "Implementation checked", "confidence": "high",
        "whatIDidNotCheck": ["load"],
        "criteria": [
            {"criterion": "#2", "met": false, "evidence": "79 percent"},
            {"criterion": "#1", "met": true, "evidence": "cargo test exit 0"}
        ]
    })
    .to_string();
    let acceptance = vec!["Tests pass".into(), "Coverage is 80 percent".into()];
    let result = gate_qa_verdict(
        &report,
        &[],
        &acceptance,
        &GateScope::default(),
        |_| async { None },
    )
    .await;
    assert!(!result.verdict.passed);
    assert_eq!(result.verdict.audit_gate_failed, None);
    assert_eq!(result.evidence.len(), 1);
    assert_eq!(result.evidence[0].kind, "qa_verdict");
    assert_eq!(
        result.verdict.issues,
        [
            "independent bug",
            "Acceptance criterion not met: Coverage is 80 percent"
        ]
    );
    let entry = attempt_from_verdict(&result.verdict, &acceptance, 3, Some("abc1234".into()));
    assert_eq!(
        (entry.criteria_met, entry.criteria_total, entry.issues),
        (1, 2, 1)
    );
    assert_eq!(entry.head.as_deref(), Some("abc1234"));
    assert_eq!(entry.attempt, 3);
}

fn attempt(n: u32, passed: bool, met: usize, issues: usize) -> QaAttempt {
    QaAttempt {
        attempt: n,
        passed,
        criteria_met: met,
        criteria_total: 4,
        issues,
        head: Some(format!("head{n}")),
    }
}

#[test]
fn ledger_ties_choose_latest_without_mutating_history() {
    let history = vec![attempt(1, false, 3, 1), attempt(2, false, 3, 1)];
    let saved = history.clone();
    assert_eq!(describe_best_attempt(&history), "");
    assert_eq!(history, saved);
    assert_eq!(describe_best_attempt(&[]), "");
    assert!(
        describe_best_attempt(&[attempt(1, true, 0, 9), attempt(2, false, 4, 0)])
            .starts_with("Best attempt so far was #1 (commit head1)")
    );
    assert!(
        describe_best_attempt(&[attempt(1, false, 3, 1), attempt(2, false, 3, 2)])
            .starts_with("Best attempt so far was #1 (commit head1)")
    );
}

#[tokio::test]
async fn benchmark_one_thousand_isolated_gate_and_ledger_calls() {
    let report = pass();
    let started = Instant::now();
    for n in 1..=1000 {
        let result =
            gate_qa_verdict(&report, &[], &[], &GateScope::default(), |_| async { None }).await;
        assert!(result.verdict.passed);
        let entry = attempt_from_verdict(&result.verdict, &[], n, None);
        assert_eq!(entry.attempt, n);
        assert_eq!(describe_best_attempt(&[entry]), "");
    }
    eprintln!(
        "1000 isolated gate/ledger calls: {:?} (observational)",
        started.elapsed()
    );
}
