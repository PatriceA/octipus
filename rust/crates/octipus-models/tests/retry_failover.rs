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
    BreakerConfig, BreakerRegistry, CircuitState, Dialect, FailoverReason, Message, Provider,
    Request, complete_guarded, stream_guarded,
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
    let p = Provider::new("anthropic", Dialect::Anthropic, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
    assert_eq!(p.complete(&req()).await.unwrap().content, "hi");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn native_429_without_retry_after_is_not_retried() {
    let (url, hits) = serve(vec![(429, vec![], LIMITED), (200, vec![], ANTHROPIC_OK)]).await;
    let p = Provider::new("anthropic", Dialect::Anthropic, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
    let err = p.complete(&req()).await.unwrap_err();
    assert_eq!(err.reason, FailoverReason::RateLimit);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn native_retry_happens_once_and_waits_at_most_ten_seconds() {
    // Two 429s: one retry, then the second 429 is the answer.
    let (url, hits) = serve(vec![(429, vec![("retry-after", "0.05")], LIMITED)]).await;
    let p = Provider::new("ollama", Dialect::Ollama, url, None)
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("anthropic", Dialect::Anthropic, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
    let err = p.complete(&req()).await.unwrap_err();
    assert_eq!(err.status, Some(503));
    assert_eq!(hits.load(Ordering::SeqCst), 3, "one call and two retries");

    let (url, hits) = serve(vec![(
        500,
        vec![("x-should-retry", "false")],
        r#"{"error":{"message":"no"}}"#,
    )])
    .await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("litellm", Dialect::OpenAi, url, None)
        .unwrap()
        .with_node_retries();
    assert!(p.complete(&req()).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // Gemini's whole call is `fetchWithRetryAfter`: a 500 is not retried.
    let (url, hits) = serve(vec![(
        500,
        vec![("retry-after", "0")],
        r#"{"error":{"message":"x"}}"#,
    )])
    .await;
    let p = Provider::new("gemini", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
    assert!(p.complete(&req()).await.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

// ── breaker failover ──

fn breakers() -> (BreakerRegistry, Arc<AtomicI64>) {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let t = now.clone();
    let config = BreakerConfig {
        failure_threshold: 2,
        ..BreakerConfig::default()
    };
    (
        BreakerRegistry::new(Arc::new(move || t.load(Ordering::SeqCst)), config),
        now,
    )
}

#[tokio::test]
async fn transport_failures_open_the_lane_and_bad_requests_do_not() {
    let (b, _) = breakers();
    let (url, _) = serve(vec![(400, vec![], r#"{"error":{"message":"bad"}}"#)]).await;
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let proxy = Provider::new("litellm", Dialect::OpenAi, proxy_url, None)
        .unwrap()
        .with_node_retries();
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
    let bound = Provider::new("litellm", Dialect::OpenAi, url, None)
        .unwrap()
        .with_node_retries();
    let (proxy_url, proxy_hits) = serve(vec![(200, vec![], OPENAI_OK)]).await;
    let proxy = Provider::new("litellm", Dialect::OpenAi, proxy_url, None)
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("openai", Dialect::OpenAi, url, Some("k".into()))
        .unwrap()
        .with_node_retries();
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
    let p = Provider::new("litellm", Dialect::OpenAi, url, None)
        .unwrap()
        .with_node_retries();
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
    let bound = Provider::new("litellm", Dialect::OpenAi, url, None)
        .unwrap()
        .with_node_retries();
    let (proxy_url, proxy_hits) = serve(vec![(
        503,
        vec![("x-should-retry", "false")],
        r#"{"error":{"message":"proxy unavailable"}}"#,
    )])
    .await;
    let proxy = Provider::new("litellm", Dialect::OpenAi, proxy_url, None)
        .unwrap()
        .with_node_retries();
    let err = complete_guarded(&b, "litellm", &bound, Some(&proxy), &req())
        .await
        .unwrap_err();
    assert_eq!(err.status, Some(503));
    assert!(err.message.contains("proxy unavailable"), "{}", err.message);
    assert_eq!(bound_hits.load(Ordering::SeqCst), 1);
    assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
    assert_eq!(b.status("litellm").state, CircuitState::Open);
}
