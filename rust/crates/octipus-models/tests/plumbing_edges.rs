//! Edge cases of the DB-free model plumbing that the Node differential test
//! (`models_parity.rs`) does not reach: the breaker's reset-timeout boundary,
//! configurable half-open probes under contention and per-provider isolation;
//! cost validation order and `reportedCost` filtering; token budget rules and
//! the known issue-16 special-token fallback; Ollama capability probing
//! against a loopback fake server. Time comes from an injected clock; nothing
//! sleeps and nothing asserts on wall time.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::ErrorKind;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use octipus_models::{
    BreakerConfig, BreakerRegistry, CircuitState, DetectedInputs, PricingModel, UsageOptions,
    cost_entry, detect_inputs, detect_ollama_inputs, estimate_cost, estimate_tokens,
    truncate_lines_to_tokens, truncate_to_tokens, upgrade_flags,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

// ── breaker ──

const T0: i64 = 1_000_000;

fn registry(config: BreakerConfig) -> (BreakerRegistry, Arc<AtomicI64>) {
    let now = Arc::new(AtomicI64::new(T0));
    let clock = now.clone();
    (
        BreakerRegistry::new(Arc::new(move || clock.load(Ordering::SeqCst)), config),
        now,
    )
}

fn open(reg: &BreakerRegistry, provider: &str, threshold: u32) {
    for _ in 0..threshold {
        reg.record_failure(provider);
    }
    assert_eq!(reg.status(provider).state, CircuitState::Open);
}

#[test]
fn breaker_reset_timeout_boundary_one_ms_before_and_at() {
    let (reg, now) = registry(BreakerConfig::default());
    open(&reg, "p", 5);

    now.store(T0 + 29_999, Ordering::SeqCst);
    let err = reg.check_allowed("p").unwrap_err();
    assert_eq!(err.next_retry_at, T0 + 30_000);
    assert_eq!(err.retry_in_s, 1, "1 ms left rounds up to a second");
    assert_eq!(reg.status("p").state, CircuitState::Open);

    now.store(T0 + 30_000, Ordering::SeqCst);
    assert_eq!(reg.status("p").state, CircuitState::HalfOpen);
    assert_eq!(reg.status("p").next_retry_at, None);
    assert!(reg.check_allowed("p").is_ok(), "the one default probe");
    assert!(reg.check_allowed("p").is_err(), "probe budget spent");
}

