//! One turn at a time per session (`src/core/session-turn-lock.ts`). Every
//! entry point into the agent service shares this queue.
//!
//! Waiters run in arrival order, except `front` waiters (a `restart` send),
//! which go ahead of every ordinary waiter, in their own arrival order. A
//! caller that must hold its place before doing something else reserves it
//! with [`SessionTurns::reserve`] and awaits [`TurnReservation::ready`]
//! later. A reservation gives its place up when dropped: the lock if held,
//! the waiting slot otherwise (Node's `release`).
//!
//! [`SessionTurns::cancel_queued`] drops `message` waiters (never the
//! running turn); each one's `ready` fails with [`TurnCancelled`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;

/// A queued turn was dropped before it ran (`SessionTurnCancelledError`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct TurnCancelled {
    pub session_id: String,
    pub reason: String,
}

/// `message`: a user's message or a hook run (`/stop` drops it);
/// `background`: a durable wake-up or room turn (never dropped here).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TurnKind {
    #[default]
    Message,
    Background,
}

/// `SessionTurnOptions`.
#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    /// Run before every ordinary turn already waiting.
    pub front: bool,
    /// The user the turn is for: a cancel by owner drops only their turns.
    pub owner: Option<String>,
    pub kind: TurnKind,
    /// Not the owner's to see: [`SessionTurns::activity_for`] leaves it out.
    pub private: bool,
}

type Grant = Result<(), TurnCancelled>;

#[derive(Debug)]
struct Waiter {
    id: u64,
    tx: oneshot::Sender<Grant>,
    front: bool,
    owner: Option<String>,
    kind: TurnKind,
    private: bool,
}

#[derive(Debug, Default)]
struct Lane {
    running: bool,
    /// The reservation that runs: a steer parked for it joins no other.
    running_id: u64,
    running_owner: Option<String>,
    running_private: bool,
    /// The turn whose root agent has run and ended (0: none): nothing
    /// joins it any more.
    ended_root: u64,
    /// The running turn was stopped, perhaps before it had an agent.
    stopped: bool,
    waiters: Vec<Waiter>,
}

#[derive(Debug, Default)]
struct State {
    lanes: HashMap<String, Lane>,
    next_id: u64,
}

/// The per-session turn queues of one process.
#[derive(Debug, Clone, Default)]
pub struct SessionTurns(Arc<Mutex<State>>);

#[derive(Debug)]
enum Place {
    Running,
    Waiting(u64, oneshot::Receiver<Grant>),
    Done,
}

/// A place in a session's queue (`SessionTurnReservation`).
#[derive(Debug)]
pub struct TurnReservation {
    turns: SessionTurns,
    session_id: String,
    place: Place,
}

impl SessionTurns {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take a place in the session's queue now (`reserveSessionTurn`).
    #[must_use]
    pub fn reserve(&self, session_id: &str, opts: TurnOptions) -> TurnReservation {
        let mut st = self.state();
        st.next_id += 1;
        let id = st.next_id;
        let lane = st.lanes.entry(session_id.to_owned()).or_default();
        let place = if !lane.running && lane.waiters.is_empty() {
            lane.running = true;
            lane.running_id = id;
            lane.running_owner = opts.owner;
            lane.running_private = opts.private;
            Place::Running
        } else {
            let (tx, rx) = oneshot::channel();
            let waiter = Waiter {
                id,
                tx,
                front: opts.front,
                owner: opts.owner,
                kind: opts.kind,
                private: opts.private,
            };
            if waiter.front {
                let at = lane
                    .waiters
                    .iter()
                    .position(|w| !w.front)
                    .unwrap_or(lane.waiters.len());
                lane.waiters.insert(at, waiter);
            } else {
                lane.waiters.push(waiter);
            }
            Place::Waiting(id, rx)
        };
        drop(st);
        TurnReservation {
            turns: self.clone(),
            session_id: session_id.to_owned(),
            place,
        }
    }

