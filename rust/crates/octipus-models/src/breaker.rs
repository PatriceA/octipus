//! Per-provider circuit breakers, ported from `src/models/circuit-breaker.ts`.
//!
//! - **closed**: requests pass; failures are counted.
//! - **open**: requests are rejected until `reset_timeout_ms` has passed.
//! - **half-open**: `half_open_requests` probes pass; a success closes the
//!   circuit, a failure re-opens it.
//!
//! The circuit opens after `failure_threshold` consecutive failures, or when at
//! least 10 results in the sliding window have an error rate of at least
//! `error_rate_threshold`. Time comes from an injectable millisecond clock so
//! the state machine is testable; Node reads `Date.now()`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;

/// Milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug, Clone, Copy)]
pub struct BreakerConfig {
    pub failure_threshold: u32,
    pub error_rate_threshold: f64,
    pub window_ms: i64,
    pub reset_timeout_ms: i64,
    pub half_open_requests: u32,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            error_rate_threshold: 0.5,
            window_ms: 60_000,
            reset_timeout_ms: 30_000,
            half_open_requests: 1,
        }
    }
}

/// Node's `CircuitBreakerStatus`; serialises to the same JSON.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakerStatus {
    pub provider: String,
    pub state: CircuitState,
    pub failures: u32,
    pub successes: usize,
    pub last_failure_at: Option<i64>,
    pub last_success_at: Option<i64>,
    pub opened_at: Option<i64>,
    pub next_retry_at: Option<i64>,
}

/// Node's `CircuitOpenError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("[{provider}] Circuit breaker is open — provider unavailable, retry in {retry_in_s}s")]
pub struct CircuitOpenError {
    pub provider: String,
    pub next_retry_at: i64,
    pub retry_in_s: i64,
}

#[derive(Debug)]
struct Breaker {
    provider: String,
    config: BreakerConfig,
    state: CircuitState,
    consecutive_failures: u32,
    half_open_allowed: u32,
    // 0 = never, as in Node (`|| null` in the status).
    opened_at: i64,
    last_failure_at: i64,
    last_success_at: i64,
    results: Vec<(i64, bool)>,
}

const fn non_zero(t: i64) -> Option<i64> {
    if t == 0 { None } else { Some(t) }
}

impl Breaker {
    fn new(provider: &str, config: BreakerConfig) -> Self {
        Self {
            provider: provider.to_owned(),
            config,
            state: CircuitState::Closed,
            consecutive_failures: 0,
            half_open_allowed: 0,
            opened_at: 0,
            last_failure_at: 0,
            last_success_at: 0,
            results: Vec::new(),
        }
    }

    fn is_allowed(&mut self, now: i64) -> bool {
        self.evaluate(now);
        match self.state {
            CircuitState::Closed => true,
            CircuitState::HalfOpen if self.half_open_allowed > 0 => {
                self.half_open_allowed -= 1;
                true
            }
            CircuitState::Open | CircuitState::HalfOpen => false,
        }
    }

    fn record_success(&mut self, now: i64) {
        self.results.push((now, true));
        self.last_success_at = now;
        self.consecutive_failures = 0;
        self.cleanup(now);
        if self.state == CircuitState::HalfOpen {
            self.transition(CircuitState::Closed, now);
        }
    }

    fn record_failure(&mut self, now: i64) {
        self.results.push((now, false));
        self.last_failure_at = now;
        self.consecutive_failures += 1;
        self.cleanup(now);
        match self.state {
            CircuitState::HalfOpen => self.transition(CircuitState::Open, now),
            CircuitState::Closed => {
                if self.consecutive_failures >= self.config.failure_threshold {
                    self.transition(CircuitState::Open, now);
                } else if self.results.len() >= 10 {
                    let failures = self.results.iter().filter(|(_, ok)| !ok).count();
                    #[allow(clippy::cast_precision_loss)] // window sizes are tiny
                    let rate = failures as f64 / self.results.len() as f64;
                    if rate >= self.config.error_rate_threshold {
                        self.transition(CircuitState::Open, now);
                    }
                }
            }
            CircuitState::Open => {}
        }
    }