#[test]
fn half_open_requests_two_admits_exactly_two_concurrent_checks() {
    const CALLERS: usize = 16;
    let config = BreakerConfig {
        half_open_requests: 2,
        failure_threshold: 3,
        reset_timeout_ms: 1_000,
        ..BreakerConfig::default()
    };
    let (reg, now) = registry(config);
    open(&reg, "p", 3);
    now.store(T0 + 1_000, Ordering::SeqCst);

    let gate = Barrier::new(CALLERS);
    let admitted = std::thread::scope(|s| {
        let handles: Vec<_> = (0..CALLERS)
            .map(|_| {
                s.spawn(|| {
                    gate.wait();
                    reg.check_allowed("p").is_ok()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|ok| *ok)
            .count()
    });
    assert_eq!(admitted, 2);
    assert_eq!(reg.status("p").state, CircuitState::HalfOpen);

    // A failed probe re-opens with a fresh openedAt; the next window grants
    // the configured two probes again.
    reg.record_failure("p");
    let s = reg.status("p");
    assert_eq!(
        (s.state, s.opened_at),
        (CircuitState::Open, Some(T0 + 1_000))
    );
    now.store(T0 + 2_000, Ordering::SeqCst);
    let probes = (0..5).filter(|_| reg.check_allowed("p").is_ok()).count();
    assert_eq!(probes, 2);
}

#[test]
fn breaker_state_does_not_leak_across_providers() {
    let (reg, now) = registry(BreakerConfig::default());
    reg.record_failure("b");
    reg.record_success("c");
    open(&reg, "a", 5);

    let b = reg.status("b");
    assert_eq!(
        (b.state, b.failures, b.successes),
        (CircuitState::Closed, 1, 0)
    );
    assert!(reg.check_allowed("b").is_ok());
    assert!(reg.check_allowed("c").is_ok());
    assert!(reg.check_allowed("a").is_err());

    // A's half-open probe does not consume b's or c's admissions.
    now.store(T0 + 30_000, Ordering::SeqCst);
    assert!(reg.check_allowed("a").is_ok());
    assert!(reg.check_allowed("a").is_err());
    for _ in 0..10 {
        assert!(reg.check_allowed("b").is_ok());
    }

    // Four more failures on b reach its own threshold, not a's count.
    for _ in 0..4 {
        reg.record_failure("b");
    }
    assert_eq!(reg.status("b").state, CircuitState::Open);
    reg.reset("b");
    assert_eq!(reg.status("b").state, CircuitState::Closed);
    assert_eq!(
        reg.status("a").state,
        CircuitState::HalfOpen,
        "reset is per provider"
    );
    let c = reg.status("c");
    assert_eq!(
        (c.state, c.failures, c.successes),
        (CircuitState::Closed, 0, 1)
    );
    let order: Vec<_> = reg.all_statuses().into_iter().map(|s| s.provider).collect();
    assert_eq!(order, ["b", "c", "a"]);
}

// ── cost ──

#[allow(clippy::needless_pass_by_value)] // call sites pass json! literals
fn model(input: f64, output: f64, pricing: Value) -> PricingModel {
    PricingModel {
        name: "m".into(),
        provider: "openai".into(),
        cost_per_input_token: input,
        cost_per_output_token: output,
        metadata: json!({ "pricing": pricing }),
    }
}

#[test]
fn estimate_cost_rejects_non_finite_and_negative_tokens() {
    let m = model(2.0, 8.0, json!({ "cacheRead": 0.5, "cacheWrite": 2.5 }));
    let ok = [1000.0, 100.0, 100.0, 100.0];
    assert!(estimate_cost(Some(&m), ok[0], ok[1], ok[2], ok[3]).is_some());
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, -0.5] {
        for slot in 0..4 {
            let mut v = ok;
            v[slot] = bad;
            assert_eq!(
                estimate_cost(Some(&m), v[0], v[1], v[2], v[3]),
                None,
                "token slot {slot} = {bad}"
            );
        }
    }
}

#[test]
fn estimate_cost_rejects_non_finite_and_negative_rates() {
    for bad in [f64::NAN, f64::INFINITY, -1.0] {
        assert_eq!(
            estimate_cost(Some(&model(bad, 1.0, json!({}))), 1.0, 1.0, 0.0, 0.0),
            None
        );
        assert_eq!(
            estimate_cost(Some(&model(1.0, bad, json!({}))), 1.0, 1.0, 0.0, 0.0),
            None
        );
    }
    // Cache rates must be finite non-negative numbers when their tokens are used.
    for rate in [
        json!(-0.1),
        json!("0.5"),
        json!(null),
        json!(true),
        json!([0.5]),
    ] {
        let m = model(
            1.0,
            1.0,
            json!({ "cacheRead": rate.clone(), "cacheWrite": rate.clone() }),
        );
        assert_eq!(
            estimate_cost(Some(&m), 10.0, 0.0, 1.0, 0.0),
            None,
            "read {rate}"
        );
        assert_eq!(
            estimate_cost(Some(&m), 10.0, 0.0, 0.0, 1.0),
            None,
            "write {rate}"
        );
        // Unused cache rates do not matter.
        assert_eq!(
            estimate_cost(Some(&m), 10.0, 0.0, 0.0, 0.0),
            Some(10.0 / 1e6)
        );
    }
}

#[test]
fn estimate_cost_cache_subset_boundary() {
    let m = model(0.0, 1.0, json!({ "cacheRead": 0.25, "cacheWrite": 1.0 }));
    // read + write == input: no fresh tokens, so a zero input rate is fine.
    assert_eq!(
        estimate_cost(Some(&m), 1000.0, 0.0, 600.0, 400.0),
        Some((600.0 * 0.25 + 400.0) / 1e6)
    );
    assert_eq!(estimate_cost(Some(&m), 1000.0, 0.0, 600.0, 401.0), None);
    assert_eq!(estimate_cost(Some(&m), 1000.0, 0.0, 1001.0, 0.0), None);
    // One fresh token with a zero input rate is unknown, not free.
    assert_eq!(estimate_cost(Some(&m), 1000.0, 0.0, 600.0, 399.0), None);
}

#[test]
fn free_model_is_checked_after_token_validation_and_before_rates() {
    let free = model(f64::NAN, -5.0, json!({ "free": true }));
    assert_eq!(
        estimate_cost(Some(&free), 10.0, 10.0, 0.0, 0.0),
        Some(0.0),
        "bad rates ignored"
    );
    assert_eq!(
        estimate_cost(Some(&free), 10.0, 0.0, 5.0, 5.0),
        Some(0.0),
        "no cache rates needed"
    );
    assert_eq!(
        estimate_cost(Some(&free), f64::NAN, 0.0, 0.0, 0.0),
        None,
        "tokens validated first"
    );
    assert_eq!(
        estimate_cost(Some(&free), 10.0, 0.0, 11.0, 0.0),
        None,
        "subset validated first"
    );
    // JavaScript truthiness of `free`.
    for falsy in [json!(0), json!(""), json!(false), json!(null)] {
        let m = model(0.0, 0.0, json!({ "free": falsy.clone() }));
        assert_eq!(
            estimate_cost(Some(&m), 1.0, 0.0, 0.0, 0.0),
            None,
            "free = {falsy}"
        );
    }
    for truthy in [json!(1), json!("yes"), json!({}), json!([])] {
        let m = model(0.0, 0.0, json!({ "free": truthy.clone() }));
        assert_eq!(
            estimate_cost(Some(&m), 1.0, 0.0, 0.0, 0.0),
            Some(0.0),
            "free = {truthy}"
        );
    }
}

fn entry(reported: Option<Value>) -> Map<String, Value> {
    let m = model(1.0, 2.0, json!({}));
    let mut stale = Map::new();
    stale.insert("reportedCost".into(), json!(9.99));
    stale.insert("caller".into(), json!("kept"));
    let row = cost_entry(
        "u",
        "m",
        1_000_000,
        0,
        Some(&m),
        UsageOptions {
            metadata: Some(stale),
            reported_cost: reported,
            ..UsageOptions::default()
        },
    );
    let mut meta = row.metadata;
    meta.insert("totalCost".into(), json!(row.total_cost));
    meta
}

#[test]
fn reported_cost_accepts_only_finite_non_negative_numbers() {
    for bad in [
        json!("0.5"),
        json!(true),
        json!(null),
        json!({ "usd": 1 }),
        json!([1]),
        json!(-0.01),
    ] {
        let meta = entry(Some(bad.clone()));
        assert!(
            !meta.contains_key("reportedCost"),
            "{bad}: stale value removed"
        );
        assert_eq!(meta["reportedCostSource"], Value::Null, "{bad}");
        assert_eq!(meta["costSource"], "estimated", "{bad}");
        assert_eq!(
            meta["totalCost"],
            json!(1.0),
            "{bad}: falls back to the estimate"
        );
        assert_eq!(meta["caller"], "kept");
    }
    let meta = entry(None);
    assert!(
        !meta.contains_key("reportedCost"),
        "absent: stale value removed"
    );

    for (good, want) in [(json!(0), 0.0), (json!(0.25), 0.25), (json!(3), 3.0)] {
        let meta = entry(Some(good.clone()));
        assert_eq!(meta["reportedCost"].as_f64(), Some(want), "{good}");
        assert_eq!(meta["reportedCostSource"], "provider response");
        assert_eq!(meta["costSource"], "reported");
        assert_eq!(meta["totalCost"], json!(want));
    }
}

// ── tokens ──

#[test]
fn token_empty_zero_and_first_line_rules() {
    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(truncate_to_tokens("", 0), "");
    assert_eq!(truncate_to_tokens("", 5), "");
    assert_eq!(truncate_to_tokens("anything at all", 0), "");

    let none: [&str; 0] = [];
    assert_eq!(truncate_lines_to_tokens(&none, 10), (vec![], false));
    // The first line survives any budget, including zero and over-budget.
    let long = "word ".repeat(200);
    let lines = [long.as_str(), "b", "c"];
    assert_eq!(
        truncate_lines_to_tokens(&lines, 0),
        (vec![long.as_str()], true)
    );
    // Empty lines cost 0 tokens plus 1 per joining newline.
    let empties = ["", "", ""];
    assert_eq!(
        truncate_lines_to_tokens(&empties, 2),
        (vec!["", "", ""], false)
    );
    assert_eq!(truncate_lines_to_tokens(&empties, 1), (vec!["", ""], true));
    let budget = estimate_tokens("alpha") + 1 + estimate_tokens("beta");
    assert_eq!(
        truncate_lines_to_tokens(&["alpha", "beta", "gamma"], budget),
        (vec!["alpha", "beta"], true)
    );
}

#[test]
fn special_token_uses_utf16_quarter_length_fallback_issue16() {
    // Known issue 16 retained: Node throws in truncateToTokens; Rust counts and
    // cuts by UTF-16 units / 4, as Node does when the encoder is unavailable.
    let text = format!("😀😀<|endoftext|>{}", "é".repeat(40));
    let units = text.encode_utf16().count();
    assert_eq!(units, 4 + 13 + 40);
    assert_ne!(units, text.len(), "UTF-16 length, not UTF-8 bytes");
    assert_eq!(estimate_tokens(&text), units.div_ceil(4));
    assert_eq!(truncate_to_tokens(&text, units.div_ceil(4)), text, "fits");

    let cut = truncate_to_tokens(&text, 6);
    // (6 - 4) * 4 = 8 UTF-16 units: two emoji and "<|en".
    assert_eq!(cut, "😀😀<|en\n…[truncated]");
    // Budgets at or below the marker's reserve keep no text.
    assert_eq!(truncate_to_tokens(&text, 4), "\n…[truncated]");
    assert_eq!(truncate_to_tokens("<|endofprompt|>", 1), "\n…[truncated]");
}

// ── Ollama capabilities ──

struct Seen {
    method: String,
    path: String,
    content_type: Option<String>,
    body: Value,
}

/// One-shot loopback server: answers one request with `status` and `body`,
/// then reports what it received.
async fn serve(status: u16, body: &'static str) -> (String, oneshot::Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        let (head, raw) = loop {
            let n = sock.read(&mut buf).await.unwrap();
            assert!(n > 0, "client closed before a full request");
            req.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&req).into_owned();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if req.len() >= end + 4 + len {
                    break (text[..end].to_owned(), req[end + 4..end + 4 + len].to_vec());
                }
            }
        };
        let mut words = head.lines().next().unwrap().split(' ');
        let seen = Seen {
            method: words.next().unwrap().to_owned(),
            path: words.next().unwrap().to_owned(),
            content_type: head.lines().find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-type:")
                    .map(|v| v.trim().to_owned())
            }),
            body: serde_json::from_slice(&raw).unwrap(),
        };
        let reply = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(reply.as_bytes()).await.unwrap();
        sock.shutdown().await.unwrap();
        let _ = tx.send(seen);
    });
    (url, rx)
}

