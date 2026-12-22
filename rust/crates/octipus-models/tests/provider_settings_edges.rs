//! Boundary checks for model settings. No network, environment or shared state.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::hint::black_box;
use std::time::Instant;

use octipus_models::{
    CachePolicy, ProviderSettings, Request, apply_provider_settings, strict_schema,
};
use serde_json::json;

#[test]
fn strict_schema_rejects_invalid_nested_shapes() {
    let cases = [
        (json!(null), false),
        (json!([]), false),
        (json!({"type": []}), false),
        (json!({"type": ["string", "invalid"]}), false),
        (json!({"enum": []}), false),
        (json!({"enum": [{}]}), false),
        (json!({"anyOf": []}), false),
        (json!({"anyOf": [{"type": "string"}, {}]}), false),
        (json!({"type": "array", "items": {"type": "string"}}), true),
        (
            json!({"type": "string", "items": {"type": "string"}}),
            false,
        ),
        (json!({"type": ["string", "null"]}), true),
        (
            json!({"type": "object", "properties": {}, "required": [], "additionalProperties": false}),
            true,
        ),
        (
            json!({"type": "object", "properties": {}, "required": ["absent"], "additionalProperties": false}),
            false,
        ),
        (
            json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": [1], "additionalProperties": false}),
            false,
        ),
        (
            json!({"type": "object", "properties": {"x": {}}, "required": ["x"], "additionalProperties": false}),
            false,
        ),
    ];
    for (schema, expected) in cases {
        assert_eq!(strict_schema(&schema), expected, "{schema}");
    }
}

#[test]
fn metadata_ignores_absent_and_invalid_settings() {
    for metadata in [
        json!(null),
        json!({}),
        json!({"providerSettings": []}),
        json!({"providerSettings": false}),
    ] {
        assert_eq!(ProviderSettings::from_metadata(&metadata), None);
    }
    let settings = ProviderSettings::from_metadata(&json!({
        "providerSettings": {
            "reasoningEffort": "", "thinkingBudget": 0, "strictTools": "true",
            "cachePolicy": "invalid", "cachedContent": ""
        }
    }))
    .unwrap();
    assert_eq!(settings, ProviderSettings::default());
}

#[test]
fn request_policy_overrides_model_policy_without_mutating_request() {
    let req = Request {
        model: "gpt-5.6".into(),
        cache_policy: Some(CachePolicy::Off),
        ..Request::default()
    };
    let settings = ProviderSettings {
        cache_policy: Some(CachePolicy::Session),
        ..ProviderSettings::default()
    };
    let out = apply_provider_settings(&req, "openai", Some(&settings), true).unwrap();
    assert_eq!(out.cache_policy, Some(CachePolicy::Off));
    assert!(out.extra_body.is_empty());
    assert!(req.extra_body.is_empty());
}

#[test]
fn thinking_budget_boundary_and_adaptive_precedence() {
    let req = Request {
        model: "claude-sonnet-4-6".into(),
        max_tokens: Some(1000),
        ..Request::default()
    };
    for (budget, accepted) in [(999.0, true), (1000.0, false), (1001.0, false)] {
        let settings = ProviderSettings {
            thinking_budget: Some(budget),
            ..ProviderSettings::default()
        };
        let out = apply_provider_settings(&req, "anthropic", Some(&settings), true);
        assert_eq!(out.is_ok(), accepted, "budget {budget}");
        if !accepted {
            assert_eq!(
                out.unwrap_err(),
                "Thinking budget must be smaller than max output tokens"
            );
        }
    }
    let settings = ProviderSettings {
        reasoning_effort: Some("high".into()),
        thinking_budget: Some(2000.0),
        ..ProviderSettings::default()
    };
    let out = apply_provider_settings(&req, "anthropic", Some(&settings), true).unwrap();
    assert_eq!(out.extra_body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(out.extra_body["output_config"]["effort"], "high");
    assert!(req.extra_body.is_empty());
}

#[test]
fn provider_settings_microbenchmark() {
    // Informational benchmark: no machine-dependent latency assertion.
    let req = Request {
        model: "gpt-5.6".into(),
        cache_policy: Some(CachePolicy::Session),
        ..Request::default()
    };
    let start = Instant::now();
    for _ in 0..10_000 {
        let out = apply_provider_settings(black_box(&req), "openai", None, true).unwrap();
        assert_eq!(out.extra_body["prompt_cache_options"]["ttl"], "12h");
        black_box(out);
    }
    eprintln!(
        "apply_provider_settings: 10000 iterations in {:?}",
        start.elapsed()
    );
}
