//! Mid-run steering (`AgentWorker.steer` / `drainSteeringQueue`): guidance a
//! person sends while a turn runs is queued and reaches the model at its next
//! call. Every steer grants one extra iteration, so guidance arriving during
//! the last turn is still answered instead of dropped. A run that is about to
//! end closes the queue in the same step that finds it empty, so a message is
//! either read by the run or refused, never taken and left lying.
//!
//! A person's steer carries a [`SteerLabel`] once its message is stored. What
//! the run never read (it ended by an error, a budget, or a CLI that could not
//! take it) comes out with [`Steering::take_unread`], so the turn's owner can
//! queue it again (steering v2, S8).
//!
//! A steer may carry files (steering v2, S4 step 5) when the run's builder
//! gave the queue a [`SteerFiles`] reader: only agents that take images
//! mid-turn get one (the native loop, Claude Code). Without it a message
//! with files runs as its own turn.
//!
//! A note ([`Steering::note`]) is context, not guidance: what others post in
//! a group thread or room while the turn runs (S11). It rides along with the
//! next model call, but does not wake the run, count as pending, grant an
//! iteration or keep the run alive, and it is dropped when the run ends.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};

use futures_util::future::BoxFuture;
use octipus_models::{Media, Message};
use serde_json::Value;
use tokio::sync::Notify;

/// Reads the files a person's steer carries, as the running turn takes
/// them (S4 step 5): the text block for the model and the files shown to
/// it. Set by the builder of a run whose agent takes images mid-turn.
pub trait SteerFiles: Send + Sync {
    /// `files` are the send's `fileRefs`; `message` its text.
    ///
    /// # Errors
    /// A file cannot be read or the session's environment is refused: the
    /// message then runs as its own turn.
    fn attach<'a>(
        &'a self,
        files: &'a [Value],
        message: &'a str,
    ) -> BoxFuture<'a, Result<(String, crate::service::Attached), String>>;
}

/// The files a steer was sent with, kept on its label: a queued copy runs
/// with them and its own text, not the text the files were read into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentFiles {
    pub file_refs: Vec<Value>,
    pub content: String,
}

/// Who sent a steer and where it is stored: what queues it again if it is not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerLabel {
    /// The stored user message.
    pub message_id: String,
    pub owner_id: String,
    /// The client's id for the message (`chat.send` `turnId`).
    pub turn_id: Option<String>,
    /// The client it came from (`webchat`, `tui`, …).
    pub source: String,
    /// When it was sent: its place among the queued messages.
    pub sent_at: DateTime<Utc>,
    /// What the send asked for, kept when it is queued again.
    pub spoken: bool,
    pub output_mode: Option<String>,
    /// The workspace it was sent from: the queued copy keeps it.
    pub workspace_id: Option<String>,
    /// It may go back into the queue when unread. A sender whose answer
    /// comes only to the chat socket (S9: channels, REST) is not put back:
    /// the steer stays in the conversation, as without S8.
    pub requeue: bool,
    /// Tell the user's phones when its own turn ended.
    pub notify: bool,
    /// The files it carried (S4 step 5).
    pub files: Option<SentFiles>,
}

/// A labelled steer the run did not read.
#[derive(Debug, Clone, PartialEq)]
pub struct UnreadSteer {
    pub label: SteerLabel,
    pub content: String,
    /// The person stopped the run to send this one (S4 step 4): it runs next.
    pub first: bool,
}