/// One-shot loopback listener that reads a request head, then closes the
/// connection without answering. The listener stays bound until the
/// connection is accepted, so no other process can take the port meanwhile.
async fn hang_up() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).await.unwrap();
            assert!(n > 0, "client closed before a request head");
            req.extend_from_slice(&buf[..n]);
        }
        assert!(req.starts_with(b"POST /api/show "));
        drop(sock);
    });
    (url, task)
}

const TIMEOUT: Duration = Duration::from_secs(5);

fn inputs(image: bool, audio: bool, tools: Option<bool>) -> DetectedInputs {
    DetectedInputs {
        image: Some(image),
        audio: Some(audio),
        tools,
    }
}

#[tokio::test]
async fn ollama_probe_posts_model_to_api_show_with_v1_and_slashes_stripped() {
    let client = reqwest::Client::new();
    for (suffix, want_path) in [
        ("", "/api/show"),
        ("/", "/api/show"),
        ("///", "/api/show"),
        ("/v1", "/api/show"),
        ("/v1/", "/api/show"),
        ("/v1//", "/api/show"),
        ("/base/v1/", "/base/api/show"),
        ("/v1/v1/", "/v1/api/show"),
        ("/v10", "/v10/api/show"),
    ] {
        let (url, seen) = serve(200, r#"{"capabilities":["completion"]}"#).await;
        let got = detect_ollama_inputs(&client, &format!("{url}{suffix}"), "qwen3:8b", TIMEOUT)
            .await
            .unwrap();
        assert_eq!(got, Some(inputs(false, false, Some(false))));
        let seen = seen.await.unwrap();
        assert_eq!(seen.method, "POST", "{suffix}");
        assert_eq!(seen.path, want_path, "{suffix}");
        assert_eq!(seen.content_type.as_deref(), Some("application/json"));
        assert_eq!(seen.body, json!({ "model": "qwen3:8b" }));
    }
}

#[tokio::test]
async fn ollama_capabilities_shapes() {
    let client = reqwest::Client::new();
    for (body, want) in [
        (
            r#"{"capabilities":["completion","vision","audio","tools"]}"#,
            Some(inputs(true, true, Some(true))),
        ),
        (
            r#"{"capabilities":["vision",1,null,{"x":"tools"},"tools",["audio"]]}"#,
            Some(inputs(true, false, Some(true))),
        ),
        (r#"{"capabilities":[]}"#, Some(inputs(false, false, None))),
        (
            r#"{"capabilities":[1,true,null]}"#,
            Some(inputs(false, false, None)),
        ),
        (
            r#"{"capabilities":["Vision","TOOLS"]}"#,
            Some(inputs(false, false, Some(false))),
        ),
        (r#"{"capabilities":"vision"}"#, None),
        (r#"{"capabilities":{"vision":true}}"#, None),
        (r#"{"capabilities":null}"#, None),
        (r#"{"details":{}}"#, None),
        (r"[]", None),
    ] {
        let (url, seen) = serve(200, body).await;
        let got = detect_ollama_inputs(&client, &url, "m", TIMEOUT).await;
        assert_eq!(got, Ok(want), "{body}");
        seen.await.unwrap();
    }
}

#[tokio::test]
async fn ollama_probe_errors() {
    let client = reqwest::Client::new();

    let (url, seen) = serve(503, r#"{"capabilities":["vision"]}"#).await;
    let err = detect_ollama_inputs(&client, &url, "llava", TIMEOUT)
        .await
        .unwrap_err();
    assert_eq!(err, "Ollama /api/show answered 503 for llava");
    seen.await.unwrap();

    let (url, seen) = serve(200, "{not json").await;
    assert!(
        detect_ollama_inputs(&client, &url, "m", TIMEOUT)
            .await
            .is_err()
    );
    seen.await.unwrap();

    // The connection is accepted, then closed without an HTTP response.
    let (url, server) = hang_up().await;
    assert!(
        detect_ollama_inputs(&client, &url, "m", TIMEOUT)
            .await
            .is_err()
    );
    server.await.unwrap();

    // detect_inputs turns every probe failure into "no answer".
    for (status, body) in [(503, "{}"), (200, "{not json")] {
        let (url, seen) = serve(status, body).await;
        assert_eq!(
            detect_inputs(&client, "ollama", "m", Some(&url), None).await,
            None
        );
        seen.await.unwrap();
    }
    let (url, server) = hang_up().await;
    assert_eq!(
        detect_inputs(&client, "ollama", "m", Some(&url), None).await,
        None
    );
    server.await.unwrap();
}

#[tokio::test]
async fn detect_inputs_routing() {
    let client = reqwest::Client::new();

    // Ollama: an empty endpoint falls back to the install's Ollama URL.
    let (url, seen) = serve(200, r#"{"capabilities":["vision"]}"#).await;
    let d = detect_inputs(
        &client,
        "ollama",
        "llava",
        Some(""),
        Some(&format!("{url}/v1/")),
    )
    .await
    .unwrap();
    assert_eq!(
        (d.inputs, d.authoritative),
        (inputs(true, false, Some(false)), true)
    );
    assert_eq!(seen.await.unwrap().path, "/api/show");

    // An old Ollama without capabilities is no answer.
    let (url, seen) = serve(200, "{}").await;
    assert_eq!(
        detect_inputs(&client, "ollama", "m", Some(&url), None).await,
        None
    );
    seen.await.unwrap();

    assert_eq!(
        detect_inputs(&client, "ollama", "llava", None, None).await,
        None
    );
    assert_eq!(
        detect_inputs(&client, "ollama", "llava", Some(""), None).await,
        None
    );

    // Other providers: the family table, authoritative.
    let d = detect_inputs(&client, "openai", "openai/GPT-4o-mini", None, None)
        .await
        .unwrap();
    assert_eq!(d.inputs.image, Some(true));
    assert!(d.authoritative);
    let d = detect_inputs(&client, "google", "gemini-2.5-pro", None, None)
        .await
        .unwrap();
    assert_eq!((d.inputs.image, d.inputs.audio), (Some(true), Some(true)));
    assert_eq!(
        detect_inputs(&client, "openai", "text-embedding-3-small", None, None).await,
        None
    );
    assert_eq!(
        detect_inputs(&client, "custom", "unknown-model", None, None).await,
        None
    );
}

#[tokio::test]
async fn excluded_and_family_providers_send_no_http_request() {
    let client = reqwest::Client::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());

    for provider in ["openrouter", "litellm", "cli"] {
        // A vision family id that would otherwise be detected.
        assert_eq!(
            detect_inputs(&client, provider, "gpt-4o", Some(&url), Some(&url)).await,
            None,
            "{provider}"
        );
    }
    let d = detect_inputs(&client, "openai", "gpt-4o", Some(&url), Some(&url)).await;
    assert!(d.is_some());
    // Each call has returned, so a connection it made would be queued already.
    let pending = listener.accept();
    assert!(
        matches!(&pending, Err(e) if e.kind() == ErrorKind::WouldBlock),
        "unexpected connection: {pending:?}"
    );
}

#[test]
fn upgrade_flags_never_downgrade() {
    let detections = [
        None,
        Some(DetectedInputs::default()),
        Some(inputs(false, false, Some(false))),
        Some(inputs(true, false, None)),
        Some(inputs(false, true, None)),
        Some(inputs(true, true, Some(true))),
    ];
    for vision in [false, true] {
        for audio in [false, true] {
            for d in detections {
                let (v, a) = upgrade_flags(vision, audio, d);
                assert_ne!(v, Some(false), "{vision} {audio} {d:?}");
                assert_ne!(a, Some(false), "{vision} {audio} {d:?}");
                let want_v = d.is_some_and(|d| d.image == Some(true)) && !vision;
                let want_a = d.is_some_and(|d| d.audio == Some(true)) && !audio;
                assert_eq!(v, want_v.then_some(true), "{vision} {audio} {d:?}");
                assert_eq!(a, want_a.then_some(true), "{vision} {audio} {d:?}");
            }
        }
    }
}

// ── timing (informational) ──

/// Local timing sample over a fixed corpus; prints elapsed time only, no
/// threshold. Run explicitly:
/// `cargo test -p octipus-models --test it plumbing_edges:: -- --ignored --nocapture`.
#[test]
#[ignore = "informational timing of token counting, cost and breaker"]
fn timing_tokens_cost_breaker() {
    let corpus = [
        "The quick brown fox jumps over the lazy dog. ".repeat(200),
        "Größenänderung über die Straße — 日本語のテキスト 😀👍🏽 ".repeat(100),
        format!("data:{}", "aB3+/".repeat(2_000)),
        "fn main() {\r\n\tprintln!(\"hi\");\r\n}\r\n".repeat(150),
    ];
    let start = std::time::Instant::now();
    let mut tokens = 0;
    for _ in 0..20 {
        for text in &corpus {
            tokens += estimate_tokens(text);
        }
    }
    println!(
        "tokens: 80 estimate_tokens calls ({tokens} tokens) in {:?}",
        start.elapsed()
    );
    let start = std::time::Instant::now();
    let mut chars = 0;
    for _ in 0..20 {
        for text in &corpus {
            chars += truncate_to_tokens(text, 100).len();
        }
    }
    println!(
        "tokens: 80 truncate_to_tokens calls to 100 tokens ({chars} bytes kept) in {:?}",
        start.elapsed()
    );

    let m = model(3.0, 15.0, json!({ "cacheRead": 0.3, "cacheWrite": 3.75 }));
    let start = std::time::Instant::now();
    let mut total = 0.0;
    for i in 0..100_000_u32 {
        let n = f64::from(i % 5_000);
        total += estimate_cost(Some(&m), n * 4.0, n, n, n).unwrap();
    }
    println!(
        "cost: 100000 estimates (sum {total:.3}) in {:?}",
        start.elapsed()
    );

    let (reg, now) = registry(BreakerConfig::default());
    let start = std::time::Instant::now();
    for i in 0..20_000_i64 {
        // 100 ms per cycle bounds each provider's 60 s window to ~150 results.
        now.store(T0 + i * 100, Ordering::SeqCst);
        let p = ["a", "b", "c", "d"][usize::try_from(i % 4).unwrap()];
        if reg.check_allowed(p).is_ok() {
            if i % 7 == 0 {
                reg.record_failure(p);
            } else {
                reg.record_success(p);
            }
        }
    }
    println!(
        "breaker: 20000 check/record cycles over 4 providers (100 ms clock step) in {:?}",
        start.elapsed()
    );
}
