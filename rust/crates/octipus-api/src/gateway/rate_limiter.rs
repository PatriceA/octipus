//! `src/core/gateway/rate-limiter.ts`: sliding-window counters per
//! connection (or shared rate key) and message type.

use std::collections::HashMap;

/// Limit and window of one action. Every connection is `user` trust; the
/// `agent` column of Node's table equals it except for `chat.send`, which no
/// socket reaches with `agent` trust (protocol.ts: trust never widens).
fn config(action: &str) -> (usize, i64) {
    match action {
        "chat.send" | "subscribe" | "room.post" => (30, 60_000),
        "room.typing" => (20, 60_000),
        "doc.update" | "doc.awareness" => (1000, 1000),
        "remote.frame" => (60, 1000),
        // `command` and `default`.
        _ => (60, 60_000),
    }
}

/// How long the sweep keeps a timestamp (Node's cleanup: 300 s).
const SWEEP_KEEP_MS: i64 = 300_000;

#[derive(Debug, Default)]
pub struct RateLimiter {
    windows: HashMap<String, Vec<i64>>,
}

impl RateLimiter {
    /// `check` at `now`: `Ok(())` and the request counted, or the
    /// milliseconds until the oldest request in the window expires.
    ///
    /// # Errors
    /// `Err(retry_after_ms)` when the window is full.
    pub fn check(&mut self, key: &str, action: &str, now: i64) -> Result<(), i64> {
        let (limit, window) = config(action);
        let stamps = self.windows.entry(format!("{key}:{action}")).or_default();
        stamps.retain(|t| *t > now - window);
        if stamps.len() >= limit {
            return Err((stamps[0] + window - now).max(0));
        }
        stamps.push(now);
        Ok(())
    }

    /// `removeConnection`: drop every window of `key`.
    pub fn remove(&mut self, key: &str) {
        let prefix = format!("{key}:");
        self.windows.retain(|k, _| !k.starts_with(&prefix));
    }

    /// The 5-minute sweep: forget windows with nothing left in 300 s.
    pub fn sweep(&mut self, now: i64) {
        self.windows.retain(|_, stamps| {
            stamps.retain(|t| *t > now - SWEEP_KEEP_MS);
            !stamps.is_empty()
        });
    }

    pub fn clear(&mut self) {
        self.windows.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_fills_then_frees_with_retry_after() {
        let mut r = RateLimiter::default();
        for i in 0..30 {
            assert_eq!(r.check("c", "chat.send", 1_000 + i), Ok(()));
        }
        assert_eq!(r.check("c", "chat.send", 2_000), Err(59_000));
        // Another action or key has its own window.
        assert_eq!(r.check("c", "ping", 2_000), Ok(()));
        assert_eq!(r.check("d", "chat.send", 2_000), Ok(()));
        // The oldest leaves the window exactly `retry_after` later.
        assert_eq!(r.check("c", "chat.send", 60_999), Err(1));
        assert_eq!(r.check("c", "chat.send", 61_000), Ok(()));
        r.remove("c");
        assert_eq!(r.windows.keys().filter(|k| k.starts_with("c:")).count(), 0);
    }

    #[test]
    fn every_action_limit_expires_exactly_and_refusals_do_not_extend_it() {
        for (action, limit, window) in [
            ("chat.send", 30, 60_000),
            ("subscribe", 30, 60_000),
            ("room.post", 30, 60_000),
            ("room.typing", 20, 60_000),
            ("doc.update", 1000, 1000),
            ("doc.awareness", 1000, 1000),
            ("remote.frame", 60, 1000),
            ("command", 60, 60_000),
            ("unknown", 60, 60_000),
            ("", 60, 60_000),
        ] {
            let mut r = RateLimiter::default();
            for _ in 0..limit {
                assert_eq!(r.check("c", action, 0), Ok(()), "{action}");
            }
            assert_eq!(r.check("c", action, 0), Err(window), "{action}");
            assert_eq!(r.check("c", action, window - 1), Err(1), "{action}");
            for _ in 0..limit {
                assert_eq!(r.check("c", action, window), Ok(()), "{action}");
            }
            assert_eq!(r.check("c", action, window), Err(window), "{action}");
        }
    }

    #[test]
    fn remove_sweep_and_clear_preserve_other_connections_until_the_boundary() {
        let mut r = RateLimiter::default();
        for key in ["c", "c2"] {
            assert_eq!(r.check(key, "command", 0), Ok(()));
        }
        r.remove("missing");
        r.remove("c");
        assert_eq!(r.windows.len(), 1);
        assert!(r.windows.contains_key("c2:command"));
        r.sweep(SWEEP_KEEP_MS - 1);
        assert_eq!(r.windows.len(), 1);
        r.sweep(SWEEP_KEEP_MS);
        assert!(r.windows.is_empty());
        assert_eq!(r.check("c", "command", SWEEP_KEEP_MS), Ok(()));
        r.clear();
        r.clear();
        assert!(r.windows.is_empty());
    }
}