#[derive(Debug, Default)]
struct State {
    queue: Vec<(u64, Message)>,
    /// Labels of steers, by ticket, until they are read.
    labels: HashMap<u64, SteerLabel>,
    /// The turn puts unread steers back in the queue ([`Self::puts_back`]):
    /// only then does a CLI give one back.
    puts_back: bool,
    /// Unlabelled steers the run ended without reading: a label that comes
    /// after the end finds its message here ([`Self::label`]).
    late: HashMap<u64, String>,
    /// The ticket of the last message taken.
    last: u64,
    /// The run gave its last look: nothing more is taken.
    closed: bool,
    /// Iterations granted by steers not yet taken by the loop.
    granted: usize,
    /// Context notes waiting for the next model call, oldest first.
    notes: VecDeque<String>,
    /// Notes dropped because too many waited.
    dropped: usize,
    /// A native run reads notes ([`Self::open`]); a CLI's watcher never does.
    reads_notes: bool,
    /// The files of queued steers, by ticket: a CLI's watcher that gives
    /// one back loses them otherwise ([`Self::give_back`]).
    media: HashMap<u64, Vec<Media>>,
    /// Set by the run's builder: steers may carry files.
    files: Option<Reader>,
    /// The steer the person stops the run to send ([`Self::send_first`]).
    first: Option<u64>,
    /// Steers a CLI has ([`Self::hand`]).
    handed: std::collections::HashSet<u64>,
    /// Steers a CLI's watcher took ([`Self::drain_tickets`]) that the CLI
    /// does not have yet, nor gave back: unread at the end wherever they
    /// are, also when a stop dropped the run that held them (S4 step 4).
    out: HashMap<u64, Message>,
}

impl State {
    /// Guidance waits for a reader: not the steer a Stop & send holds back.
    fn waiting(&self) -> bool {
        self.queue.iter().any(|(t, _)| Some(*t) != self.first)
    }

    /// Take what waits; a steer held for a Stop & send stays.
    fn take_waiting(&mut self) -> Vec<(u64, Message)> {
        let first = self.first;
        let (held, taken) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(|(t, _)| Some(*t) == first);
        self.queue = held;
        taken
    }
}

/// Why a Stop & send cannot take a steer ([`Steering::send_first`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendFirst {
    /// Not this run's: read, or never sent here.
    NotHere,
    /// A CLI has it and may have read it.
    Handed,
    /// The run is already stopping for another steer.
    Stopping,
}

/// [`SteerFiles`], shown as a name only.
#[derive(Clone)]
struct Reader(Arc<dyn SteerFiles>);

impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SteerFiles")
    }
}

