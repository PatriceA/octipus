//! Mid-run steering (`AgentWorker.steer` / `drainSteeringQueue`): guidance a
//! person sends while a turn runs is queued and reaches the model at its next
//! call. Every steer grants one extra iteration, so guidance arriving during
//! the last turn is still answered instead of dropped. A run that is about to
//! end closes the queue in the same step that finds it empty, so a message is
//! either read by the run or refused, never taken and left lying.

use std::sync::{Arc, Mutex, PoisonError};

use octipus_models::Message;
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct State {
    queue: Vec<(u64, Message)>,
    /// The ticket of the last message taken.
    last: u64,
    /// The run gave its last look: nothing more is taken.
    closed: bool,
    /// Iterations granted by steers not yet taken by the loop.
    granted: usize,
}

/// A cloneable handle to one agent's steering queue.
#[derive(Debug, Clone, Default)]
pub struct Steering(Arc<Mutex<State>>, Arc<Notify>);

impl Steering {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `message` for the next model call. `None`: the run is finishing
    /// and takes no more. The ticket is for [`Self::take_back`].
    #[must_use = "None: the message was not taken"]
    pub fn steer(&self, message: Message) -> Option<u64> {
        let mut s = self.state();
        if s.closed {
            return None;
        }
        s.last += 1;
        let ticket = s.last;
        s.queue.push((ticket, message));
        s.granted += 1;
        drop(s);
        self.1.notify_waiters();
        Some(ticket)
    }

    /// Resolves once guidance is waiting: at once when some already is.
    pub async fn arrived(&self) {
        loop {
            let next = self.1.notified();
            tokio::pin!(next);
            next.as_mut().enable();
            if self.pending() {
                return;
            }
            next.await;
        }
    }

    /// Take a message out again. False: the run already read it.
    #[must_use]
    pub fn take_back(&self, ticket: u64) -> bool {
        let mut s = self.state();
        let before = s.queue.len();
        s.queue.retain(|(t, _)| *t != ticket);
        s.queue.len() < before
    }

    /// Take guidance (again): a run starts.
    pub(crate) fn open(&self) {
        self.state().closed = false;
    }

    /// End the taking of guidance, unless some is waiting (then false).
    pub(crate) fn close_if_empty(&self) -> bool {
        let mut s = self.state();
        s.closed = s.queue.is_empty();
        s.closed
    }

    /// Whether guidance is waiting.
    #[must_use]
    pub fn pending(&self) -> bool {
        !self.state().queue.is_empty()
    }

    /// The extra iterations granted since the last call.
    pub(crate) fn take_grants(&self) -> usize {
        std::mem::take(&mut self.state().granted)
    }

    /// The queued guidance, oldest first; the queue is left empty.
    #[must_use]
    pub fn drain(&self) -> Vec<Message> {
        std::mem::take(&mut self.state().queue)
            .into_iter()
            .map(|(_, m)| m)
            .collect()
    }
}
