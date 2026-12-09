//! Request retries of `Provider` (Node's `fetchWithRetryAfter` and the
//! `OpenAI` SDK's `maxRetries`) and the breaker/proxy failover of
//! `complete_guarded` / `stream_guarded`, against a loopback server that
//! answers a scripted list of responses and counts requests.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use octipus_models::{
    BreakerConfig, BreakerRegistry, ChunkStream, CircuitState, ClassifiedError, Completion,
    Dialect, FailoverReason, Message, Priority, Provider, RateLimitManager, Request,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const OPENAI_OK: &str = r#"{"id":"r1","model":"m","choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const ANTHROPIC_OK: &str = r#"{"id":"r1","model":"m","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;

/// Status, extra headers and body of one scripted response.
type Answer = (u16, Vec<(&'static str, &'static str)>, &'static str);

/// Serves `script` in order (the last answer repeats); returns the base URL
/// and the request counter.
async fn serve(script: Vec<Answer>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let n = count.fetch_add(1, Ordering::SeqCst);
            let (status, headers, body) = script[n.min(script.len() - 1)].clone();
            tokio::spawn(async move {
                // Read the request head and its body (Content-Length).
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let k = sock.read(&mut chunk).await.unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len = text[..head_end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + len {
                            break;
                        }
                    }
                }
                let mut resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                    body.len()
                );
                for (k, v) in headers {
                    let _ = write!(resp, "{k}: {v}\r\n");
                }
                resp.push_str("\r\n");
                resp.push_str(body);
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (url, hits)
}

fn req() -> Request {
    Request {
        model: "m".into(),
        messages: vec![Message::user("hello")],
        ..Request::default()
    }
}

const LIMITED: &str = r#"{"error":{"message":"Rate limit reached","code":"rate_limit_exceeded"}}"#;

#[tokio::test]
async fn native_429_with_retry_after_is_retried_once() {
    let (url, hits) = serve(vec![
        (429, vec![("retry-after", "0")], LIMITED),
        (200, vec![], ANTHROPIC_OK),
    ])
    .await;
    let p = Provider::new("anthropic", Dialect::Anthropic, url, Some("k".into())).unwrap();
    assert_eq!(p.complete(&req()).await.unwrap().content, "hi");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn native_429_without_retry_after_is_not_retried() {
    let (url, hits) = serve(vec![(429, vec![], LIMITED), (200, vec![], ANTHROPIC_OK)]).await;
    let p = Provider::new("anthropic", Dialect::Anthropic, url, Some("k".into())).unwrap();
    let err = p.complete(&req()).await.unwrap_err();
    assert_eq!(err.reason, FailoverReason::RateLimit);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn native_retry_happens_once_and_waits_at_most_ten_seconds() {
    // Two 429s: one retry, then the second 429 is the answer.
    let (url, hits) = serve(vec![(429, vec![("retry-after", "0.05")], LIMITED)]).await;
    let p = Provider::new("ollama", Dialect::Ollama, url, None).unwrap();
    let start = Instant::now();
    let mut r = req();
    r.extra_body.insert("think".into(), false.into());
    assert!(p.complete(&r).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(start.elapsed() >= Duration::from_millis(50));
}

#[tokio::test]
async fn native_anthropic_stream_is_not_retried() {
    let (url, hits) = serve(vec![(429, vec![("retry-after", "0")], LIMITED)]).await;
    let p = Provider::new("anthropic", Dialect::Anthropic, url, Some("k".into())).unwrap();
    assert!(p.stream(&req()).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sdk_retries_twice_honouring_retry_after_ms() {
    let (url, hits) = serve(vec![
        (
            500,
            vec![("retry-after-ms", "1")],
            r#"{"error":{"message":"boom"}}"#,
        ),
        (429, vec![("retry-after-ms", "1")], LIMITED),
        (200, vec![], OPENAI_OK),
    ])
    .await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    assert_eq!(p.complete(&req()).await.unwrap().content, "hi");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn sdk_gives_up_after_max_retries_and_obeys_x_should_retry() {
    let (url, hits) = serve(vec![(
        503,
        vec![("retry-after-ms", "1")],
        r#"{"error":{"message":"down"}}"#,
    )])
    .await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    let err = p.complete(&req()).await.unwrap_err();
    assert_eq!(err.status, Some(503));
    assert_eq!(hits.load(Ordering::SeqCst), 3, "one call and two retries");

    let (url, hits) = serve(vec![(
        500,
        vec![("x-should-retry", "false")],
        r#"{"error":{"message":"no"}}"#,
    )])
    .await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    assert!(p.complete(&req()).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let (url, hits) = serve(vec![
        (
            400,
            vec![("x-should-retry", "true"), ("retry-after-ms", "1")],
            r#"{"error":{"message":"odd"}}"#,
        ),
        (200, vec![], OPENAI_OK),
    ])
    .await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    assert!(p.complete(&req()).await.is_ok());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn litellm_retries_once_and_gemini_whole_calls_use_retry_after() {
    let (url, hits) = serve(vec![(
        500,
        vec![("retry-after-ms", "1")],
        r#"{"error":{"message":"x"}}"#,
    )])
    .await;
    let p = Provider::new("litellm", Dialect::OpenAi, url, None).unwrap();
    assert!(p.complete(&req()).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Gemini's whole call is `fetchWithRetryAfter`: a 500 is not retried.
    let (url, hits) = serve(vec![(
        500,
        vec![("retry-after", "0")],
        r#"{"error":{"message":"x"}}"#,
    )])
    .await;
    let p = Provider::new("gemini", Dialect::OpenAi, url, Some("k".into())).unwrap();
    assert!(p.complete(&req()).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

// ── breaker failover ──

/// The router's call with a fresh rate limiter (not under test here).
async fn complete_guarded(
    b: &Arc<BreakerRegistry>,
    key: &str,
    p: &Provider,
    proxy: Option<&Provider>,
    req: &Request,
) -> Result<Completion, ClassifiedError> {
    let limits = RateLimitManager::default();
    octipus_models::complete_guarded(b, &limits, key, p, proxy, req, Priority::Interactive).await
}

async fn stream_guarded(
    b: &Arc<BreakerRegistry>,
    key: &str,
    p: &Provider,
    proxy: Option<&Provider>,
    req: &Request,
) -> Result<ChunkStream, ClassifiedError> {
    let limits = RateLimitManager::default();
    octipus_models::stream_guarded(b, &limits, key, p, proxy, req, Priority::Interactive).await
}

fn breakers() -> (Arc<BreakerRegistry>, Arc<AtomicI64>) {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let t = now.clone();
    let config = BreakerConfig {
        failure_threshold: 2,
        ..BreakerConfig::default()
    };
    (
        Arc::new(BreakerRegistry::new(
            Arc::new(move || t.load(Ordering::SeqCst)),
            config,
        )),
        now,
    )
}

#[tokio::test]
async fn transport_failures_open_the_lane_and_bad_requests_do_not() {
    let (b, _) = breakers();
    let (url, _) = serve(vec![(400, vec![], r#"{"error":{"message":"bad"}}"#)]).await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    for _ in 0..3 {
        assert!(
            complete_guarded(&b, "openai", &p, None, &req())
                .await
                .is_err()
        );
    }
    assert_eq!(
        b.status("openai").state,
        CircuitState::Closed,
        "a 400 is not the provider failing"
    );

    let (url, hits) = serve(vec![(
        503,
        vec![("x-should-retry", "false")],
        r#"{"error":{"message":"down"}}"#,
    )])
    .await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    for _ in 0..2 {
        assert!(
            complete_guarded(&b, "openai", &p, None, &req())
                .await
                .is_err()
        );
    }
    assert_eq!(b.status("openai").state, CircuitState::Open);
    let err = complete_guarded(&b, "openai", &p, None, &req())
        .await
        .unwrap_err();
    assert!(
        err.message.contains("Circuit breaker is open"),
        "{}",
        err.message
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2, "an open lane sends nothing");
    // A non-litellm provider never falls back, even with a proxy configured.
    let (proxy_url, proxy_hits) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let proxy = Provider::new("litellm", Dialect::OpenAi, proxy_url, None).unwrap();
    assert!(
        complete_guarded(&b, "openai", &p, Some(&proxy), &req())
            .await
            .is_err()
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn litellm_bound_model_falls_back_to_the_proxy() {
    let (b, _) = breakers();
    let (url, _) = serve(vec![(429, vec![("x-should-retry", "false")], LIMITED)]).await;
    let bound = Provider::new("litellm", Dialect::OpenAi, url, None).unwrap();
    let (proxy_url, proxy_hits) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let proxy = Provider::new("litellm", Dialect::OpenAi, proxy_url, None).unwrap();
    // Rate limited: the proxy answers, counted as a success on the lane.
    let c = complete_guarded(&b, "litellm", &bound, Some(&proxy), &req())
        .await
        .unwrap();
    assert_eq!(c.content, "hi");
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    // Open the lane: the proxy still answers through the open-circuit path.
    b.record_failure("litellm");
    b.record_failure("litellm");
    assert_eq!(b.status("litellm").state, CircuitState::Open);
    assert!(
        complete_guarded(&b, "litellm", &bound, Some(&proxy), &req())
            .await
            .is_ok()
    );
    assert!(
        stream_guarded(&b, "litellm", &bound, Some(&proxy), &req())
            .await
            .is_ok()
    );
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 3);
    // Without a proxy the open lane refuses.
    assert!(
        stream_guarded(&b, "litellm", &bound, None, &req())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn half_open_probe_success_closes_the_lane() {
    let (b, now) = breakers();
    b.record_failure("openai");
    b.record_failure("openai");
    assert_eq!(b.status("openai").state, CircuitState::Open);
    now.fetch_add(10 * 60_000, Ordering::SeqCst);
    let (url, _) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into())).unwrap();
    assert!(
        complete_guarded(&b, "openai", &p, None, &req())
            .await
            .is_ok()
    );
    assert_ne!(b.status("openai").state, CircuitState::Open);
}

#[tokio::test]
async fn failed_half_open_probe_reopens_until_next_cooldown() {
    let (b, now) = breakers();
    b.record_failure("litellm");
    b.record_failure("litellm");
    now.fetch_add(10 * 60_000, Ordering::SeqCst);
    let (url, hits) = serve(vec![
        (
            503,
            vec![("x-should-retry", "false")],
            r#"{"error":{"message":"down"}}"#,
        ),
        (200, vec![], OPENAI_OK),
    ])
    .await;
    let p = Provider::new("litellm", Dialect::OpenAi, url, None).unwrap();
    assert!(
        complete_guarded(&b, "litellm", &p, None, &req())
            .await
            .is_err()
    );
    assert_eq!(b.status("litellm").state, CircuitState::Open);
    assert!(
        complete_guarded(&b, "litellm", &p, None, &req())
            .await
            .is_err()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    now.fetch_add(10 * 60_000, Ordering::SeqCst);
    assert!(
        complete_guarded(&b, "litellm", &p, None, &req())
            .await
            .is_ok()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(b.status("litellm").state, CircuitState::Closed);
}

#[tokio::test]
async fn failed_proxy_counts_failure_and_preserves_provider_error() {
    let (b, _) = breakers();
    let (url, bound_hits) = serve(vec![(429, vec![("x-should-retry", "false")], LIMITED)]).await;
    let bound = Provider::new("litellm", Dialect::OpenAi, url, None).unwrap();
    let (proxy_url, proxy_hits) = serve(vec![(
        503,
        vec![("x-should-retry", "false")],
        r#"{"error":{"message":"proxy unavailable"}}"#,
    )])
    .await;
    let proxy = Provider::new("litellm", Dialect::OpenAi, proxy_url, None).unwrap();
    let err = complete_guarded(&b, "litellm", &bound, Some(&proxy), &req())
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(503));
    assert!(err.message.contains("proxy unavailable"), "{}", err.message);
    assert_eq!(bound_hits.load(Ordering::SeqCst), 1);
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    assert_eq!(b.status("litellm").state, CircuitState::Open);
}

// ── Stream outcome and rate-limit accounting (Node's `StreamMeter`) ─────

const SSE_HI: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
const SSE_END: &str = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n\ndata: [DONE]\n\n";

/// One SSE answer: `body` under a `content-length` of `declared` bytes; with
/// `declared` above the body's length the connection then stays open silent.
async fn serve_sse(body: &'static str, declared: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        // The request is small: one read holds its head and body.
        let _ = sock.read(&mut buf).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {declared}\r\n\r\n"
        );
        let _ = sock.write_all(head.as_bytes()).await;
        let _ = sock.write_all(body.as_bytes()).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    url
}

fn openai_at(url: String) -> Provider {
    Provider::new("openai", Dialect::OpenAi, url, None)
        .unwrap()
        .with_timeouts(Duration::from_secs(5), Duration::from_millis(200))
}

/// `openai`'s TPM window (150000) holds exactly `used` tokens.
fn assert_tpm_used(limits: &RateLimitManager, used: u64) {
    assert!(limits.has_token_budget("openai", 150_000 - used));
    assert!(!limits.has_token_budget("openai", 150_000 - used + 1));
}

#[tokio::test]
async fn stream_read_to_its_end_records_a_success_and_its_usage() {
    let body = Box::leak(format!("{SSE_HI}{SSE_END}").into_boxed_str());
    let p = openai_at(serve_sse(body, body.len()).await);
    let (b, _) = breakers();
    let limits = RateLimitManager::default();
    let mut s = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    assert_eq!(limits.stats("openai").current_concurrency, 1);
    s.next().await.unwrap().unwrap();
    assert_eq!(
        b.status("openai").successes,
        0,
        "nothing recorded mid-stream"
    );
    while let Some(chunk) = s.next().await {
        chunk.unwrap();
    }
    let st = b.status("openai");
    assert_eq!((st.successes, st.failures), (1, 0));
    let stats = limits.stats("openai");
    assert_eq!(
        stats.current_concurrency, 0,
        "released at the end, not on drop"
    );
    assert_eq!(
        (stats.metrics.total_requests, stats.metrics.total_errors),
        (1, 0)
    );
    assert_tpm_used(&limits, 10);
}

#[tokio::test]
async fn stream_failing_midway_records_a_failure_and_estimated_tokens() {
    let p = openai_at(serve_sse(SSE_HI, 10_000).await);
    let (b, _) = breakers();
    let limits = RateLimitManager::default();
    let mut s = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    s.next().await.unwrap().unwrap();
    let err = s.next().await.unwrap().unwrap_err();
    assert_eq!(err.reason, FailoverReason::NetworkTimeout, "{err:?}");
    let st = b.status("openai");
    assert_eq!((st.successes, st.failures), (0, 1));
    let stats = limits.stats("openai");
    assert_eq!(stats.current_concurrency, 0);
    assert_eq!(
        (stats.metrics.total_requests, stats.metrics.total_errors),
        (1, 1)
    );
    // No usage arrived: "hello" (5 chars) + "hi" (2 chars), each rounded up / 4.
    assert_tpm_used(&limits, 2 + 1);
    drop(s);
    assert_tpm_used(&limits, 3);
}

#[tokio::test]
async fn stream_dropped_early_counts_only_its_tokens() {
    let p = openai_at(serve_sse(SSE_HI, 10_000).await);
    let (b, _) = breakers();
    let limits = RateLimitManager::default();
    let mut s = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    s.next().await.unwrap().unwrap();
    drop(s);
    let st = b.status("openai");
    assert_eq!((st.successes, st.failures), (0, 0));
    let stats = limits.stats("openai");
    assert_eq!(stats.current_concurrency, 0);
    assert_eq!(stats.metrics.total_requests, 0);
    assert_tpm_used(&limits, 3);
}

#[tokio::test]
async fn complete_holds_a_token_and_reports_usage() {
    let (url, _) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let p = Provider::new("openai", Dialect::OpenAi, url, None).unwrap();
    let (b, _) = breakers();
    let limits = RateLimitManager::default();
    octipus_models::complete_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    let stats = limits.stats("openai");
    assert_eq!(
        (stats.current_concurrency, stats.metrics.total_requests),
        (0, 1)
    );
    assert_tpm_used(&limits, 2);
}

#[tokio::test]
async fn rate_limited_call_backs_off_its_lane() {
    let (url, hits) = serve(vec![(429, vec![("x-should-retry", "false")], LIMITED)]).await;
    let p = Provider::new("openai", Dialect::OpenAi, url, None).unwrap();
    let (b, _) = breakers();
    // Queue timeout below the 1 s backoff: the next call is refused unsent.
    let limits = RateLimitManager::new(Arc::new(|| 1_000_000), None, Some(500));
    let r = req();
    let call = || {
        octipus_models::complete_guarded(&b, &limits, "openai", &p, None, &r, Priority::Interactive)
    };
    assert_eq!(call().await.unwrap_err().reason, FailoverReason::RateLimit);
    let err = call().await.unwrap_err();
    assert_eq!(
        err.message,
        "[openai] Rate limit: Provider in backoff for 1s"
    );
    assert_eq!(err.reason, FailoverReason::RateLimit);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let stats = limits.stats("openai");
    assert_eq!(
        (
            stats.metrics.total_rate_limited,
            stats.effective_max_concurrency
        ),
        (1, 5)
    );
}

#[tokio::test]
async fn empty_stream_settles_once_without_charging_prompt_tokens() {
    let body = "data: [DONE]\n\n";
    let p = openai_at(serve_sse(body, body.len()).await);
    let (b, _) = breakers();
    let limits = RateLimitManager::default();
    let mut s = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    assert!(s.next().await.is_none());
    assert!(s.next().await.is_none());
    drop(s);
    assert_eq!(
        (b.status("openai").successes, b.status("openai").failures),
        (1, 0)
    );
    let stats = limits.stats("openai");
    assert_eq!(
        (
            stats.current_concurrency,
            stats.metrics.total_requests,
            stats.metrics.total_errors
        ),
        (0, 1, 0)
    );
    assert_tpm_used(&limits, 0);
}

#[tokio::test]
async fn dropping_unpolled_stream_releases_global_slot_without_a_verdict() {
    let p = openai_at(serve_sse(SSE_HI, SSE_HI.len()).await);
    let (b, _) = breakers();
    let limits = RateLimitManager::new(Arc::new(|| 1_000_000), Some(1), None);
    let s = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    assert!(
        limits
            .acquire("other", Priority::Interactive)
            .await
            .is_err()
    );
    drop(s);
    assert_eq!(
        (b.status("openai").successes, b.status("openai").failures),
        (0, 0)
    );
    assert_eq!(limits.stats("openai").metrics.total_requests, 0);
    assert_eq!(limits.stats("openai").current_concurrency, 0);
    assert_tpm_used(&limits, 0);
    drop(
        limits
            .acquire("other", Priority::Interactive)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn dropping_after_usage_counts_provider_tokens_once_without_success() {
    let body = Box::leak(format!("{SSE_HI}{SSE_END}").into_boxed_str());
    let p = openai_at(serve_sse(body, body.len()).await);
    let (b, _) = breakers();
    let limits = RateLimitManager::default();
    let mut s = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .unwrap();
    loop {
        let chunk = s.next().await.expect("usage must precede EOF").unwrap();
        if chunk.usage.is_some() {
            break;
        }
    }
    drop(s);
    assert_eq!(
        (b.status("openai").successes, b.status("openai").failures),
        (0, 0)
    );
    let stats = limits.stats("openai");
    assert_eq!(
        (stats.current_concurrency, stats.metrics.total_requests),
        (0, 0)
    );
    assert_tpm_used(&limits, 10);
}

#[tokio::test]
async fn stream_open_bad_request_releases_token_without_tripping_breaker() {
    let (url, hits) = serve(vec![(
        400,
        vec![],
        r#"{"error":{"message":"bad request"}}"#,
    )])
    .await;
    let p = openai_at(url);
    let (b, _) = breakers();
    let limits = RateLimitManager::new(Arc::new(|| 1_000_000), Some(1), None);
    let err = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.status, Some(400));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        (b.status("openai").successes, b.status("openai").failures),
        (0, 0)
    );
    let stats = limits.stats("openai");
    assert_eq!(
        (
            stats.current_concurrency,
            stats.metrics.total_requests,
            stats.metrics.total_errors
        ),
        (0, 1, 1)
    );
    assert_tpm_used(&limits, 0);
    drop(
        limits
            .acquire("other", Priority::Interactive)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn refused_stream_acquire_sends_no_request_and_records_no_outcome() {
    let (url, hits) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let p = openai_at(url);
    let (b, _) = breakers();
    let limits = RateLimitManager::new(Arc::new(|| 1_000_000), Some(0), None);
    let err = octipus_models::stream_guarded(
        &b,
        &limits,
        "openai",
        &p,
        None,
        &req(),
        Priority::Interactive,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.reason, FailoverReason::RateLimit);
    assert_eq!(
        err.message,
        "[openai] Rate limit: Global concurrency limit reached (0)"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(
        (b.status("openai").successes, b.status("openai").failures),
        (0, 0)
    );
    assert_eq!(limits.stats("openai").metrics.total_requests, 0);
}

#[tokio::test]
async fn rate_limited_fallback_releases_primary_before_taking_global_slot() {
    let (url, primary_hits) = serve(vec![(429, vec![("x-should-retry", "false")], LIMITED)]).await;
    let p = Provider::new("litellm", Dialect::OpenAi, url, None).unwrap();
    let (url, proxy_hits) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let proxy = Provider::new("litellm", Dialect::OpenAi, url, None).unwrap();
    let (b, _) = breakers();
    let limits = RateLimitManager::new(Arc::new(|| 1_000_000), Some(1), None);
    // Model-specific lane differs from the shared proxy lane, like resolveRateLimitKey.
    let result = octipus_models::complete_guarded(
        &b,
        &limits,
        "litellm:bound",
        &p,
        Some(&proxy),
        &req(),
        Priority::Background,
    )
    .await
    .unwrap();
    assert_eq!(result.content, "hi");
    assert_eq!(
        (
            primary_hits.load(Ordering::SeqCst),
            proxy_hits.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    let primary = limits.stats("litellm:bound");
    let fallback = limits.stats("litellm");
    assert_eq!(
        (primary.current_concurrency, primary.metrics.total_errors),
        (0, 1)
    );
    assert_eq!(
        (
            fallback.current_concurrency,
            fallback.metrics.total_requests,
            fallback.metrics.total_errors
        ),
        (0, 1, 0)
    );
    assert_eq!(b.status("litellm").successes, 1);
    drop(
        limits
            .acquire("other", Priority::Interactive)
            .await
            .unwrap(),
    );
}