/// How many notes wait at most; older ones are dropped and counted.
pub const MAX_NOTES: usize = 20;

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
        if !message.media.is_empty() {
            s.media.insert(ticket, message.media.clone());
        }
        s.queue.push((ticket, message));
        s.granted += 1;
        drop(s);
        self.1.notify_waiters();
        Some(ticket)
    }

    /// Context for the next model call (S11). False: the run is finishing
    /// and takes no more, or it never reads notes (a CLI).
    #[must_use = "false: the note was not taken"]
    pub fn note(&self, text: String) -> bool {
        let mut s = self.state();
        if s.closed || !s.reads_notes {
            return false;
        }
        s.notes.push_back(text);
        while s.notes.len() > MAX_NOTES {
            s.notes.pop_front();
            s.dropped += 1;
        }
        true
    }

    /// The waiting notes as one user message, or none. They are read.
    #[must_use]
    pub fn take_notes(&self) -> Option<Message> {
        let mut s = self.state();
        if s.notes.is_empty() {
            return None;
        }
        let dropped = std::mem::take(&mut s.dropped);
        let mut parts: Vec<String> = std::mem::take(&mut s.notes).into();
        if dropped > 0 {
            parts.insert(
                0,
                format!("({dropped} earlier messages posted meanwhile were left out.)"),
            );
        }
        Some(Message::user(parts.join("\n\n")))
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
        s.labels.remove(&ticket);
        s.queue.len() < before
    }

    /// Stop & send (S4 step 4): the person's steer `turn_id`, still unread,
    /// is to run next once the run stops. From now on no reader takes it
    /// ([`Self::drain`], [`Self::drain_tickets`]), and the run keeps a
    /// steer that is still being labelled ([`Self::take_unread`]).
    ///
    /// # Errors
    /// Why it cannot: not this run's (read, or never sent here), a CLI
    /// already has it, or the run is already stopping for another one.
    pub fn send_first(&self, owner: &str, turn_id: &str) -> Result<u64, SendFirst> {
        let mut s = self.state();
        if s.closed || !s.puts_back {
            return Err(SendFirst::NotHere);
        }
        let ticket = s
            .labels
            .iter()
            .find(|(_, l)| {
                l.owner_id == owner && l.requeue && l.turn_id.as_deref() == Some(turn_id)
            })
            .map(|(t, _)| *t)
            .ok_or(SendFirst::NotHere)?;
        if s.handed.contains(&ticket)
            || !(s.out.contains_key(&ticket) || s.queue.iter().any(|(t, _)| *t == ticket))
        {
            return Err(SendFirst::Handed);
        }
        match s.first {
            // The same click again: it stands.
            Some(t) if t == ticket => return Ok(ticket),
            Some(_) => return Err(SendFirst::Stopping),
            None => {}
        }
        s.first = Some(ticket);
        Ok(ticket)
    }

    /// A CLI is about to have these steers: written to its input or shown
    /// in its context. It may read them then, so a Stop & send never takes
    /// them back (S4 step 4): that could run a message twice. Returns those
    /// it must not have: the steer a Stop & send holds back, which is back
    /// in this queue (and no reader takes it). One lock, so either the mark
    /// or the hand-over comes first.
    #[must_use = "the held steers must not reach the CLI"]
    pub fn hand(&self, tickets: &[u64]) -> Vec<u64> {
        let mut s = self.state();
        let mut held = Vec::new();
        for &t in tickets {
            if s.first == Some(t) {
                if let Some(m) = s.out.remove(&t) {
                    s.queue.push((t, m));
                    s.queue.sort_by_key(|(t, _)| *t);
                }
                held.push(t);
            } else {
                s.out.remove(&t);
                s.handed.insert(t);
            }
        }
        held
    }

    /// The turn's caller puts the steers the run does not read back in the
    /// queue (S8); without this a CLI keeps them, noted as unhandled.
    pub fn puts_back(&self) {
        self.state().puts_back = true;
    }

    /// The stored message a steer became. Wherever the message is now (a
    /// CLI's watcher may already hold it): only what is still queued or
    /// given back comes out unread. `Some(text)`: the run ended before the
    /// label and never read the message, so the sender deals with it.
    #[must_use = "Some: the run ended without reading the message"]
    pub fn label(&self, ticket: u64, label: SteerLabel) -> Option<String> {
        let mut s = self.state();
        if s.closed {
            return s.late.remove(&ticket);
        }
        s.labels.insert(ticket, label);
        None
    }

    /// The queued guidance with its tickets, oldest first, for a reader that
    /// may give some back ([`Self::steer_again`], [`Self::give_back`]). The
    /// labels stay until the message is read for sure.
    #[must_use]
    pub fn drain_tickets(&self) -> Vec<(u64, Message)> {
        let mut s = self.state();
        let taken = s.take_waiting();
        for (t, m) in &taken {
            s.out.insert(*t, m.clone());
        }
        taken
    }

    /// Put a message taken with [`Self::drain_tickets`] back, under its ticket.
    pub fn steer_again(&self, ticket: u64, message: Message) {
        let mut s = self.state();
        // Ended: it came out with the run's unread steers already.
        if s.out.remove(&ticket).is_none() && s.closed {
            return;
        }
        s.queue.push((ticket, message));
        drop(s);
        self.1.notify_waiters();
    }

    /// A reader took the message but never gave it to the model: it is not
    /// waiting any more, and comes out with [`Self::take_unread`]. False for
    /// a message that is not a person's stored steer, or once the run's
    /// reading has ended: the reader keeps it then.
    #[must_use = "false: the message was not taken back"]
    pub fn give_back(&self, ticket: u64, content: String) -> bool {
        let mut s = self.state();
        if s.closed || !s.puts_back || !s.labels.get(&ticket).is_some_and(|l| l.requeue) {
            return false;
        }
        // Queued again: the root's loop reads it in order, or it comes out
        // unread at the end.
        let mut message = Message::user(content);
        message.media = s.media.get(&ticket).cloned().unwrap_or_default();
        s.out.remove(&ticket);
        s.queue.push((ticket, message));
        s.queue.sort_by_key(|(t, _)| *t);
        drop(s);
        self.1.notify_waiters();
        true
    }

    /// End the run's reading: what it did not read, of the labelled steers, in
    /// the order they were sent. Unlabelled guidance (not a person's stored
    /// message) is dropped as before.
    #[must_use]
    pub fn take_unread(&self, keep_late: bool) -> Vec<UnreadSteer> {
        let mut s = self.state();
        s.closed = true;
        s.notes.clear();
        s.dropped = 0;
        s.media.clear();
        let out = std::mem::take(&mut s.out);
        let mut left: Vec<_> = std::mem::take(&mut s.queue)
            .into_iter()
            .chain(out)
            .map(|(t, m)| (t, m.content))
            .collect();
        left.sort_by_key(|(t, _)| *t);
        let labels = std::mem::take(&mut s.labels);
        let first = s.first.take();
        s.handed.clear();
        // Stopped for a Stop & send: a steer still being labelled runs too.
        let keep_late = keep_late || first.is_some();
        let mut out = Vec::new();
        for (t, content) in left {
            match labels.get(&t) {
                Some(label) => out.push(UnreadSteer {
                    label: label.clone(),
                    content,
                    first: first == Some(t),
                }),
                None if keep_late => {
                    s.late.insert(t, content);
                }
                None => {}
            }
        }
        out
    }

    /// Take guidance (again): a run starts.
    pub(crate) fn open(&self) {
        let mut s = self.state();
        s.closed = false;
        s.reads_notes = true;
        s.notes.clear();
        s.dropped = 0;
    }

    /// End the taking of guidance, unless some is waiting (then false).
    pub(crate) fn close_if_empty(&self) -> bool {
        let mut s = self.state();
        s.closed = !s.waiting();
        if s.closed {
            s.notes.clear();
            s.dropped = 0;
        }
        s.closed
    }

    /// Steers may carry files, read by `reader` (S4 step 5).
    pub fn take_files(&self, reader: Arc<dyn SteerFiles>) {
        self.state().files = Some(Reader(reader));
    }

    /// The reader of a steer's files: `None`, the agent takes none mid-turn.
    #[must_use]
    pub fn files(&self) -> Option<Arc<dyn SteerFiles>> {
        self.state().files.as_ref().map(|r| Arc::clone(&r.0))
    }

    /// Whether guidance is waiting.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.state().waiting()
    }

    /// The extra iterations granted since the last call.
    pub(crate) fn take_grants(&self) -> usize {
        std::mem::take(&mut self.state().granted)
    }

    /// The queued guidance, oldest first; the queue is left empty. It is
    /// read: its labels go.
    #[must_use]
    pub fn drain(&self) -> Vec<Message> {
        let mut s = self.state();
        let taken = s.take_waiting();
        for (t, _) in &taken {
            s.labels.remove(t);
            s.media.remove(t);
        }
        taken.into_iter().map(|(_, m)| m).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(id: &str) -> SteerLabel {
        SteerLabel {
            message_id: id.to_owned(),
            owner_id: "u".to_owned(),
            turn_id: Some(format!("t-{id}")),
            source: "tui".to_owned(),
            sent_at: Utc::now(),
            spoken: false,
            output_mode: None,
            workspace_id: None,
            requeue: true,
            notify: false,
            files: None,
        }
    }

    #[test]
    fn a_steer_read_by_the_run_is_not_unread() {
        let s = Steering::default();
        let t = s.steer(Message::user("one")).unwrap();
        assert!(s.label(t, label("m1")).is_none());
        assert_eq!(s.drain().len(), 1);
        assert!(s.take_unread(true).is_empty());
    }

    #[test]
    fn what_the_run_did_not_read_comes_out_labelled_in_send_order() {
        let s = Steering::default();
        s.puts_back();
        let a = s.steer(Message::user("one")).unwrap();
        let b = s.steer(Message::user("two")).unwrap();
        let c = s.steer(Message::user("feedback")).unwrap();
        assert!(s.label(a, label("m1")).is_none());
        assert!(s.label(b, label("m2")).is_none());
        // A CLI took `one` and `feedback` and gave `one` back unread.
        let taken = s.drain_tickets();
        assert_eq!(taken.len(), 3);
        assert!(s.give_back(a, "one".to_owned()));
        // Not a person's steer: the reader keeps it.
        assert!(!s.give_back(c, "feedback".to_owned()));
        s.steer_again(b, Message::user("two"));
        let unread = s.take_unread(true);
        let ids: Vec<_> = unread
            .iter()
            .map(|u| (u.label.message_id.as_str(), u.content.as_str()))
            .collect();
        assert_eq!(ids, [("m1", "one"), ("m2", "two")]);
        // Closed: nothing more is taken, nor given back.
        assert!(s.steer(Message::user("late")).is_none());
        assert!(!s.give_back(a, "one".to_owned()));
    }

    #[test]
    fn a_label_for_a_message_already_read_is_dropped() {
        let s = Steering::default();
        let t = s.steer(Message::user("one")).unwrap();
        let _ = s.drain();
        assert!(s.label(t, label("m1")).is_none());
        assert!(s.take_unread(true).is_empty());
    }

    #[test]
    fn a_label_reaches_a_message_a_reader_already_holds() {
        let s = Steering::default();
        let t = s.steer(Message::user("one")).unwrap();
        s.puts_back();
        // The watcher took it before the row was stored and labelled.
        let held = s.drain_tickets();
        assert!(s.label(t, label("m1")).is_none());
        assert!(s.give_back(held[0].0, "one".to_owned()));
        let unread = s.take_unread(true);
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0].label.message_id, "m1");
    }

    #[test]
    fn a_taken_back_steer_is_not_unread() {
        let s = Steering::default();
        let t = s.steer(Message::user("one")).unwrap();
        assert!(s.label(t, label("m1")).is_none());
        assert!(s.take_back(t));
        assert!(s.take_unread(true).is_empty());
    }

    #[test]
    fn a_turn_that_puts_nothing_back_keeps_what_its_cli_holds() {
        let s = Steering::default();
        let t = s.steer(Message::user("one")).unwrap();
        assert!(s.label(t, label("m1")).is_none());
        let held = s.drain_tickets();
        assert!(!s.give_back(held[0].0, "one".to_owned()));
    }

    #[test]
    fn a_label_after_the_end_gets_back_what_the_run_never_read() {
        let s = Steering::default();
        let read = s.steer(Message::user("read")).unwrap();
        let unread = s.steer(Message::user("unread")).unwrap();
        let _ = s.drain_tickets().into_iter().find(|(t, _)| *t == read);
        // The CLI has the first; the second goes back.
        assert!(s.hand(&[read]).is_empty());
        s.steer_again(unread, Message::user("unread"));
        assert!(s.take_unread(true).is_empty());
        assert_eq!(s.label(unread, label("m2")).as_deref(), Some("unread"));
        // Only once; and a message the run read was not left.
        assert_eq!(s.label(unread, label("m2")), None);
        assert_eq!(s.label(read, label("m1")), None);
    }

    #[test]
    fn a_stopped_turn_keeps_nothing_for_a_late_label() {
        let s = Steering::default();
        let t = s.steer(Message::user("unread")).unwrap();
        assert!(s.take_unread(false).is_empty());
        assert_eq!(s.label(t, label("m1")), None);
    }

    #[test]
    fn a_steer_given_back_is_read_by_the_next_drain_in_order() {
        let s = Steering::default();
        s.puts_back();
        let x = s.steer(Message::user("x")).unwrap();
        assert!(s.label(x, label("m1")).is_none());
        let held = s.drain_tickets();
        let _y = s.steer(Message::user("y")).unwrap();
        assert!(s.give_back(held[0].0, "x".to_owned()));
        let read: Vec<_> = s.drain().into_iter().map(|m| m.content).collect();
        assert_eq!(read, ["x", "y"]);
    }

    #[test]
    fn a_note_rides_along_without_waking_or_keeping_the_run() {
        let s = Steering::default();
        assert!(!s.note("x".to_owned()), "no native run reads it yet");
        s.open();
        assert!(s.note("Dana: the logs are in /var/log".to_owned()));
        assert!(!s.pending(), "a note is not guidance");
        assert_eq!(s.take_grants(), 0, "a note grants no iteration");
        let read = s.take_notes().map(|m| m.content);
        assert_eq!(read.as_deref(), Some("Dana: the logs are in /var/log"));
        assert!(s.take_notes().is_none(), "read once");
        // The run ends: what waits is dropped and nothing more is taken.
        assert!(s.note("late".to_owned()));
        assert!(s.close_if_empty());
        assert!(s.take_notes().is_none());
        assert!(!s.note("after".to_owned()));
        // A new run starts with none.
        s.open();
        assert!(s.take_notes().is_none());
    }

    #[test]
    fn too_many_notes_keep_the_newest_and_count_the_rest() {
        let s = Steering::default();
        s.open();
        for i in 0..MAX_NOTES + 3 {
            assert!(s.note(format!("n{i}")));
        }
        let text = s.take_notes().map(|m| m.content).unwrap_or_default();
        assert!(text.starts_with("(3 earlier messages posted meanwhile were left out.)"));
        assert!(!text.contains("\n\nn2\n\n"), "{text}");
        assert!(text.contains("n3") && text.ends_with(&format!("n{}", MAX_NOTES + 2)));
    }

    #[test]
    fn a_steer_given_back_keeps_its_files() {
        let steering = Steering::default();
        steering.puts_back();
        let mut message = Message::user("look");
        message.media = vec![Media {
            kind: octipus_models::MediaKind::Image,
            mime_type: "image/png".into(),
            path: Some("shot.png".into()),
            data: None,
            pages: None,
        }];
        let ticket = steering.steer(message).unwrap();
        assert!(steering.label(ticket, label("m1")).is_none());
        // A CLI's watcher took it and never showed it.
        let taken = steering.drain_tickets();
        assert_eq!(taken.len(), 1);
        assert!(steering.give_back(ticket, "look".into()));
        let back = steering.drain();
        assert_eq!(back[0].media.len(), 1);
        assert_eq!(back[0].media[0].path.as_deref(), Some("shot.png"));
    }

    #[test]
    fn stop_and_send_marks_one_unread_steer_to_run_first() {
        let steering = Steering::default();
        // Only a turn that puts steers back takes it.
        let a = steering.steer(Message::user("one")).unwrap();
        let mut one = label("m1");
        one.turn_id = Some("t1".into());
        assert!(steering.label(a, one).is_none());
        assert_eq!(steering.send_first("u", "t1"), Err(SendFirst::NotHere));
        steering.puts_back();
        let b = steering.steer(Message::user("two")).unwrap();
        let mut two = label("m2");
        two.turn_id = Some("t2".into());
        assert!(steering.label(b, two).is_none());
        // Another member's turn id, or one never sent here: nothing.
        assert_eq!(steering.send_first("u2", "t2"), Err(SendFirst::NotHere));
        assert_eq!(steering.send_first("u", "t9"), Err(SendFirst::NotHere));
        assert_eq!(steering.send_first("u", "t2"), Ok(b));
        // One at a time: the mark does not move.
        assert_eq!(steering.send_first("u", "t1"), Err(SendFirst::Stopping));
        // No reader takes the held one; the other still reads.
        assert!(steering.pending());
        assert_eq!(steering.drain().len(), 1);
        assert!(!steering.pending());
        assert!(steering.drain_tickets().is_empty());
        assert!(steering.close_if_empty());
        let unread = steering.take_unread(false);
        let first: Vec<_> = unread
            .iter()
            .map(|u| (u.content.as_str(), u.first))
            .collect();
        assert_eq!(first, [("two", true)]);
        // Ended: too late.
        assert_eq!(steering.send_first("u", "t2"), Err(SendFirst::NotHere));
    }

    #[test]
    fn a_steer_a_cli_has_is_never_taken_back() {
        let steering = Steering::default();
        steering.puts_back();
        let ticket = steering.steer(Message::user("look")).unwrap();
        let mut sent = label("m1");
        sent.turn_id = Some("t1".into());
        assert!(steering.label(ticket, sent).is_none());
        assert_eq!(steering.drain_tickets().len(), 1);
        assert!(steering.hand(&[ticket]).is_empty());
        assert_eq!(steering.send_first("u", "t1"), Err(SendFirst::Handed));
        // Not unread at the end either: the CLI may have read it.
        assert!(steering.take_unread(false).is_empty());
    }

    #[test]
    fn a_steer_a_cli_never_got_is_unread_wherever_it_was() {
        let steering = Steering::default();
        steering.puts_back();
        let a = steering.steer(Message::user("held")).unwrap();
        let b = steering.steer(Message::user("in flight")).unwrap();
        for (t, turn) in [(a, "t1"), (b, "t2")] {
            let mut l = label("m");
            l.turn_id = Some(turn.into());
            assert!(steering.label(t, l).is_none());
        }
        // The watcher takes both; the person stops the run for the first.
        assert_eq!(steering.drain_tickets().len(), 2);
        assert_eq!(steering.send_first("u", "t1"), Ok(a));
        assert_eq!(steering.send_first("u", "t1"), Ok(a));
        // The CLI may not have it: it is back here, held from every reader.
        assert_eq!(steering.hand(&[a]), [a]);
        assert!(!steering.pending());
        assert!(steering.drain_tickets().is_empty());
        // The same click again stands; the stop drops the run with the
        // other one still out: both are unread.
        let unread = steering.take_unread(false);
        let got: Vec<_> = unread
            .iter()
            .map(|u| (u.content.as_str(), u.first))
            .collect();
        assert_eq!(got, [("held", true), ("in flight", false)]);
        // A watcher's late give-back does not bring one back again.
        steering.steer_again(b, Message::user("in flight"));
        steering.open();
        assert!(steering.drain_tickets().is_empty());
    }

    #[test]
    fn the_mark_and_a_hand_over_exclude_each_other() {
        let steering = Steering::default();
        steering.puts_back();
        let a = steering.steer(Message::user("one")).unwrap();
        let mut l = label("m");
        l.turn_id = Some("t1".into());
        assert!(steering.label(a, l).is_none());
        assert_eq!(steering.drain_tickets().len(), 1);
        // Handed first: no mark.
        assert!(steering.hand(&[a]).is_empty());
        assert_eq!(steering.send_first("u", "t1"), Err(SendFirst::Handed));
    }

    #[test]
    fn a_send_stop_keeps_a_steer_still_being_labelled() {
        let steering = Steering::default();
        steering.puts_back();
        let a = steering.steer(Message::user("one")).unwrap();
        let mut one = label("m1");
        one.turn_id = Some("t1".into());
        assert!(steering.label(a, one).is_none());
        let late = steering.steer(Message::user("two")).unwrap();
        assert!(steering.send_first("u", "t1").is_ok());
        // Stopped: the run ends before the second one's label.
        assert_eq!(steering.take_unread(false).len(), 1);
        assert_eq!(steering.label(late, label("m2")).as_deref(), Some("two"));
    }
}
