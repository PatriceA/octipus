//! The error mapping table: every classification rule, its edge cases and
//! precedence, checked against the expected reason and against Node's
//! `classifyError` (tests/classification-peer.ts). Needs the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::Path;
use std::process::Command;

use octipus_core::classification::parse_retry_after;
use octipus_core::{FailoverReason as F, RawError, classify};
use serde_json::{Value, json};

/// (message, code, status, retry-after header, expected reason)
type Vector = (
    &'static str,
    &'static str,
    Option<u16>,
    Option<&'static str>,
    F,
);

const TABLE: &[Vector] = &[
    // subscription exhaustion vs capacity, before any status rule
    (
        "You've hit your usage limit for today",
        "",
        Some(429),
        None,
        F::QuotaExhausted,
    ),
    (
        "Selected model is at capacity",
        "",
        None,
        None,
        F::ProviderDown,
    ),
    ("Reconnecting...", "", None, None, F::ProviderDown),
    (
        "429 You exceeded your current quota",
        "insufficient_quota",
        Some(429),
        None,
        F::QuotaExhausted,
    ),
    (
        "billing",
        "billing_hard_limit_reached",
        None,
        None,
        F::QuotaExhausted,
    ),
    // rate limit
    ("429 scripted error", "", Some(429), Some("7"), F::RateLimit),
    (
        "slow down",
        "rate_limit_exceeded",
        None,
        Some("1.5"),
        F::RateLimit,
    ),
    ("Too Many Requests", "", None, None, F::RateLimit),
    ("TPM exceeded for org", "", None, None, F::RateLimit),
    // auth
    ("401 scripted error", "", Some(401), None, F::AuthFailed),
    ("403 nope", "", Some(403), None, F::AuthFailed),
    ("bad key", "invalid_api_key", None, None, F::AuthFailed),
    (
        "Incorrect API key provided: sk-...; api key is invalid",
        "",
        None,
        None,
        F::AuthFailed,
    ),
    // context
    (
        "This model's maximum context length is 8192 tokens",
        "",
        Some(400),
        None,
        F::ContextTooBig,
    ),
    (
        "too long",
        "context_length_exceeded",
        Some(400),
        None,
        F::ContextTooBig,
    ),
    (
        "prompt is too long: 210000 tokens > 200000 maximum",
        "",
        Some(400),
        None,
        F::ContextTooBig,
    ),
    // quota
    (
        "402 payment required",
        "",
        Some(402),
        None,
        F::QuotaExhausted,
    ),
    ("RESOURCE_EXHAUSTED", "", None, None, F::QuotaExhausted),
    (
        "Insufficient credits remaining: credit exhausted",
        "",
        None,
        None,
        F::QuotaExhausted,
    ),
    // tool calls
    (
        "Tool call arguments are malformed",
        "",
        None,
        None,
        F::ToolCallInvalid,
    ),
    ("x", "tool_use_failed", Some(400), None, F::ToolCallInvalid),
    (
        "Value looks like object, but can't find closing '}' symbol",
        "",
        Some(400),
        None,
        F::ToolCallInvalid,
    ),
    (
        "XML syntax error on line 1: element <x> closed by </y>",
        "",
        Some(400),
        None,
        F::ToolCallInvalid,
    ),
    ("value looks like object", "", None, None, F::Unknown),
    // cancellation precedes the timeout rule
    (
        "The operation was aborted",
        "",
        None,
        None,
        F::CascadedCancellation,
    ),
    ("x", "ABORT_ERR", None, None, F::CascadedCancellation),
    (
        "child agent timed out after 600s",
        "",
        None,
        None,
        F::ChildTimeout,
    ),
    // unreachable vs transient network
    (
        "connect ECONNREFUSED 127.0.0.1:11434",
        "ECONNREFUSED",
        None,
        None,
        F::EndpointUnreachable,
    ),
    (
        "getaddrinfo ENOTFOUND ollama",
        "",
        None,
        None,
        F::EndpointUnreachable,
    ),
    (
        "Connection error.",
        "ENOTFOUND",
        None,
        None,
        F::EndpointUnreachable,
    ),
    ("", "ECONNREFUSED", None, None, F::EndpointUnreachable),
    (
        "getaddrinfo EAI_AGAIN ollama ENOTFOUND",
        "EAI_AGAIN",
        None,
        None,
        F::NetworkTimeout,
    ),
    (
        "socket hang up",
        "ECONNRESET",
        None,
        None,
        F::NetworkTimeout,
    ),
    ("Request timed out.", "", None, None, F::NetworkTimeout),
    ("fetch failed", "", None, None, F::NetworkTimeout),
    // provider down vs proxied 4xx
    ("500 scripted error", "", Some(500), None, F::ProviderDown),
    ("503", "", Some(503), None, F::ProviderDown),
    (
        "Upstream error: bad request",
        "",
        Some(400),
        None,
        F::AbortFatal,
    ),
    (
        "Upstream error from provider",
        "",
        None,
        None,
        F::ProviderDown,
    ),
    ("Overloaded", "", None, None, F::ProviderDown),
    // policy, internal
    (
        "Output blocked by content filter",
        "",
        None,
        None,
        F::PermissionDenied,
    ),
    ("x", "permission_denied", None, None, F::PermissionDenied),
    ("Budget exceeded for run", "", None, None, F::BudgetExceeded),
    (
        "duplicate spawn of agent",
        "",
        None,
        None,
        F::DuplicateSpawn,
    ),
    ("semaphore full", "", None, None, F::ConcurrencyLimit),
    ("cache hit", "", None, None, F::CacheHit),
    // invalid response
    (
        "Provider returned empty response (no choices) for model m",
        "",
        None,
        None,
        F::InvalidResponse,
    ),
    (
        "Unexpected end of JSON input",
        "",
        None,
        None,
        F::InvalidResponse,
    ),
    (
        "Unexpected token '<', \"<html>\" is not valid JSON",
        "",
        None,
        None,
        F::InvalidResponse,
    ),
    // fallbacks
    ("400 scripted error", "", Some(400), None, F::AbortFatal),
    (
        "404 model not found",
        "",
        Some(404),
        Some("Wed, 21 Oct 2015 07:28:00 GMT"),
        F::AbortFatal,
    ),
    ("something odd", "", None, None, F::Unknown),
    ("", "", None, None, F::Unknown),
];

