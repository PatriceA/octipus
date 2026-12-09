//! Independent QA for cancellation, zero-capacity boundaries and release accounting.
//! All limiter timeouts use Tokio's paused clock; benchmark has no timing threshold.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Instant;

use octipus_models::{Priority, RateLimitManager, RateLimitOverrides};

fn limits(global: u32) -> RateLimitManager {
    RateLimitManager::new(Arc::new(|| 1_000_000), Some(global), Some(10))
}

#[tokio::test(start_paused = true)]
async fn zero_provider_capacity_times_out_and_removes_waiter() {
    let m = limits(1);
    m.update_provider_config(
        "p",
        RateLimitOverrides {
            max_concurrency: Some(0),
            ..RateLimitOverrides::default()
        },
    );
    let err = m.acquire("p", Priority::Interactive).await.err().unwrap();
    assert_eq!(
        err.to_string(),
        "[p] Rate limit: Queue timeout after 10ms (depth: 1)"
    );
    assert_eq!(
        (m.stats("p").current_concurrency, m.stats("p").queue_depth),
        (0, 0)
    );
    drop(m.acquire("other", Priority::Interactive).await.unwrap());
}

#[tokio::test]
async fn explicit_release_then_drop_does_not_release_another_clones_slot() {
    let m = limits(1);
    let clone = m.clone();
    let mut first = m.acquire("p", Priority::Interactive).await.unwrap();
    first.release();
    let second = clone.acquire("p", Priority::Interactive).await.unwrap();
    first.release();
    drop(first);
    assert_eq!(m.stats("p").current_concurrency, 1);
    assert!(m.acquire("other", Priority::Interactive).await.is_err());
    drop(second);
    drop(m.acquire("other", Priority::Interactive).await.unwrap());
    assert_eq!(m.stats("p").current_concurrency, 0);
}

#[tokio::test]
async fn cancelling_a_granted_but_unpolled_waiter_returns_provider_slot() {
    let m = limits(4);
    // Ollama defaults to two concurrent calls, with no delay or RPM limit.
    let a = m.acquire("ollama", Priority::Interactive).await.unwrap();
    let b = m.acquire("ollama", Priority::Interactive).await.unwrap();
    let mut pending = Box::pin(m.acquire("ollama", Priority::Background));
    assert!(
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(pending.as_mut().poll(cx).is_pending())
        })
        .await
    );
    assert_eq!(m.stats("ollama").queue_depth, 1);
    drop(a); // Grant is buffered in oneshot; acquire future has not resumed.
    drop(pending);
    assert_eq!(
        (
            m.stats("ollama").current_concurrency,
            m.stats("ollama").queue_depth
        ),
        (1, 0)
    );
    drop(b);
    // Global counters must also remain usable.
    let tokens = [
        m.acquire("ollama", Priority::Interactive).await.unwrap(),
        m.acquire("ollama", Priority::Interactive).await.unwrap(),
        m.acquire("other", Priority::Interactive).await.unwrap(),
        m.acquire("other", Priority::Interactive).await.unwrap(),
    ];
    assert!(m.acquire("other", Priority::Interactive).await.is_err());
    drop(tokens);
    assert_eq!(m.stats("ollama").current_concurrency, 0);
}

#[tokio::test]
async fn benchmark_uncontended_acquire_report_release() {
    let m = limits(1);
    m.update_provider_config(
        "p",
        RateLimitOverrides {
            adaptive: Some(false),
            ..RateLimitOverrides::default()
        },
    );
    let start = Instant::now();
    for _ in 0..1000 {
        let token = m.acquire("p", Priority::Interactive).await.unwrap();
        token.report_success(1, 0);
        drop(token);
    }
    eprintln!(
        "1000 isolated acquire/report/release cycles: {:?}",
        start.elapsed()
    );
    let stats = m.stats("p");
    assert_eq!((stats.current_concurrency, stats.queue_depth), (0, 0));
    assert_eq!(
        (stats.metrics.total_requests, stats.metrics.total_errors),
        (1000, 0)
    );
}
