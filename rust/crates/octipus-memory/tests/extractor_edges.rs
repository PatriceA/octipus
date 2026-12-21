//! Extractor boundary contracts without a provider, clock, or database.

use std::cell::Cell;

use octipus_memory::extractor::{
    OwnerTurn, build_extractor_payload, extract_facts, looks_worth_extracting,
    parse_extractor_response,
};
use serde_json::json;

fn owner() -> Vec<OwnerTurn> {
    vec![
        OwnerTurn {
            id: "first".into(),
            content: "thanks".into(),
        },
        OwnerTurn {
            id: "second".into(),
            content: "I prefer tabs over spaces".into(),
        },
    ]
}

#[test]
fn heuristic_counts_utf16_and_requires_a_whole_first_person_word() {
    assert!(!looks_worth_extracting("I 123456789"));
    assert!(looks_worth_extracting("I 1234567890"));
    assert!(!looks_worth_extracting("I 😀😀😀😀x"));
    assert!(looks_worth_extracting("I 😀😀😀😀😀"));
    assert!(!looks_worth_extracting("time and mime belong here"));
}

#[test]
fn parser_rejects_malformed_shapes_and_confidence_below_boundary() {
    for raw in [
        "{",
        "null",
        "[]",
        "{}",
        "{\"facts\":null}",
        "{\"facts\":{}}",
    ] {
        assert!(
            parse_extractor_response(raw, &[], 0, |_| None).is_empty(),
            "{raw}"
        );
    }
    let raw = json!({"facts": [
        null, 1, {},
        {"fact_type": 3, "content": "bad type", "confidence": 1},
        {"fact_type": "profile", "content": null, "confidence": 1},
        {"fact_type": "profile", "content": "missing confidence"},
        {"fact_type": "profile", "content": "string confidence", "confidence": "1"},
        {"fact_type": "profile", "content": "below", "confidence": 0.499_999},
        {"fact_type": "profile", "content": " boundary ", "confidence": 0.5}
    ]})
    .to_string();
    let facts = parse_extractor_response(&raw, &[], 0, |_| None);
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].content, "boundary");
    assert_eq!(facts[0].confidence.to_bits(), 0.5_f64.to_bits());
}

#[test]
fn expiry_is_exclusive_at_now_and_invalid_dates_remain_unset() {
    let facts = ["past", "now", "future", "invalid"].map(|expires| {
        json!({
            "fact_type": "workflow_note", "content": expires, "confidence": 1, "expires": expires
        })
    });
    let raw = json!({"facts": facts}).to_string();
    let got = parse_extractor_response(&raw, &[], 100, |s| match s {
        "past" => Some(99),
        "now" => Some(100),
        "future" => Some(101),
        _ => None,
    });
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].content, "future");
    assert_eq!(got[0].expires_at, Some(101));
    assert_eq!(got[1].content, "invalid");
    assert_eq!(got[1].expires_at, None);
}

#[test]
fn payload_truncates_each_owner_message_by_utf16_units() {
    let turns = [
        OwnerTurn {
            id: "a".into(),
            content: format!("{}HIDDEN", "😀".repeat(1000)),
        },
        OwnerTurn {
            id: "b".into(),
            content: "I prefer tabs over spaces".into(),
        },
    ];
    let payload = build_extractor_payload(&turns, &[], "2026-12-01", "Europe/Berlin");
    assert!(!payload.contains("REFERENCE ONLY"));
    assert!(!payload.contains("HIDDEN"));
    assert!(payload.ends_with("\n[m2] I prefer tabs over spaces"));
    assert_eq!(payload.matches('😀').count(), 1000);
}

#[tokio::test]
async fn successful_call_keeps_all_owner_ids_in_original_order() {
    let parsed = Cell::new(false);
    let facts = extract_facts(
        &owner(),
        || "payload".into(),
        || async { Some("background".into()) },
        |model, payload| async move {
            assert_eq!(model, "background");
            assert_eq!(payload, "payload");
            Ok::<_, String>(
                json!({"facts":[{
                    "fact_type":"preference", "content":"The user prefers tabs.",
                    "confidence":1, "m":[2], "quote":"I prefer tabs over spaces"
                }]})
                .to_string(),
            )
        },
        |raw, ids| {
            assert!(!parsed.replace(true));
            assert_eq!(ids, &["first", "second"]);
            parse_extractor_response(raw, ids, 0, |_| None)
        },
    )
    .await;
    assert!(parsed.get());
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].source_message_ids, ["second"]);
}

#[tokio::test]
async fn failed_completion_never_parses() {
    let facts = extract_facts(
        &owner(),
        || "payload".into(),
        || async { Some("background".into()) },
        |_, _| async { Err::<String, _>("provider unavailable") },
        |_, _| panic!("failed completion must not parse"),
    )
    .await;
    assert!(facts.is_empty());
}

#[tokio::test]
async fn absent_model_never_builds_payload_or_completes() {
    let facts = extract_facts(
        &owner(),
        || panic!("absent model must not build payload"),
        || async { None },
        |_, _| -> std::future::Ready<Result<String, String>> {
            panic!("absent model must not complete")
        },
        |_, _| panic!("absent model must not parse"),
    )
    .await;
    assert!(facts.is_empty());
}

#[tokio::test]
async fn empty_owner_batch_skips_every_callback() {
    let facts = extract_facts(
        &[],
        || panic!("empty batch must not build payload"),
        || -> std::future::Ready<Option<String>> { panic!("empty batch must not resolve model") },
        |_, _| -> std::future::Ready<Result<String, String>> {
            panic!("empty batch must not complete")
        },
        |_, _| panic!("empty batch must not parse"),
    )
    .await;
    assert!(facts.is_empty());
}

#[test]
fn benchmark_extractor_contract_without_timing_threshold() {
    let raw = json!({"facts":[{
        "fact_type":"preference", "content":"The user prefers tabs.", "confidence":1, "m":[2]
    }]})
    .to_string();
    let ids = vec!["first".into(), "second".into()];
    let started = std::time::Instant::now();
    for _ in 0..1000 {
        let payload = build_extractor_payload(&owner(), &[], "2026-12-01", "UTC");
        assert!(payload.contains("[m2] I prefer tabs over spaces"));
        let facts = parse_extractor_response(&raw, &ids, 0, |_| None);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].source_message_ids, ["second"]);
    }
    eprintln!(
        "1000 extractor payload/parse operations: {:?} (observational)",
        started.elapsed()
    );
}
