//! A node's active wall clock: elapsed time minus the time it spent paused
//! (`pausedMs` in `src/core/agent-worker.ts` and `cli-agent-worker.ts`).
//!
//! A worker pauses its clock while it waits on the user (an approval or a
//! question) and while it waits on children (an awaited `spawn_child`, a
//! `collect_children`). Neither is the worker's own work, so neither may run
//! out its wall-clock cap. Pauses nest: the clock runs again once the last
//! open pause ends (the CLI worker's set of pause reasons).

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
// tokio's clock, so paused-time tests can drive it.
use tokio::time::Instant;

#[derive(Debug)]
struct State {
    /// Closed pauses plus credited waits.
    paused: Duration,
    open: u32,
    open_since: Option<Instant>,
}

/// See the module docs.
#[derive(Debug)]
pub struct ActiveClock {
    started: Instant,
    state: Mutex<State>,
    /// Woken when the last open pause ends or time is credited.
    resumed: Notify,
}

impl Default for ActiveClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ActiveClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            state: Mutex::new(State {
                paused: Duration::ZERO,
                open: 0,
                open_since: None,
            }),
            resumed: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Pause until the guard drops (`setPause(reason, true)`); settles on
    /// every exit, including a dropped future.
    #[must_use]
    pub fn pause(&self) -> PauseGuard<'_> {
        let mut s = self.lock();
        if s.open == 0 {
            s.open_since = Some(Instant::now());
        }
        s.open += 1;
        PauseGuard(self)
    }

    fn resume(&self) {
        let mut s = self.lock();
        s.open = s.open.saturating_sub(1);
        if s.open == 0
            && let Some(since) = s.open_since.take()
        {
            s.paused += since.elapsed();
            drop(s);
            self.resumed.notify_waiters();
        }
    }

    /// Credit a wait measured elsewhere (`addPausedMs`).
    pub fn add_paused(&self, d: Duration) {
        self.lock().paused += d;
        self.resumed.notify_waiters();
    }

    /// Whether a pause is open.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.lock().open > 0
    }

    /// `elapsed()`: wall time since start minus every pause, the open one
    /// included.
    #[must_use]
    pub fn active(&self) -> Duration {
        let s = self.lock();
        let open = s.open_since.map_or(Duration::ZERO, |t| t.elapsed());
        self.started.elapsed().saturating_sub(s.paused + open)
    }

    /// Resolves once the active time reaches `cap`. Never while paused.
    pub async fn expired(&self, cap: Duration) {
        loop {
            // Register before reading, so a resume between the two wakes us.
            let resumed = self.resumed.notified();
            tokio::pin!(resumed);
            resumed.as_mut().enable();
            if self.is_paused() {
                resumed.await;
                continue;
            }
            let left = cap.saturating_sub(self.active());
            if left.is_zero() {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep(left) => {}
                () = resumed => {}
            }
        }
    }
}

/// An open pause; dropping it resumes the clock.
#[derive(Debug)]
pub struct PauseGuard<'a>(&'a ActiveClock);

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        self.0.resume();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn pauses_nest_and_do_not_count() {
        let c = ActiveClock::new();
        tokio::time::advance(Duration::from_secs(1)).await;
        let a = c.pause();
        let b = c.pause();
        tokio::time::advance(Duration::from_secs(5)).await;
        drop(a);
        assert!(c.is_paused());
        tokio::time::advance(Duration::from_secs(5)).await;
        drop(b);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(c.active(), Duration::from_secs(2));
        c.add_paused(Duration::from_secs(1));
        assert_eq!(c.active(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_waits_out_a_pause() {
        let c = ActiveClock::new();
        let start = Instant::now();
        {
            let _p = c.pause();
            let expired = c.expired(Duration::from_secs(10));
            tokio::pin!(expired);
            // 60 s paused: the 10 s cap must not fire.
            assert!(
                tokio::time::timeout(Duration::from_mins(1), expired.as_mut())
                    .await
                    .is_err()
            );
        }
        c.expired(Duration::from_secs(10)).await;
        assert_eq!(start.elapsed(), Duration::from_secs(70));
    }
}
