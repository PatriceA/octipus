//! The circuit-breaker side of `ProviderRouter.complete` / `stream`
//! (`src/models/providers/index.ts`): ask the breaker before a call, record
//! transport-class outcomes, and fall back to the `LiteLLM` proxy only for a
//! `litellm`-bound model (`canFallbackToLiteLLM`). There is no other
//! failover: a model is bound to its provider, and the topic backup model is
//! a caller's second call (`resolveModel({ backup: true })`).
//! Rate-limiter tokens (`rate-limiter.ts`) are not part of this port.

use std::sync::LazyLock;

use octipus_core::{ClassifiedError, FailoverReason, RawError, classify};
use regex::Regex;

use crate::{BreakerRegistry, ChunkStream, Completion, Provider, Request};

/// `TRANSPORT_REASONS`: the failures that count against a provider lane.
#[must_use]
pub const fn is_transport_failure(err: &ClassifiedError) -> bool {
    matches!(
        err.reason,
        FailoverReason::RateLimit
            | FailoverReason::NetworkTimeout
            | FailoverReason::ProviderDown
            | FailoverReason::RetryTransient
            | FailoverReason::RetryWithBackoff
    )
}

static RATE_LIMIT_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    // Startup: constant pattern.
    #[allow(clippy::expect_used)]
    Regex::new(r"(?i)rate.limit|429|too.many.requests").expect("constant regex")
});

/// `isRateLimitResponse`.
#[must_use]
pub fn is_rate_limit(err: &ClassifiedError) -> bool {
    err.status == Some(429)
        || err.code.as_deref() == Some("rate_limit_exceeded")
        || RATE_LIMIT_TEXT.is_match(&err.message)
}

/// The proxy fallback applies: the model is `litellm`-bound and a proxy exists.
fn fallback<'a>(provider: &Provider, proxy: Option<&'a Provider>) -> Option<&'a Provider> {
    proxy.filter(|_| provider.name() == "litellm")
}

/// `classifyError(new CircuitOpenError(...), provider)`.
fn open_error(err: &crate::CircuitOpenError, provider: &str) -> ClassifiedError {
    classify(
        &RawError {
            message: err.to_string(),
            ..RawError::default()
        },
        Some(provider),
    )
}

/// `completeViaFallback`: the proxy call, counted on the `litellm` lane.
async fn via_proxy(
    breakers: &BreakerRegistry,
    proxy: &Provider,
    req: &Request,
) -> Result<Completion, ClassifiedError> {
    match proxy.complete(req).await {
        Ok(c) => {
            breakers.record_success("litellm");
            Ok(c)
        }
        Err(e) => {
            if is_transport_failure(&e) {
                breakers.record_failure("litellm");
            }
            Err(e)
        }
    }
}

/// `ProviderRouter.complete` around `provider.complete(req)`, its breaker
/// keyed by `key` (`resolveRateLimitKey`). `proxy` is the `LiteLLM`
/// provider when one is configured.
///
/// # Errors
/// The open-circuit error, or the provider's (or the proxy's) error.
pub async fn complete_guarded(
    breakers: &BreakerRegistry,
    key: &str,
    provider: &Provider,
    proxy: Option<&Provider>,
    req: &Request,
) -> Result<Completion, ClassifiedError> {
    if let Err(open) = breakers.check_allowed(key) {
        if let Some(proxy) = fallback(provider, proxy) {
            tracing::warn!(provider = provider.name(), model = %req.model, "Circuit open, falling back to LiteLLM");
            return via_proxy(breakers, proxy, req).await;
        }
        return Err(open_error(&open, provider.name()));
    }
    match provider.complete(req).await {
        Ok(c) => {
            breakers.record_success(key);
            Ok(c)
        }
        Err(e) => {
            if is_transport_failure(&e) {
                breakers.record_failure(key);
            }
            if is_rate_limit(&e)
                && let Some(proxy) = fallback(provider, proxy)
            {
                tracing::warn!(provider = provider.name(), model = %req.model, "Rate limited, falling back to LiteLLM");
                return via_proxy(breakers, proxy, req).await;
            }
            Err(e)
        }
    }
}

/// `ProviderRouter.stream` up to the first byte: the breaker check (with the
/// same proxy fallback as [`complete_guarded`]) and a failure before the
/// stream opens. The outcome of an opened stream is the reader's to record
/// (`record_success` / `record_failure` on `key`) when it ends.
///
/// # Errors
/// The open-circuit error, or the error opening the stream.
pub async fn stream_guarded(
    breakers: &BreakerRegistry,
    key: &str,
    provider: &Provider,
    proxy: Option<&Provider>,
    req: &Request,
) -> Result<ChunkStream, ClassifiedError> {
    let (lane, target) = match breakers.check_allowed(key) {
        Ok(()) => (key, provider),
        Err(open) => match fallback(provider, proxy) {
            Some(proxy) => {
                tracing::warn!(provider = provider.name(), model = %req.model, "Circuit open, falling back to LiteLLM for stream");
                ("litellm", proxy)
            }
            None => return Err(open_error(&open, provider.name())),
        },
    };
    target.stream(req).await.inspect_err(|e| {
        if is_transport_failure(e) {
            breakers.record_failure(lane);
        }
    })
}