    /// The session's lane, only when no turn runs or waits in it.
    #[must_use]
    pub fn reserve_idle(&self, session_id: &str, opts: TurnOptions) -> Option<TurnReservation> {
        let mut st = self.state();
        if st.lanes.contains_key(session_id) {
            return None;
        }
        st.next_id += 1;
        let id = st.next_id;
        st.lanes.insert(
            session_id.to_owned(),
            Lane {
                running: true,
                running_id: id,
                running_owner: opts.owner,
                running_private: opts.private,
                ..Lane::default()
            },
        );
        drop(st);
        Some(TurnReservation {
            turns: self.clone(),
            session_id: session_id.to_owned(),
            place: Place::Running,
        })
    }

    /// Hand the lane to the next waiter, or free it (`releaseLane`).
    fn release_lane(&self, session_id: &str) {
        let mut st = self.state();
        let Some(lane) = st.lanes.get_mut(session_id) else {
            return;
        };
        while !lane.waiters.is_empty() {
            let next = lane.waiters.remove(0);
            // A receiver dropped between its own cleanup and this handover is
            // gone: pass the lane on to the one after it.
            if next.tx.send(Ok(())).is_ok() {
                lane.running_id = next.id;
                lane.running_owner = next.owner;
                lane.running_private = next.private;
                lane.stopped = false;
                return;
            }
        }
        st.lanes.remove(session_id);
    }

    /// Drop the `message` turns waiting behind the running one — given
    /// `owner`, only that user's (`cancelQueuedTurns`). Returns how many.
    #[must_use = "how many queued turns were dropped"]
    pub fn cancel_queued(
        &self,
        session_id: &str,
        owner: Option<&str>,
        reason: Option<&str>,
    ) -> usize {
        let mut st = self.state();
        let Some(lane) = st.lanes.get_mut(session_id) else {
            return 0;
        };
        let (dropped, kept): (Vec<Waiter>, Vec<Waiter>) = std::mem::take(&mut lane.waiters)
            .into_iter()
            .partition(|w| {
                w.kind == TurnKind::Message && owner.is_none_or(|o| w.owner.as_deref() == Some(o))
            });
        lane.waiters = kept;
        let n = dropped.len();
        for w in dropped {
            let _ = w.tx.send(Err(TurnCancelled {
                session_id: session_id.to_owned(),
                reason: reason
                    .unwrap_or("Dropped by /stop before it ran")
                    .to_owned(),
            }));
        }
        n
    }

    /// Stop `owner`'s running turn in `session`, or in every session without
    /// one. A turn takes a while to start its agent: the mark reaches it
    /// there ([`SessionTurns::is_stopped`]). Call this before looking for
    /// agents to stop, so none is missed. Returns the sessions.
    #[must_use = "the sessions whose turn was stopped"]
    pub fn stop_running(&self, owner: &str, session: Option<&str>) -> Vec<String> {
        self.state()
            .lanes
            .iter_mut()
            .filter(|(id, lane)| {
                lane.running
                    && lane.running_owner.as_deref() == Some(owner)
                    && session.is_none_or(|s| s == id.as_str())
            })
            .map(|(id, lane)| {
                lane.stopped = true;
                id.clone()
            })
            .collect()
    }

    /// Was the session's running turn stopped?
    #[must_use]
    pub fn is_stopped(&self, session_id: &str) -> bool {
        self.state()
            .lanes
            .get(session_id)
            .is_some_and(|l| l.stopped)
    }

    /// The running turn of this session: its reservation and owner.
    #[must_use]
    pub fn running_turn(&self, session_id: &str) -> Option<(u64, Option<String>)> {
        self.state()
            .lanes
            .get(session_id)
            .filter(|l| l.running)
            .map(|l| (l.running_id, l.running_owner.clone()))
    }

