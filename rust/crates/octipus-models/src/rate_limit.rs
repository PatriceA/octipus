//! Per-provider rate limiting, ported from `src/models/rate-limiter.ts`:
//! a concurrency semaphore with an interactive-before-background queue, an
//! RPM sliding window, a TPM window callers check with
//! [`RateLimitManager::has_token_budget`], exponential backoff after a rate
//! limit, an optional minimum delay between requests, and adaptive
//! concurrency (halved on a rate limit, raised by one every 30 s of clean
//! successes, up to twice the configured limit).
//!
//! Time stamps come from an injectable millisecond [`Clock`], as in the
//! breaker; waits are `tokio::time::sleep`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::oneshot;

use crate::Clock;

/// Node's `RateLimitConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitConfig {
    /// Max concurrent requests to this provider.
    pub max_concurrency: u32,
    /// Requests per minute (0 = unlimited).
    pub rpm: u32,
    /// Tokens per minute (0 = unlimited).
    pub tpm: u64,
    /// Minimum delay between request starts, in ms.
    pub min_delay_ms: i64,
    pub adaptive: bool,
}

/// A partial [`RateLimitConfig`] (`Partial<RateLimitConfig>`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RateLimitOverrides {
    pub max_concurrency: Option<u32>,
    pub rpm: Option<u32>,
    pub tpm: Option<u64>,
    pub min_delay_ms: Option<i64>,
    pub adaptive: Option<bool>,
}

/// `PROVIDER_DEFAULTS`; unknown providers take `litellm`'s.
#[must_use]
pub fn provider_defaults(provider: &str) -> RateLimitConfig {
    let (max_concurrency, rpm, tpm, min_delay_ms, adaptive) = match provider {
        "ollama" => (2, 0, 0, 0, true),
        "openai" => (10, 500, 150_000, 0, true),
        "anthropic" | "mistral" => (5, 300, 100_000, 0, true),
        "gemini" => (10, 360, 120_000, 0, true),
        "deepseek" | "zai" | "moonshot" | "meta" => (5, 200, 100_000, 0, true),
        "cli-claude" | "cli-gemini" | "cli-codex" | "cli-vibe" | "cli-muse" | "cli-glm"
        | "cli-kimi" => (1, 10, 0, 2000, false),
        _ => (20, 0, 0, 0, true),
    };
    RateLimitConfig {
        max_concurrency,
        rpm,
        tpm,
        min_delay_ms,
        adaptive,
    }
}

/// `RequestPriority`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Interactive,
    Background,
}

/// `requestPriority`: explicit, else `background` for the request types
/// nobody waits on.
#[must_use]
pub fn request_priority(priority: Option<Priority>, request_type: Option<&str>) -> Priority {
    priority.unwrap_or(match request_type {
        Some("compaction" | "compaction-map" | "memory_extraction" | "learning-review") => {
            Priority::Background
        }
        _ => Priority::Interactive,
    })
}

/// Node's `RateLimitError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("[{provider}] Rate limit: {reason}")]
pub struct RateLimitError {
    pub provider: String,
    pub reason: String,
    pub retry_after_ms: i64,
}

