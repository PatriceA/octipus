//! Mid-run steering (`AgentWorker.steer` / `drainSteeringQueue`): guidance a
//! person sends while a turn runs is queued and reaches the model at its next
//! call. Every steer grants one extra iteration, so guidance arriving during
//! the last turn is still answered instead of dropped.

use std::sync::{Arc, Mutex, PoisonError};

use octipus_models::Message;

#[derive(Debug, Default)]
struct State {
    queue: Vec<Message>,
    /// Iterations granted by steers not yet taken by the loop.
    granted: usize,
}

/// A cloneable handle to one agent's steering queue.
#[derive(Debug, Clone, Default)]
pub struct Steering(Arc<Mutex<State>>);

impl Steering {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `message` for the next model call.
    pub fn steer(&self, message: Message) {
        let mut s = self.state();
        s.queue.push(message);
        s.granted += 1;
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
    }
}