    /// The running turn a message of its owner can still join (S5 point 5):
    /// its reservation and owner, unless it is private (a companion
    /// briefing), stopped, or its root agent already ended.
    #[must_use]
    pub fn joinable_turn(&self, session_id: &str) -> Option<(u64, Option<String>)> {
        self.state()
            .lanes
            .get(session_id)
            .filter(|l| {
                l.running && !l.running_private && !l.stopped && l.ended_root != l.running_id
            })
            .map(|l| (l.running_id, l.running_owner.clone()))
    }

    /// Called inside the running turn once its root agent exists: when the
    /// returned guard drops, that turn's root has ended and no parked
    /// message joins it any more.
    #[must_use]
    pub fn root_runs(&self, session_id: &str) -> RootRun {
        RootRun {
            turns: self.clone(),
            session_id: session_id.to_owned(),
            turn: self.running_turn(session_id).map(|(t, _)| t),
        }
    }

    /// Is a turn of this session running (holding the lock)?
    #[must_use]
    pub fn is_running(&self, session_id: &str) -> bool {
        self.state()
            .lanes
            .get(session_id)
            .is_some_and(|l| l.running)
    }

    /// How many turns wait behind the running one.
    #[must_use]
    pub fn queued(&self, session_id: &str) -> usize {
        self.state()
            .lanes
            .get(session_id)
            .map_or(0, |l| l.waiters.len())
    }

    /// A snapshot of this user's (running turn, waiting turns), keyed by
    /// session, without private turns.
    #[must_use]
    pub fn activity_for(&self, user: &str) -> HashMap<String, (bool, usize)> {
        self.state()
            .lanes
            .iter()
            .filter_map(|(id, lane)| {
                let running = !lane.running_private && lane.running_owner.as_deref() == Some(user);
                let queued = lane
                    .waiters
                    .iter()
                    .filter(|waiter| !waiter.private && waiter.owner.as_deref() == Some(user))
                    .count();
                (running || queued > 0).then(|| (id.clone(), (running, queued)))
            })
            .collect()
    }

    /// Run `turn` once the session's earlier turns are done
    /// (`withSessionTurn`).
    ///
    /// # Errors
    /// The turn was dropped from the queue before it ran.
    pub async fn run<T>(
        &self,
        session_id: &str,
        opts: TurnOptions,
        reservation: Option<TurnReservation>,
        turn: impl Future<Output = T>,
    ) -> Result<T, TurnCancelled> {
        let mut place = reservation.unwrap_or_else(|| self.reserve(session_id, opts));
        place.ready().await?;
        let out = turn.await;
        drop(place);
        Ok(out)
    }
}

/// See [`SessionTurns::root_runs`].
#[derive(Debug)]
pub struct RootRun {
    turns: SessionTurns,
    session_id: String,
    turn: Option<u64>,
}

impl Drop for RootRun {
    fn drop(&mut self) {
        let Some(turn) = self.turn else {
            return;
        };
        if let Some(lane) = self.turns.state().lanes.get_mut(&self.session_id)
            && lane.running
            && lane.running_id == turn
        {
            lane.ended_root = turn;
        }
    }
}

impl TurnReservation {
    /// Resolves when the turn may run.
    ///
    /// # Errors
    /// The place was dropped first (`cancel_queued`).
    pub async fn ready(&mut self) -> Result<(), TurnCancelled> {
        let Place::Waiting(_, rx) = &mut self.place else {
            return match self.place {
                Place::Running => Ok(()),
                _ => Err(TurnCancelled {
                    session_id: self.session_id.clone(),
                    reason: "Dropped by /stop before it ran".into(),
                }),
            };
        };
        let grant = rx.await.unwrap_or_else(|_| {
            Err(TurnCancelled {
                session_id: self.session_id.clone(),
                reason: "Dropped by /stop before it ran".into(),
            })
        });
        self.place = if grant.is_ok() {
            Place::Running
        } else {
            Place::Done
        };
        grant
    }
}