/// `RateLimitStats`; serialises to the same JSON.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitStats {
    pub provider: String,
    pub current_concurrency: u32,
    pub effective_max_concurrency: u32,
    pub queue_depth: usize,
    pub rpm: RpmStats,
    pub backoff_until: Option<i64>,
    pub idle_ms: Option<i64>,
    pub metrics: Metrics,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RpmStats {
    pub current: usize,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metrics {
    pub total_requests: u64,
    pub total_errors: u64,
    pub total_rate_limited: u64,
    pub error_rate: f64,
    pub latency_p50: Option<u64>,
    pub latency_p95: Option<u64>,
    pub latency_p99: Option<u64>,
}

const RPM_WINDOW_MS: i64 = 60_000;
const LATENCY_SAMPLE_SIZE: usize = 100;
const ERROR_WINDOW_MS: i64 = 60_000;
const DEFAULT_QUEUE_TIMEOUT_MS: i64 = 30_000;
const MAX_BACKOFF_MS: i64 = 60_000;
const ADAPTIVE_INCREASE_INTERVAL_MS: i64 = 30_000;

struct Waiter {
    id: u64,
    priority: Priority,
    /// Sent on grant. Released until then, so dropping it is a no-op; once
    /// sent, a receiver that is gone (a cancelled `acquire`) gives the slot back.
    token: RateLimitToken,
    grant: oneshot::Sender<RateLimitToken>,
}

/// Node's `ProviderRateLimiter`.
struct Limiter {
    provider: String,
    config: RateLimitConfig,
    base_max: u32,
    active: u32,
    effective_max: u32,
    queue: VecDeque<Waiter>,
    request_times: Vec<i64>,
    token_times: VecDeque<(i64, u64)>,
    backoff_until: i64,
    consecutive_errors: u32,
    last_request: i64,
    last_release: i64,
    last_adaptive_increase: i64,
    total_requests: u64,
    total_errors: u64,
    total_rate_limited: u64,
    latencies: VecDeque<u64>,
    recent_errors: Vec<i64>,
}

impl Limiter {
    fn new(provider: &str) -> Self {
        let config = provider_defaults(provider);
        Self {
            provider: provider.to_owned(),
            config,
            base_max: config.max_concurrency,
            active: 0,
            effective_max: config.max_concurrency,
            queue: VecDeque::new(),
            request_times: Vec::new(),
            token_times: VecDeque::new(),
            backoff_until: 0,
            consecutive_errors: 0,
            last_request: 0,
            last_release: 0,
            last_adaptive_increase: 0,
            total_requests: 0,
            total_errors: 0,
            total_rate_limited: 0,
            latencies: VecDeque::new(),
            recent_errors: Vec::new(),
        }
    }

    fn take_slot(&mut self, now: i64) {
        self.active += 1;
        self.last_request = now;
        self.request_times.push(now);
    }

    fn release(&mut self, now: i64) {
        self.last_release = now;
        self.active = self.active.saturating_sub(1);
        self.drain(now);
    }

    /// `drainQueue`. A waiter whose `acquire` was dropped is skipped.
    fn drain(&mut self, now: i64) {
        while self.active < self.effective_max {
            let Some(Waiter {
                mut token, grant, ..
            }) = self.queue.pop_front()
            else {
                return;
            };
            token.released = false;
            match grant.send(token) {
                Ok(()) => self.take_slot(now),
                // Not held: dropping it must not release (nor lock).
                Err(mut token) => token.released = true,
            }
        }
    }

    fn report_success(&mut self, now: i64, latency_ms: u64, tokens: u64) {
        self.total_requests += 1;
        self.consecutive_errors = 0;
        self.latencies.push_back(latency_ms);
        if self.latencies.len() > LATENCY_SAMPLE_SIZE {
            self.latencies.pop_front();
        }
        self.report_tokens(now, tokens);
        if self.config.adaptive {
            self.try_adaptive_increase(now);
        }
    }

    /// `reportTokens`: entries that left the window are dropped on each write.
    fn report_tokens(&mut self, now: i64, tokens: u64) {
        if tokens > 0 && self.config.tpm > 0 {
            while self
                .token_times
                .front()
                .is_some_and(|(ts, _)| now - ts >= RPM_WINDOW_MS)
            {
                self.token_times.pop_front();
            }
            self.token_times.push_back((now, tokens));
        }
    }

    fn report_error(&mut self, now: i64, rate_limit: bool) {
        self.total_requests += 1;
        self.total_errors += 1;
        self.consecutive_errors += 1;
        self.recent_errors.push(now);
        if rate_limit {
            self.total_rate_limited += 1;
            // 1 s, 2 s, 4 s, … capped at a minute.
            let exp = self.consecutive_errors.saturating_sub(1).min(16);
            let backoff = (1000_i64 << exp).min(MAX_BACKOFF_MS);
            self.backoff_until = now + backoff;
            tracing::warn!(provider = %self.provider, backoff_ms = backoff, consecutive_errors = self.consecutive_errors, "Rate limit backoff triggered");
            if self.config.adaptive {
                self.effective_max = (self.effective_max / 2).max(1);
                tracing::warn!(provider = %self.provider, new_max = self.effective_max, "Adaptive concurrency decreased after rate limit");
            }
        }
    }

    fn has_token_budget(&mut self, now: i64, estimated: u64) -> bool {
        if self.config.tpm == 0 {
            return true;
        }
        self.token_times.retain(|(ts, _)| now - ts < RPM_WINDOW_MS);
        let used: u64 = self.token_times.iter().map(|(_, n)| n).sum();
        used + estimated <= self.config.tpm
    }

    fn try_adaptive_increase(&mut self, now: i64) {
        if now - self.last_adaptive_increase < ADAPTIVE_INCREASE_INTERVAL_MS {
            return;
        }
        if self
            .recent_errors
            .iter()
            .any(|ts| now - ts < ERROR_WINDOW_MS)
        {
            return;
        }
        let max_allowed = self.base_max * 2;
        if self.effective_max < max_allowed {
            self.effective_max = (self.effective_max + 1).min(max_allowed);
            self.last_adaptive_increase = now;
            tracing::debug!(provider = %self.provider, new_max = self.effective_max, "Adaptive concurrency increased");
            self.drain(now);
        }
    }

    fn update_config(&mut self, o: RateLimitOverrides) {
        let c = &mut self.config;
        c.rpm = o.rpm.unwrap_or(c.rpm);
        c.tpm = o.tpm.unwrap_or(c.tpm);
        c.min_delay_ms = o.min_delay_ms.unwrap_or(c.min_delay_ms);
        c.adaptive = o.adaptive.unwrap_or(c.adaptive);
        if let Some(max) = o.max_concurrency {
            c.max_concurrency = max;
            self.base_max = max;
            self.effective_max = self.effective_max.min(max * 2);
        }
    }

    fn stats(&mut self, now: i64) -> RateLimitStats {
        self.request_times.retain(|ts| now - ts < RPM_WINDOW_MS);
        self.recent_errors.retain(|ts| now - ts < ERROR_WINDOW_MS);
        #[allow(clippy::cast_precision_loss)]
        let error_rate = if self.total_requests > 0 {
            self.recent_errors.len() as f64 / self.total_requests as f64
        } else {
            0.0
        };
        let mut sorted: Vec<u64> = self.latencies.iter().copied().collect();
        sorted.sort_unstable();
        let percentile = |p: usize| {
            // Math.ceil(p / 100 * n) - 1, floored at 0.
            let idx = (p * sorted.len()).div_ceil(100).saturating_sub(1);
            sorted.get(idx).copied()
        };
        RateLimitStats {
            provider: self.provider.clone(),
            current_concurrency: self.active,
            effective_max_concurrency: self.effective_max,
            queue_depth: self.queue.len(),
            rpm: RpmStats {
                current: self.request_times.len(),
                limit: self.config.rpm,
            },
            backoff_until: (self.backoff_until > now).then_some(self.backoff_until),
            idle_ms: if self.active > 0 || !self.queue.is_empty() {
                Some(0)
            } else if self.last_request == 0 {
                None
            } else {
                Some(now - self.last_request.max(self.last_release))
            },
            metrics: Metrics {
                total_requests: self.total_requests,
                total_errors: self.total_errors,
                total_rate_limited: self.total_rate_limited,
                error_rate,
                latency_p50: percentile(50),
                latency_p95: percentile(95),
                latency_p99: percentile(99),
            },
        }
    }
}

struct State {
    // Vec keeps Node's Map insertion order for `all_stats`; index by name.
    limiters: Vec<Limiter>,
    index: HashMap<String, usize>,
    global: u32,
    global_max: u32,
    queue_timeout_ms: i64,
    next_waiter: u64,
}

impl State {
    fn limiter(&mut self, provider: &str) -> &mut Limiter {
        let i = *self.index.entry(provider.to_owned()).or_insert_with(|| {
            self.limiters.push(Limiter::new(provider));
            self.limiters.len() - 1
        });
        &mut self.limiters[i]
    }
}

struct Shared {
    clock: Clock,
    state: Mutex<State>,
}

impl Shared {
    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Losing a counter update to a panic elsewhere matters less than
        // stopping every model call; keep going.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Node's `RateLimitManager`: one limiter per rate-limit key, created on first
/// use, plus a global concurrency cap. Cheap to clone; clones share state.
#[derive(Clone)]
#[allow(missing_debug_implementations)]
pub struct RateLimitManager {
    shared: Arc<Shared>,
}

impl Default for RateLimitManager {
    fn default() -> Self {
        Self::new(crate::breaker::system_clock(), None, None)
    }
}

fn wait(ms: i64) -> tokio::time::Sleep {
    tokio::time::sleep(wait_duration(ms))
}

impl RateLimitManager {
    /// `globalMaxConcurrency` defaults to 50, `queueTimeout` to 30 s.
    #[must_use]
    pub fn new(clock: Clock, global_max: Option<u32>, queue_timeout_ms: Option<i64>) -> Self {
        Self {
            shared: Arc::new(Shared {
                clock,
                state: Mutex::new(State {
                    limiters: Vec::new(),
                    index: HashMap::new(),
                    global: 0,
                    global_max: global_max.unwrap_or(50),
                    queue_timeout_ms: queue_timeout_ms.unwrap_or(DEFAULT_QUEUE_TIMEOUT_MS),
                    next_waiter: 0,
                }),
            }),
        }
    }

    fn err(provider: &str, reason: String, retry_after_ms: i64) -> RateLimitError {
        RateLimitError {
            provider: provider.to_owned(),
            reason,
            retry_after_ms,
        }
    }

    /// `acquire`: resolves once the request may start. Release the token
    /// (or drop it) when the request ends.
    ///
    /// # Errors
    /// The global cap is reached, the backoff outlasts the queue timeout, the
    /// RPM window stays full, or the queue times out.
    pub async fn acquire(
        &self,
        provider: &str,
        priority: Priority,
    ) -> Result<RateLimitToken, RateLimitError> {
        let sh = &self.shared;
        let timeout = {
            let mut st = sh.lock();
            if st.global >= st.global_max {
                let max = st.global_max;
                return Err(Self::err(
                    provider,
                    format!("Global concurrency limit reached ({max})"),
                    1000,
                ));
            }
            st.limiter(provider);
            st.queue_timeout_ms
        };

        // Backoff.
        let now = sh.now();
        let backoff_until = sh.lock().limiter(provider).backoff_until;
        if backoff_until > now {
            let wait_ms = backoff_until - now;
            if wait_ms > timeout {
                let secs = (wait_ms + 999) / 1000;
                return Err(Self::err(
                    provider,
                    format!("Provider in backoff for {secs}s"),
                    wait_ms,
                ));
            }
            wait(wait_ms).await;
        }

        self.wait_for_rpm(provider, timeout).await?;

        // Minimum delay between request starts.
        let (min_delay, last) = {
            let mut st = sh.lock();
            let l = st.limiter(provider);
            (l.config.min_delay_ms, l.last_request)
        };
        if min_delay > 0 {
            let elapsed = sh.now() - last;
            if elapsed < min_delay {
                wait(min_delay - elapsed).await;
            }
        }

        // Semaphore, or the queue.
        let (rx, id) = {
            let now = sh.now();
            let mut st = sh.lock();
            st.next_waiter += 1;
            let id = st.next_waiter;
            let l = st.limiter(provider);
            if l.active < l.effective_max {
                l.take_slot(now);
                st.global += 1;
                return Ok(self.token(provider, true));
            }
            let token = self.token(provider, false);
            let (grant, rx) = oneshot::channel();
            let at = match priority {
                Priority::Background => l.queue.len(),
                Priority::Interactive => l
                    .queue
                    .iter()
                    .position(|w| w.priority == Priority::Background)
                    .unwrap_or(l.queue.len()),
            };
            l.queue.insert(
                at,
                Waiter {
                    id,
                    priority,
                    token,
                    grant,
                },
            );
            (rx, id)
        };
        let _dequeue = Dequeue(sh, provider, id);
        let mut rx = rx;
        let granted =
            if let Ok(Ok(token)) = tokio::time::timeout(wait_duration(timeout), &mut rx).await {
                Some(token)
            } else {
                let mut st = sh.lock();
                let l = st.limiter(provider);
                if let Some(i) = l.queue.iter().position(|w| w.id == id) {
                    l.queue.remove(i);
                    let depth = l.queue.len() + 1;
                    return Err(Self::err(
                        provider,
                        format!("Queue timeout after {timeout}ms (depth: {depth})"),
                        0,
                    ));
                }
                drop(st);
                // Granted as the timeout fired: the slot is ours.
                rx.try_recv().ok()
            };
        // Unreachable while `self` lives: only a drain drops a queued sender.
        let Some(mut token) = granted else {
            return Err(Self::err(provider, "Limiter closed".into(), 0));
        };
        sh.lock().global += 1;
        token.global = true;
        Ok(token)
    }

    /// `waitForRpm`.
    async fn wait_for_rpm(&self, provider: &str, timeout: i64) -> Result<(), RateLimitError> {
        let sh = &self.shared;
        let deadline = sh.now() + timeout;
        loop {
            let now = sh.now();
            if now >= deadline {
                break;
            }
            let wait_ms = {
                let mut st = sh.lock();
                let l = st.limiter(provider);
                if l.config.rpm == 0 {
                    return Ok(());
                }
                l.request_times.retain(|ts| now - ts < RPM_WINDOW_MS);
                if l.request_times.len() < l.config.rpm as usize {
                    return Ok(());
                }
                (l.request_times[0] + RPM_WINDOW_MS - now + 10).min(deadline - now)
            };
            if wait_ms <= 0 {
                break;
            }
            wait(wait_ms).await;
        }
        let mut st = sh.lock();
        let rpm = st.limiter(provider).config.rpm;
        if rpm == 0 {
            return Ok(());
        }
        Err(Self::err(
            provider,
            format!("RPM limit ({rpm}/min) exceeded, queue timeout"),
            0,
        ))
    }

    /// A token for `provider`; `held` false makes it inert until granted.
    fn token(&self, provider: &str, held: bool) -> RateLimitToken {
        RateLimitToken {
            shared: self.shared.clone(),
            provider: provider.to_owned(),
            global: held,
            released: !held,
        }
    }

    /// `hasTokenBudget`.
    #[must_use]
    pub fn has_token_budget(&self, provider: &str, estimated_tokens: u64) -> bool {
        let now = self.shared.now();
        self.shared
            .lock()
            .limiter(provider)
            .has_token_budget(now, estimated_tokens)
    }

    /// `tokenWindowSize`: entries held in the TPM window.
    #[must_use]
    pub fn token_window_size(&self, provider: &str) -> usize {
        self.shared.lock().limiter(provider).token_times.len()
    }

    /// `getProviderStats`.
    #[must_use]
    pub fn stats(&self, provider: &str) -> RateLimitStats {
        let now = self.shared.now();
        self.shared.lock().limiter(provider).stats(now)
    }

    /// `getAllStats`, in creation order.
    #[must_use]
    pub fn all_stats(&self) -> Vec<RateLimitStats> {
        let now = self.shared.now();
        let mut st = self.shared.lock();
        st.limiters.iter_mut().map(|l| l.stats(now)).collect()
    }

    /// `updateProviderConfig`.
    pub fn update_provider_config(&self, provider: &str, overrides: RateLimitOverrides) {
        self.shared
            .lock()
            .limiter(provider)
            .update_config(overrides);
    }

    /// `updateGlobalConfig`.
    pub fn update_global_config(&self, global_max: Option<u32>, queue_timeout_ms: Option<i64>) {
        let mut st = self.shared.lock();
        st.global_max = global_max.unwrap_or(st.global_max);
        st.queue_timeout_ms = queue_timeout_ms.unwrap_or(st.queue_timeout_ms);
    }
}

/// Removes a waiter (by id) from a provider's queue when `acquire` ends, also
/// when it is cancelled: left queued, its token's `Arc<Shared>` would form a
/// cycle that only a drain breaks, and a full limiter never drains. No-op once
/// granted or timed out. Created after `rx`, so it drops first: a grant already
/// sent is then released by the receiver's drop, outside this lock.
struct Dequeue<'a>(&'a Shared, &'a str, u64);

impl Drop for Dequeue<'_> {
    fn drop(&mut self) {
        let Self(shared, provider, id) = *self;
        let mut st = shared.lock();
        let l = st.limiter(provider);
        if let Some(i) = l.queue.iter().position(|w| w.id == id) {
            // Its token is unheld: dropping it does not lock.
            l.queue.remove(i);
        }
    }
}

fn wait_duration(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// Node's `RateLimitToken`: a held slot. Released once, by
/// [`RateLimitToken::release`] or on drop.
#[allow(missing_debug_implementations)]
pub struct RateLimitToken {
    shared: Arc<Shared>,
    provider: String,
    /// Counted against the global cap.
    global: bool,
    released: bool,
}

impl RateLimitToken {
    fn with(&self, f: impl FnOnce(&mut Limiter, i64)) {
        let now = self.shared.now();
        f(self.shared.lock().limiter(&self.provider), now);
    }

    /// `reportSuccess`: latency, tokens against the TPM window, adaptive increase.
    pub fn report_success(&self, latency_ms: u64, tokens_used: u64) {
        self.with(|l, now| l.report_success(now, latency_ms, tokens_used));
    }

    /// `reportError`: a rate limit backs off and halves adaptive concurrency.
    pub fn report_error(&self, rate_limit: bool) {
        self.with(|l, now| l.report_error(now, rate_limit));
    }

    /// `reportTokens`: tokens of a request that neither succeeded nor failed.
    pub fn report_tokens(&self, tokens_used: u64) {
        self.with(|l, now| l.report_tokens(now, tokens_used));
    }

    /// `release`; later calls do nothing.
    pub fn release(&mut self) {
        if std::mem::replace(&mut self.released, true) {
            return;
        }
        let now = self.shared.now();
        let mut st = self.shared.lock();
        st.limiter(&self.provider).release(now);
        if self.global {
            st.global = st.global.saturating_sub(1);
        }
    }
}

impl Drop for RateLimitToken {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tokio::time::Instant;

    /// Milliseconds on tokio's (pausable) clock, from 1000 s.
    fn tokio_clock() -> Clock {
        let base = Instant::now();
        Arc::new(move || 1_000_000 + i64::try_from(base.elapsed().as_millis()).unwrap())
    }

    #[test]
    fn priority_of_request_types() {
        assert_eq!(
            request_priority(None, Some("compaction")),
            Priority::Background
        );
        assert_eq!(request_priority(None, Some("chat")), Priority::Interactive);
        assert_eq!(request_priority(None, None), Priority::Interactive);
        assert_eq!(
            request_priority(Some(Priority::Interactive), Some("memory_extraction")),
            Priority::Interactive
        );
    }

    #[tokio::test(start_paused = true)]
    async fn queued_request_times_out_with_node_wording() {
        let m = RateLimitManager::new(tokio_clock(), None, Some(500));
        m.update_provider_config(
            "p",
            RateLimitOverrides {
                max_concurrency: Some(1),
                ..RateLimitOverrides::default()
            },
        );
        // A lowered limit caps the effective one at twice the new base, as in Node.
        let _a = m.acquire("p", Priority::Interactive).await.unwrap();
        let _b = m.acquire("p", Priority::Interactive).await.unwrap();
        let err = m.acquire("p", Priority::Interactive).await.err().unwrap();
        assert_eq!(
            err.to_string(),
            "[p] Rate limit: Queue timeout after 500ms (depth: 1)"
        );
        assert_eq!(m.stats("p").queue_depth, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_and_min_delay_wait_on_the_clock() {
        let m = RateLimitManager::new(tokio_clock(), None, None);
        let t = m
            .acquire("cli-claude", Priority::Interactive)
            .await
            .unwrap();
        t.report_error(true);
        drop(t);
        let start = Instant::now();
        // 1 s backoff, then the 2 s minimum delay since the last start.
        let _t = m
            .acquire("cli-claude", Priority::Interactive)
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn full_rpm_window_waits_for_the_oldest_request() {
        let m = RateLimitManager::new(tokio_clock(), None, Some(120_000));
        m.update_provider_config(
            "p",
            RateLimitOverrides {
                rpm: Some(1),
                ..RateLimitOverrides::default()
            },
        );
        drop(m.acquire("p", Priority::Interactive).await.unwrap());
        let start = Instant::now();
        drop(m.acquire("p", Priority::Interactive).await.unwrap());
        assert_eq!(start.elapsed(), Duration::from_millis(60_010));
        // A queue timeout shorter than the window fails instead.
        m.update_global_config(None, Some(1000));
        let err = m.acquire("p", Priority::Interactive).await.err().unwrap();
        assert_eq!(err.reason, "RPM limit (1/min) exceeded, queue timeout");
    }

    #[tokio::test]
    async fn dropped_waiter_gives_its_slot_back() {
        let m = RateLimitManager::new(tokio_clock(), None, None);
        m.update_provider_config(
            "p",
            RateLimitOverrides {
                max_concurrency: Some(1),
                adaptive: Some(false),
                ..RateLimitOverrides::default()
            },
        );
        let held = [
            m.acquire("p", Priority::Interactive).await.unwrap(),
            m.acquire("p", Priority::Interactive).await.unwrap(),
        ];
        let waiter = tokio::spawn({
            let m = m.clone();
            async move { m.acquire("p", Priority::Interactive).await.map(drop) }
        });
        tokio::task::yield_now().await;
        assert_eq!(m.stats("p").queue_depth, 1);
        waiter.abort();
        let _ = waiter.await;
        drop(held);
        let s = m.stats("p");
        assert_eq!((s.current_concurrency, s.queue_depth), (0, 0));
        assert!(m.acquire("p", Priority::Interactive).await.is_ok());
    }

    #[tokio::test]
    async fn cancelled_waiter_on_a_full_limiter_frees_the_manager() {
        let m = RateLimitManager::new(tokio_clock(), None, None);
        m.update_provider_config(
            "p",
            RateLimitOverrides {
                max_concurrency: Some(0),
                adaptive: Some(false),
                ..RateLimitOverrides::default()
            },
        );
        let waiter = tokio::spawn({
            let m = m.clone();
            async move { m.acquire("p", Priority::Interactive).await.map(drop) }
        });
        tokio::task::yield_now().await;
        assert_eq!(m.stats("p").queue_depth, 1);
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        // No drain ever runs at zero capacity: only the cancellation dequeues.
        assert_eq!(m.stats("p").queue_depth, 0);
        let shared = Arc::downgrade(&m.shared);
        drop(m);
        assert!(shared.upgrade().is_none(), "limiter state leaked");
    }
}