    fn status(&mut self, now: i64) -> BreakerStatus {
        self.evaluate(now);
        BreakerStatus {
            provider: self.provider.clone(),
            state: self.state,
            failures: self.consecutive_failures,
            // Counts the window as of the last record, like Node.
            successes: self.results.iter().filter(|(_, ok)| *ok).count(),
            last_failure_at: non_zero(self.last_failure_at),
            last_success_at: non_zero(self.last_success_at),
            opened_at: non_zero(self.opened_at),
            next_retry_at: (self.state == CircuitState::Open)
                .then(|| self.opened_at + self.config.reset_timeout_ms),
        }
    }

    fn reset(&mut self, now: i64) {
        self.transition(CircuitState::Closed, now);
        self.consecutive_failures = 0;
        self.results.clear();
    }

    fn evaluate(&mut self, now: i64) {
        if self.state == CircuitState::Open && now - self.opened_at >= self.config.reset_timeout_ms
        {
            self.transition(CircuitState::HalfOpen, now);
        }
    }

    fn transition(&mut self, state: CircuitState, now: i64) {
        let from = self.state;
        self.state = state;
        match state {
            CircuitState::Open => {
                self.opened_at = now;
                tracing::warn!(provider = %self.provider, ?from, consecutive_failures = self.consecutive_failures,
                    reset_timeout_ms = self.config.reset_timeout_ms, "Circuit breaker OPENED — provider failing");
            }
            CircuitState::HalfOpen => {
                self.half_open_allowed = self.config.half_open_requests;
                tracing::info!(provider = %self.provider, allowed_requests = self.half_open_allowed,
                    "Circuit breaker HALF-OPEN — testing recovery");
            }
            CircuitState::Closed => {
                tracing::info!(provider = %self.provider, ?from, "Circuit breaker CLOSED — provider recovered");
            }
        }
    }

    fn cleanup(&mut self, now: i64) {
        let cutoff = now - self.config.window_ms;
        self.results.retain(|(ts, _)| *ts > cutoff);
    }
}

/// Node's `CircuitBreakerRegistry`: one breaker per provider, created on
/// first use and listed in creation order.
pub struct BreakerRegistry {
    clock: Clock,
    config: BreakerConfig,
    // Vec keeps Node's Map insertion order for `all_statuses`; index by name.
    breakers: Mutex<(Vec<Breaker>, HashMap<String, usize>)>,
}

/// `Date.now()`.
pub(crate) fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    })
}

impl Default for BreakerRegistry {
    fn default() -> Self {
        Self::new(system_clock(), BreakerConfig::default())
    }
}

impl BreakerRegistry {
    #[must_use]
    pub fn new(clock: Clock, config: BreakerConfig) -> Self {
        Self {
            clock,
            config,
            breakers: Mutex::new((Vec::new(), HashMap::new())),
        }
    }

    fn with<T>(&self, provider: &str, f: impl FnOnce(&mut Breaker, i64) -> T) -> T {
        let now = (self.clock)();
        // A panic while holding the lock cannot leave a breaker half-updated
        // in a way that matters more than losing breaker state; keep going.
        let mut guard = self.breakers.lock().unwrap_or_else(PoisonError::into_inner);
        let (list, index) = &mut *guard;
        let i = *index.entry(provider.to_owned()).or_insert_with(|| {
            list.push(Breaker::new(provider, self.config));
            list.len() - 1
        });
        f(&mut list[i], now)
    }

    /// Node's `checkAllowed`.
    ///
    /// # Errors
    /// [`CircuitOpenError`] when the provider's circuit rejects the request.
    pub fn check_allowed(&self, provider: &str) -> Result<(), CircuitOpenError> {
        self.with(provider, |b, now| {
            if b.is_allowed(now) {
                return Ok(());
            }
            let next_retry_at = b.status(now).next_retry_at.unwrap_or(now + 30_000);
            // ceil((next - now) / 1000), never negative.
            let retry_in_s = (next_retry_at - now).max(0).div_euclid(1000)
                + i64::from((next_retry_at - now).max(0).rem_euclid(1000) != 0);
            Err(CircuitOpenError {
                provider: provider.to_owned(),
                next_retry_at,
                retry_in_s,
            })
        })
    }

    pub fn record_success(&self, provider: &str) {
        self.with(provider, Breaker::record_success);
    }

    pub fn record_failure(&self, provider: &str) {
        self.with(provider, Breaker::record_failure);
    }

    #[must_use]
    pub fn status(&self, provider: &str) -> BreakerStatus {
        self.with(provider, Breaker::status)
    }