impl Drop for TurnReservation {
    fn drop(&mut self) {
        match std::mem::replace(&mut self.place, Place::Done) {
            Place::Running => self.turns.release_lane(&self.session_id),
            Place::Waiting(id, mut rx) => {
                let mut st = self.turns.state();
                if let Some(lane) = st.lanes.get_mut(&self.session_id)
                    && let Some(at) = lane.waiters.iter().position(|w| w.id == id)
                {
                    lane.waiters.remove(at);
                    return;
                }
                drop(st);
                // Not waiting any more: the lane was handed to this place
                // before it was dropped, so it is passed on.
                if matches!(rx.try_recv(), Ok(Ok(()))) {
                    self.turns.release_lane(&self.session_id);
                }
            }
            Place::Done => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stop_marks_the_owners_running_turn_and_not_the_next_one() {
        let turns = SessionTurns::default();
        let of = |user: &str| TurnOptions {
            owner: Some(user.into()),
            ..TurnOptions::default()
        };
        let a = turns.reserve("s", of("u1"));
        let mut b = turns.reserve("s", of("u1"));
        let _other = turns.reserve("t", of("u2"));
        assert!(turns.stop_running("u2", Some("s")).is_empty());
        assert!(!turns.is_stopped("s"));
        assert_eq!(turns.stop_running("u1", None), ["s"]);
        assert!(turns.is_stopped("s") && !turns.is_stopped("t"));
        drop(a);
        b.ready().await.unwrap();
        assert!(!turns.is_stopped("s"));
    }

    #[tokio::test]
    async fn runs_in_order_with_front_waiters_first_and_cancels_messages() {
        let turns = SessionTurns::default();
        let mut a = turns.reserve("s", TurnOptions::default());
        a.ready().await.unwrap();
        let b = turns.reserve(
            "s",
            TurnOptions {
                owner: Some("u1".into()),
                ..TurnOptions::default()
            },
        );
        let c = turns.reserve(
            "s",
            TurnOptions {
                kind: TurnKind::Background,
                ..TurnOptions::default()
            },
        );
        let mut d = turns.reserve(
            "s",
            TurnOptions {
                front: true,
                ..TurnOptions::default()
            },
        );
        assert!(turns.is_running("s"));
        assert_eq!(turns.queued("s"), 3);
        // The front waiter is first; only u1's message waiter is dropped.
        assert_eq!(turns.cancel_queued("s", Some("u2"), None), 0);
        let mut b = b;
        assert_eq!(turns.cancel_queued("s", Some("u1"), None), 1);
        assert_eq!(
            b.ready().await.unwrap_err().reason,
            "Dropped by /stop before it ran"
        );
        drop(a);
        d.ready().await.unwrap();
        let mut c = c;
        drop(d);
        c.ready().await.unwrap();
        drop(c);
        assert!(!turns.is_running("s"));
        assert_eq!(turns.queued("s"), 0);
    }

    #[test]
    fn a_turn_is_joinable_until_its_root_ended() {
        let of = |user: &str| TurnOptions {
            owner: Some(user.to_owned()),
            ..TurnOptions::default()
        };
        let turns = SessionTurns::default();
        let briefing = turns.reserve(
            "s",
            TurnOptions {
                private: true,
                ..of("u1")
            },
        );
        assert_eq!(turns.joinable_turn("s"), None, "a private turn");
        drop(briefing);
        let turn = turns.reserve("s", of("u1"));
        let next = turns.reserve("s", of("u1"));
        let (id, owner) = turns.joinable_turn("s").expect("the starting turn");
        assert_eq!(owner.as_deref(), Some("u1"));
        drop(turns.root_runs("s"));
        assert_eq!(turns.joinable_turn("s"), None, "its root ended");
        drop(turn);
        let (later, _) = turns.joinable_turn("s").expect("the next turn");
        assert_ne!(later, id);
        drop(next);
    }

    #[tokio::test]
    async fn activity_counts_only_owned_turns_and_follows_handover() {
        let turns = SessionTurns::default();
        let for_user = |id: &str| TurnOptions {
            owner: Some(id.into()),
            ..TurnOptions::default()
        };
        let held = turns.reserve("session", for_user("owner"));
        let mut next = turns.reserve("session", for_user("other"));
        let last = turns.reserve("session", for_user("owner"));
        assert_eq!(turns.activity_for("owner")["session"], (true, 1));
        assert_eq!(turns.activity_for("other")["session"], (false, 1));
        assert!(turns.activity_for("unrelated").is_empty());
        drop(held);
        next.ready().await.unwrap();
        assert_eq!(turns.activity_for("owner")["session"], (false, 1));
        assert_eq!(turns.activity_for("other")["session"], (true, 0));
        drop(last);
        drop(next);
        assert!(turns.activity_for("owner").is_empty());
        assert!(turns.activity_for("other").is_empty());
    }

    #[tokio::test]
    async fn a_dropped_waiter_gives_its_place_up() {
        let turns = SessionTurns::default();
        let a = turns.reserve("s", TurnOptions::default());
        let b = turns.reserve("s", TurnOptions::default());
        let mut c = turns.reserve("s", TurnOptions::default());
        drop(b);
        assert_eq!(turns.queued("s"), 1);
        drop(a);
        c.ready().await.unwrap();
        // Handed the lane but dropped before awaiting: the lane is freed.
        let d = turns.reserve("s", TurnOptions::default());
        drop(c);
        drop(d);
        assert!(!turns.is_running("s"));
    }

    #[tokio::test]
    async fn cancelling_all_messages_keeps_background_and_other_sessions() {
        let turns = SessionTurns::default();
        let running = turns.reserve("s", TurnOptions::default());
        let mut message = turns.reserve("s", TurnOptions::default());
        let mut front = turns.reserve(
            "s",
            TurnOptions {
                front: true,
                owner: Some("owner".into()),
                ..TurnOptions::default()
            },
        );
        let mut background = turns.reserve(
            "s",
            TurnOptions {
                kind: TurnKind::Background,
                ..TurnOptions::default()
            },
        );
        let other_running = turns.reserve("other", TurnOptions::default());
        let mut other_waiter = turns.reserve("other", TurnOptions::default());

        assert_eq!(turns.cancel_queued("missing", None, None), 0);
        assert_eq!(turns.cancel_queued("s", None, Some("explicit stop")), 2);
        for waiter in [&mut message, &mut front] {
            assert_eq!(
                waiter.ready().await.unwrap_err(),
                TurnCancelled {
                    session_id: "s".into(),
                    reason: "explicit stop".into(),
                }
            );
        }
        assert_eq!(turns.cancel_queued("s", None, None), 0);
        assert_eq!(turns.queued("s"), 1);
        assert_eq!(turns.queued("other"), 1);
        assert!(futures_util::poll!(Box::pin(background.ready())).is_pending());
        assert!(futures_util::poll!(Box::pin(other_waiter.ready())).is_pending());
        drop(running);
        background.ready().await.unwrap();
        drop(background);
        assert!(!turns.is_running("s"));
        assert!(turns.is_running("other"));
        drop(other_running);
        other_waiter.ready().await.unwrap();
        drop(other_waiter);
        assert!(!turns.is_running("other"));
    }

    #[tokio::test]
    async fn dropping_a_cancelled_waiter_never_releases_the_active_turn() {
        let turns = SessionTurns::default();
        let active = turns.reserve("s", TurnOptions::default());
        let cancelled = turns.reserve("s", TurnOptions::default());
        assert_eq!(turns.cancel_queued("s", None, None), 1);
        let mut next = turns.reserve("s", TurnOptions::default());
        // Drop before consuming the cancellation sent on the oneshot.
        drop(cancelled);
        assert!(turns.is_running("s"));
        assert_eq!(turns.queued("s"), 1);
        assert!(futures_util::poll!(Box::pin(next.ready())).is_pending());
        drop(active);
        next.ready().await.unwrap();
        drop(next);
        assert!(!turns.is_running("s"));
    }
}
