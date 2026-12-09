//! The circuit-breaker side of `ProviderRouter.complete` / `stream`
//! (`src/models/providers/index.ts`): ask the breaker before a call, record
//! transport-class outcomes, and fall back to the `LiteLLM` proxy only for a
//! `litellm`-bound model (`canFallbackToLiteLLM`). There is no other
//! failover: a model is bound to its provider, and the topic backup model is
//! a caller's second call (`resolveModel({ backup: true })`).
//! Each call also holds a rate-limit token of its lane (`rate-limiter.ts`,
//! [`crate::RateLimitManager`]).

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use octipus_core::{ClassifiedError, FailoverReason, RawError, classify};
use regex::Regex;

use crate::{
    BreakerRegistry, ChunkStream, Completion, Priority, Provider, RateLimitManager, RateLimitToken,
    Request, StreamChunk, Usage,
};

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

/// The rate-limit token for `lane`, its refusal classified as Node's caller
/// classifies the `RateLimitError` the router throws.
async fn acquire(
    limits: &RateLimitManager,
    lane: &str,
    provider: &str,
    priority: Priority,
) -> Result<RateLimitToken, ClassifiedError> {
    limits.acquire(lane, priority).await.map_err(|e| {
        classify(
            &RawError {
                message: e.to_string(),
                ..RawError::default()
            },
            Some(provider),
        )
    })
}

/// Records a whole call's outcome on its token and breaker lane.
fn settle<T>(
    breakers: &BreakerRegistry,
    lane: &str,
    token: &RateLimitToken,
    start: Instant,
    result: &Result<T, ClassifiedError>,
    tokens: impl FnOnce(&T) -> u64,
) {
    match result {
        Ok(v) => {
            token.report_success(elapsed_ms(start), tokens(v));
            breakers.record_success(lane);
        }
        Err(e) => {
            token.report_error(is_rate_limit(e));
            // A3: only transport-class failures trip the breaker.
            if is_transport_failure(e) {
                breakers.record_failure(lane);
            }
        }
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// `completeViaFallback`: the proxy call, counted on the `litellm` lane.
async fn via_proxy(
    breakers: &BreakerRegistry,
    limits: &RateLimitManager,
    proxy: &Provider,
    req: &Request,
    priority: Priority,
) -> Result<Completion, ClassifiedError> {
    let token = acquire(limits, "litellm", "litellm", priority).await?;
    let start = Instant::now();
    let result = proxy.complete(req).await;
    settle(breakers, "litellm", &token, start, &result, |c| {
        c.usage.total_tokens
    });
    result
}

/// `ProviderRouter.complete` around `provider.complete(req)`: the breaker and
/// the rate limiter keyed by `key` (`resolveRateLimitKey`). `proxy` is the
/// `LiteLLM` provider when one is configured; `priority` is
/// [`crate::request_priority`] of the call.
///
/// # Errors
/// The open-circuit or rate-limit refusal, or the provider's (or the
/// proxy's) error.
pub async fn complete_guarded(
    breakers: &Arc<BreakerRegistry>,
    limits: &RateLimitManager,
    key: &str,
    provider: &Provider,
    proxy: Option<&Provider>,
    req: &Request,
    priority: Priority,
) -> Result<Completion, ClassifiedError> {
    if let Err(open) = breakers.check_allowed(key) {
        if let Some(proxy) = fallback(provider, proxy) {
            tracing::warn!(provider = provider.name(), model = %req.model, "Circuit open, falling back to LiteLLM");
            return via_proxy(breakers, limits, proxy, req, priority).await;
        }
        return Err(open_error(&open, provider.name()));
    }
    let mut token = acquire(limits, key, provider.name(), priority).await?;
    let start = Instant::now();
    let result = provider.complete(req).await;
    settle(breakers, key, &token, start, &result, |c| {
        c.usage.total_tokens
    });
    match result {
        Err(e) if is_rate_limit(&e) => match fallback(provider, proxy) {
            Some(proxy) => {
                tracing::warn!(provider = provider.name(), model = %req.model, "Rate limited, falling back to LiteLLM");
                token.release();
                via_proxy(breakers, limits, proxy, req, priority).await
            }
            None => Err(e),
        },
        result => result,
    }
}

/// `ProviderRouter.stream`: the breaker check (with the same proxy fallback
/// as [`complete_guarded`]), a rate-limit token held until the stream ends,
/// and the outcome recorded when it does (`StreamMeter`): a stream read to
/// its end is a success, one that fails (before or after it opened) a
/// failure, one dropped early only counts its tokens.
///
/// # Errors
/// The open-circuit or rate-limit refusal, or the error opening the stream.
pub async fn stream_guarded(
    breakers: &Arc<BreakerRegistry>,
    limits: &RateLimitManager,
    key: &str,
    provider: &Provider,
    proxy: Option<&Provider>,
    req: &Request,
    priority: Priority,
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
    let token = acquire(limits, lane, target.name(), priority).await?;
    let meter = Meter {
        token,
        breakers: breakers.clone(),
        lane: lane.to_owned(),
        // ponytail: estimated up front on every stream; Node only when usage is missing.
        prompt_tokens: crate::body::estimate_prompt_tokens(req) as u64,
        start: Instant::now(),
        chunks: 0,
        output_chars: 0,
        usage: None,
        reported: false,
    };
    match target.stream(req).await {
        Ok(stream) => Ok(stream.metered(meter)),
        Err(e) => {
            meter.failed(&e);
            Err(e)
        }
    }
}

/// Node's `StreamMeter` plus the breaker outcome of a routed stream. Counts
/// the stream's tokens against its lane's TPM window: the usage the provider
/// reported, else an estimate (prompt plus output so far, chars / 4) when
/// anything arrived. Dropping it releases the token.
pub(crate) struct Meter {
    token: RateLimitToken,
    breakers: Arc<BreakerRegistry>,
    lane: String,
    prompt_tokens: u64,
    start: Instant,
    chunks: u64,
    output_chars: usize,
    usage: Option<Usage>,
    reported: bool,
}

impl Meter {
    pub(crate) fn see(&mut self, chunk: &StreamChunk) {
        let len = |s: &Option<String>| s.as_deref().map_or(0, crate::js::utf16_len);
        self.chunks += 1;
        self.output_chars += len(&chunk.content)
            + chunk
                .tool_call_delta
                .as_ref()
                .map_or(0, |d| len(&d.arguments))
            + len(&chunk.reasoning_content);
        if let Some(usage) = &chunk.usage {
            self.usage = Some(usage.clone());
        }
    }

    fn tokens(&self) -> u64 {
        match &self.usage {
            Some(u) if u.available => u.total_tokens,
            _ if self.chunks > 0 => self.prompt_tokens + (self.output_chars as u64).div_ceil(4),
            _ => 0,
        }
    }

    /// The stream ended.
    pub(crate) fn succeeded(mut self) {
        self.reported = true;
        self.token
            .report_success(elapsed_ms(self.start), self.tokens());
        self.breakers.record_success(&self.lane);
    }

    /// The stream failed.
    pub(crate) fn failed(mut self, err: &ClassifiedError) {
        self.reported = true;
        self.token.report_error(is_rate_limit(err));
        self.token.report_tokens(self.tokens());
        if is_transport_failure(err) {
            self.breakers.record_failure(&self.lane);
        }
    }
}

impl Drop for Meter {
    /// A stream its reader dropped: neither a success nor a failure, but its tokens were used.
    fn drop(&mut self) {
        if !self.reported {
            self.token.report_tokens(self.tokens());
        }
    }
}