    #[must_use]
    pub fn all_statuses(&self) -> Vec<BreakerStatus> {
        let now = (self.clock)();
        let mut guard = self.breakers.lock().unwrap_or_else(PoisonError::into_inner);
        guard.0.iter_mut().map(|b| b.status(now)).collect()
    }

    /// Resets a tracked provider; an unknown provider is not created.
    pub fn reset(&self, provider: &str) {
        let now = (self.clock)();
        let mut guard = self.breakers.lock().unwrap_or_else(PoisonError::into_inner);
        let (list, index) = &mut *guard;
        if let Some(&i) = index.get(provider) {
            list[i].reset(now);
            tracing::info!(provider, "Circuit breaker manually reset");
        }
    }

    pub fn reset_all(&self) {
        let now = (self.clock)();
        let mut guard = self.breakers.lock().unwrap_or_else(PoisonError::into_inner);
        for b in &mut guard.0 {
            b.reset(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn registry() -> (BreakerRegistry, Arc<AtomicI64>) {
        let t = Arc::new(AtomicI64::new(1_000_000));
        let c = t.clone();
        let reg = BreakerRegistry::new(
            Arc::new(move || c.load(Ordering::SeqCst)),
            BreakerConfig::default(),
        );
        (reg, t)
    }

    #[test]
    fn opens_after_consecutive_failures_then_half_open_then_closes() {
        let (reg, t) = registry();
        for _ in 0..4 {
            reg.record_failure("p");
        }
        assert_eq!(reg.status("p").state, CircuitState::Closed);
        reg.record_failure("p");
        let s = reg.status("p");
        assert_eq!(s.state, CircuitState::Open);
        assert_eq!(s.next_retry_at, Some(1_030_000));
        let err = reg.check_allowed("p").unwrap_err();
        assert_eq!(err.retry_in_s, 30);
        assert_eq!(
            err.to_string(),
            "[p] Circuit breaker is open — provider unavailable, retry in 30s"
        );

        t.store(1_030_000, Ordering::SeqCst);
        assert!(reg.check_allowed("p").is_ok(), "one half-open probe");
        let err = reg.check_allowed("p").unwrap_err();
        assert_eq!(
            err.next_retry_at, 1_060_000,
            "no retry time in half-open: now + 30s"
        );
        reg.record_success("p");
        let s = reg.status("p");
        assert_eq!((s.state, s.failures), (CircuitState::Closed, 0));
        assert_eq!(s.opened_at, Some(1_000_000), "openedAt survives closing");
    }

    #[test]
    fn half_open_failure_reopens() {
        let (reg, t) = registry();
        for _ in 0..5 {
            reg.record_failure("p");
        }
        t.store(1_031_000, Ordering::SeqCst);
        assert!(reg.check_allowed("p").is_ok());
        reg.record_failure("p");
        let s = reg.status("p");
        assert_eq!(s.state, CircuitState::Open);
        assert_eq!(s.opened_at, Some(1_031_000));
    }

    #[test]
    fn error_rate_opens_with_ten_results_in_window() {
        let (reg, t) = registry();
        for i in 0..9 {
            if i % 2 == 0 {
                reg.record_failure("p");
            } else {
                reg.record_success("p");
            }
        }
        assert_eq!(reg.status("p").state, CircuitState::Closed, "9 results");
        reg.record_success("p");
        reg.record_failure("p"); // 11 results, 6 failures
        assert_eq!(reg.status("p").state, CircuitState::Open);

        // Results older than the window are dropped on the next record.
        reg.reset("p");
        for _ in 0..9 {
            reg.record_success("q");
        }
        t.fetch_add(60_000, Ordering::SeqCst);
        reg.record_failure("q");
        let s = reg.status("q");
        assert_eq!((s.state, s.successes), (CircuitState::Closed, 0));
    }

    #[test]
    fn reset_and_listing() {
        let (reg, _) = registry();
        reg.reset("unknown");
        assert!(reg.all_statuses().is_empty(), "reset does not create");
        reg.record_failure("b");
        reg.record_success("a");
        let names: Vec<_> = reg.all_statuses().into_iter().map(|s| s.provider).collect();
        assert_eq!(names, ["b", "a"]);
        for _ in 0..5 {
            reg.record_failure("b");
        }
        reg.reset_all();
        let s = reg.status("b");
        assert_eq!(
            (s.state, s.failures, s.successes),
            (CircuitState::Closed, 0, 0)
        );
        assert_eq!(s.last_failure_at, Some(1_000_000));
    }
}