fn rust_side() -> Vec<Value> {
    TABLE
        .iter()
        .map(|&(message, code, status, retry, _)| {
            let c = classify(
                &RawError {
                    message: message.into(),
                    code: code.into(),
                    status,
                    retry_after_ms: retry.and_then(parse_retry_after),
                },
                None,
            );
            json!({ "reason": c.reason.as_str(), "recovery": c.recovery.as_str(), "message": c.message, "retryAfterMs": c.retry_after_ms })
        })
        .collect()
}

#[test]
fn table_hits_the_intended_rule() {
    for ((message, code, status, _, expected), got) in TABLE.iter().zip(rust_side()) {
        assert_eq!(
            got["reason"],
            expected.as_str(),
            "{message:?} code={code:?} status={status:?}"
        );
    }
}

#[test]
fn retry_after_reads_like_node() {
    assert_eq!(parse_retry_after("7"), Some(7000));
    assert_eq!(parse_retry_after(" 1.5"), Some(1500));
    assert_eq!(parse_retry_after("-3"), Some(0));
    assert_eq!(parse_retry_after("10abc"), Some(10_000));
    assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    assert_eq!(parse_retry_after(""), None);
}

#[test]
fn table_matches_node() {
    let root = node_reference();
    let vectors: Vec<Value> = TABLE
        .iter()
        .map(|&(message, code, status, retry, _)| json!({ "message": message, "code": code, "status": status, "retryAfter": retry }))
        .collect();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/classification-peer.ts"),
        ))
        .arg(Value::Array(vectors).to_string())
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .output()
        .expect("the repository's node_modules (tsx) is required");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let node: Vec<Value> =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap()).unwrap();
    for (i, (rust, node)) in rust_side().iter().zip(&node).enumerate() {
        assert_eq!(rust, node, "vector {i}: {:?}", TABLE[i].0);
    }
    assert_eq!(node.len(), TABLE.len());
}
