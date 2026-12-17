//! Per-server circuit breaker for MCP tool calls (src/mcp/circuit-breaker.ts):
//! trips after 3 consecutive failures, cools down 60 s, doubling per failed
//! probe up to 5 min.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const FAILURE_THRESHOLD: u32 = 3;
const INITIAL_COOLDOWN: Duration = Duration::from_mins(1);
const MAX_COOLDOWN: Duration = Duration::from_mins(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Closed,
    Open,
    HalfOpen,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

struct Circuit {
    state: State,
    failures: u32,
    cooldown: Duration,
    opened_at: Option<Instant>,
}

impl Circuit {
    fn new() -> Self {
        Self {
            state: State::Closed,
            failures: 0,
            cooldown: INITIAL_COOLDOWN,
            opened_at: None,
        }
    }

    fn elapsed(&self) -> Duration {
        self.opened_at.map_or(Duration::MAX, |t| t.elapsed())
    }
}

/// `McpCircuitBreaker`; circuits kept in first-use order (`getAllStates`).
#[derive(Default)]
pub struct Breaker(Mutex<Vec<(String, Circuit)>>);

impl Breaker {
    fn with<T>(&self, id: &str, f: impl FnOnce(&mut Circuit) -> T) -> T {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let i = all.iter().position(|(k, _)| k == id).unwrap_or_else(|| {
            all.push((id.to_owned(), Circuit::new()));
            all.len() - 1
        });
        f(&mut all[i].1)
    }

    /// `canCall`: an open circuit past its cooldown turns half-open.
    pub fn can_call(&self, id: &str) -> bool {
        self.with(id, |c| match c.state {
            State::Closed | State::HalfOpen => true,
            State::Open if c.elapsed() >= c.cooldown => {
                c.state = State::HalfOpen;
                true
            }
            State::Open => false,
        })
    }

    /// `recordSuccess`.
    pub fn record_success(&self, id: &str) {
        self.with(id, |c| {
            c.state = State::Closed;
            c.failures = 0;
            c.cooldown = INITIAL_COOLDOWN;
        });
    }

    /// `recordFailure`.
    pub fn record_failure(&self, id: &str) {
        self.with(id, |c| {
            if c.state == State::HalfOpen {
                c.state = State::Open;
                c.opened_at = Some(Instant::now());
                c.cooldown = (c.cooldown * 2).min(MAX_COOLDOWN);
                tracing::warn!(
                    server_id = id,
                    cooldown_ms = c.cooldown.as_millis(),
                    "MCP circuit probe failed, extending cooldown"
                );
                return;
            }
            c.failures += 1;
            if c.failures >= FAILURE_THRESHOLD && c.state == State::Closed {
                c.state = State::Open;
                c.opened_at = Some(Instant::now());
                c.cooldown = INITIAL_COOLDOWN;
                tracing::warn!(server_id = id, failures = c.failures, "MCP circuit opened");
            }
        });
    }

    /// `reset` (admin action).
    pub fn reset(&self, id: &str) {
        self.with(id, |c| *c = Circuit::new());
    }

    /// `getState`: `{state, failureCount, cooldownRemainingMs}`.
    pub fn state(&self, id: &str) -> Value {
        self.with(id, |c| view(c))
    }

    /// `getAllStates`.
    pub fn all(&self) -> Vec<Value> {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.iter()
            .map(|(id, c)| {
                let mut m = serde_json::Map::new();
                m.insert("serverId".into(), Value::from(id.as_str()));
                if let Value::Object(rest) = view(c) {
                    m.extend(rest);
                }
                Value::Object(m)
            })
            .collect()
    }
}

fn view(c: &Circuit) -> Value {
    let remaining = if c.state == State::Open {
        c.cooldown.saturating_sub(c.elapsed()).as_millis()
    } else {
        0
    };
    json!({ "state": c.state.name(), "failureCount": c.failures, "cooldownRemainingMs": u64::try_from(remaining).unwrap_or(u64::MAX) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trips_after_three_and_resets() {
        let b = Breaker::default();
        for _ in 0..3 {
            assert!(b.can_call("s"));
            b.record_failure("s");
        }
        assert!(!b.can_call("s"));
        assert_eq!(b.state("s")["state"], "open");
        assert!(b.state("s")["cooldownRemainingMs"].as_u64().unwrap() > 59_000);
        b.reset("s");
        assert_eq!(
            b.all(),
            vec![
                json!({"serverId": "s", "state": "closed", "failureCount": 0, "cooldownRemainingMs": 0})
            ]
        );
    }
}
