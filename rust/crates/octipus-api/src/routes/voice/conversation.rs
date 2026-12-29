//! One live voice conversation on the `/voice` socket (`mode=conversation`):
//! `VoiceSession` (src/voice/session.ts).
//!
//!   microphone PCM ─▶ endpointer ─▶ speech to text ─▶ `utterance`
//!                                                        │  (the client sends it as a chat message)
//!   speaker PCM  ◀─ text to speech ◀─ sentence chunker ◀─ the reply, as the model writes it
//!
//! The client is a transport. Where a turn ends, what is said aloud and how
//! it is cut into sentences are decided here. A live engine hears
//! continuously and its text is cut where the endpointer hears the turn end;
//! any other engine transcribes each utterance whole. The reply is spoken
//! while it is written, the next sentence synthesised while one plays.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;

use super::assistant::TurnEvent;
use super::engines::SpeechStream;
use super::live::{Input, Text};
use super::media::{
    EndpointEvent, Endpointer, SentenceChunker, pcm_to_wav, sentences_of, unspoken,
};

/// A live engine's text settles within this long of the turn's end.
const SETTLE_QUIET: Duration = Duration::from_millis(350);
const SETTLE_MIN: Duration = Duration::from_millis(150);
const SETTLE_MAX: Duration = Duration::from_millis(1500);
/// A batch engine looks at the turn so far this often.
const PARTIAL_EVERY_BYTES: usize = 48_000;
/// PCM frames sent to the client are this long, so an interruption stops within one.
const FRAME_MS: u32 = 200;
/// Waits that poll (a reply waiting while the person talks, a live text settling).
const TICK: Duration = Duration::from_millis(50);

/// A live engine's two ends: PCM up, text pieces down.
pub(crate) struct LiveIo {
    pub(crate) up: mpsc::UnboundedSender<Input>,
    pub(crate) pieces: mpsc::UnboundedReceiver<Result<Text, String>>,
    pub(crate) manual_turns: bool,
}

/// The Transcription lane's engine (`resolveStt`).
pub(crate) struct Ears {
    pub(crate) name: String,
    /// What it hears stays on this machine.
    pub(crate) local: bool,
    /// Set for an engine that streams.
    pub(crate) live: Option<LiveIo>,
}

/// `VoiceSessionDeps`, without `subscribe`: events come in through
/// [`Conversation::on_event`].
pub(crate) trait ConversationDeps: Send + Sync {
    fn resolve_stt(&self) -> BoxFuture<'static, Result<Ears, String>>;
    /// May a live engine go on hearing this chat? Asked at the end of each turn.
    fn may_keep_listening(&self) -> BoxFuture<'static, bool>;
    /// One whole utterance (a 16 kHz WAV) through the lane; `interim` is not counted.
    fn transcribe(&self, wav: Vec<u8>, interim: bool)
    -> BoxFuture<'static, Result<String, String>>;
    fn speak(&self, text: String) -> BoxFuture<'static, Result<SpeechStream, String>>;
    fn warm_up(&self) -> BoxFuture<'static, Result<(), String>>;
    fn record_heard(&self, seconds: u64) -> BoxFuture<'static, ()>;
}

/// What goes to the client: a JSON frame and, for audio, the binary after it.
pub(crate) type Sink = Box<dyn Fn(Value, Option<Vec<u8>>) + Send + Sync>;

/// `VoiceSessionOptions`.
#[allow(clippy::struct_excessive_bools)] // Node's own options
pub(crate) struct Options {
    pub(crate) user_id: String,
    pub(crate) session_id: String,
    pub(crate) speak: bool,
    /// One WAV clip per sentence instead of PCM frames.
    pub(crate) wav: bool,
    pub(crate) silence_ms: u32,
    pub(crate) barge_in: bool,
    pub(crate) partials: bool,
}

/// The root turn whose reply is being followed (`ReplyRun`).
struct ReplyRun {
    agent_id: String,
    spoken: bool,
    chunker: SentenceChunker,
    iteration: i64,
    text: String,
    /// Model calls up to this one are not spoken: the person talked over them.
    muted_through: i64,
}

struct Live {
    up: Option<mpsc::UnboundedSender<Input>>,
    manual_turns: bool,
    full: String,
    mark: usize,
    last_piece_at: Option<Instant>,
}

struct Utterance {
    pcm: Vec<u8>,
    final_text: Option<tokio::sync::oneshot::Receiver<String>>,
}

struct Queued {
    id: u64,
    text: String,
    stream: Option<JoinHandle<Result<SpeechStream, String>>>,
}

#[allow(clippy::struct_excessive_bools)] // `VoiceSession`'s own flags
struct Inner {
    endpointer: Endpointer,
    closed: bool,
    partials: bool,
    partial_busy: bool,
    partial_at: usize,
    live: Option<Live>,
    /// PCM sent to the live engine; outlives `live` so a protection change
    /// that ends it still counts what it heard.
    live_heard_bytes: usize,
    hearing: Option<mpsc::UnboundedSender<Utterance>>,
    run: Option<ReplyRun>,
    expect_next: bool,
    adopt_next: bool,
    queue: VecDeque<Queued>,
    next_id: u64,
    pumping: bool,
    epoch: u64,
    seq: u64,
    speaking_on: bool,
    play_until: Option<Instant>,
    quiet_timer: Option<AbortHandle>,
}

impl Inner {
    fn stop_timer(&mut self) {
        if let Some(t) = self.quiet_timer.take() {
            t.abort();
        }
    }
}

/// `VoiceSession`.
pub(crate) struct Conversation {
    me: Weak<Self>,
    options: Options,
    deps: Arc<dyn ConversationDeps>,
    sink: Sink,
    inner: Mutex<Inner>,
    /// The utterance queue's task, awaited at close (`await this.hearing`).
    hearing: Mutex<Option<JoinHandle<()>>>,
}

fn spawn<F: Future<Output = ()> + Send + 'static>(f: F) -> AbortHandle {
    tokio::spawn(f).abort_handle()
}

impl Conversation {
    pub(crate) fn new(options: Options, deps: Arc<dyn ConversationDeps>, sink: Sink) -> Arc<Self> {
        let (hear_tx, mut hear_rx) = mpsc::unbounded_channel::<Utterance>();
        let me = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            inner: Mutex::new(Inner {
                endpointer: Endpointer::new(options.silence_ms, options.barge_in),
                closed: false,
                partials: false,
                partial_busy: false,
                partial_at: 0,
                live: None,
                live_heard_bytes: 0,
                hearing: Some(hear_tx),
                run: None,
                expect_next: false,
                adopt_next: false,
                queue: VecDeque::new(),
                next_id: 0,
                pumping: false,
                epoch: 0,
                seq: 0,
                speaking_on: false,
                play_until: None,
                quiet_timer: None,
            }),
            options,
            deps,
            sink,
            hearing: Mutex::default(),
        });
        // Utterances are transcribed one after the other.
        let c = Arc::clone(&me);
        let hearing = tokio::spawn(async move {
            while let Some(turn) = hear_rx.recv().await {
                if let Err(err) = c.utterance(turn).await {
                    tracing::error!(%err, "Utterance could not be transcribed");
                    if !c.lock().closed {
                        c.send(json!({ "type": "error", "message": err }), None);
                    }
                }
            }
        });
        *me.hearing.lock().unwrap_or_else(PoisonError::into_inner) = Some(hearing);
        me
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, frame: Value, binary: Option<Vec<u8>>) {
        (self.sink)(frame, binary);
    }

    /// `start()`: the ears, then `ready`.
    pub(crate) async fn start(&self) -> Result<(), String> {
        let ears = self.deps.resolve_stt().await?;
        let live = ears.live.is_some();
        {
            let mut g = self.lock();
            g.partials = self.options.partials && (live || ears.local);
        }
        if let Some(io) = ears.live {
            self.lock().live = Some(Live {
                up: Some(io.up),
                manual_turns: io.manual_turns,
                full: String::new(),
                mark: 0,
                last_piece_at: None,
            });
            // It ends when the engine's socket does (after the input closes).
            if let Some(me) = self.me.upgrade() {
                tokio::spawn(me.consume(io.pieces));
            }
        } else {
            // A local engine loads its model on first use: start it while the
            // person is still drawing breath.
            let warm = self.deps.warm_up();
            tokio::spawn(async move {
                if let Err(err) = warm.await {
                    tracing::debug!(%err, "Speech warm-up failed; the first turn pays the load");
                }
            });
        }
        self.send(
            json!({ "type": "ready", "mode": "conversation", "engine": ears.name, "live": live, "speak": self.options.speak }),
            None,
        );
        Ok(())
    }

    async fn consume(self: Arc<Self>, mut pieces: mpsc::UnboundedReceiver<Result<Text, String>>) {
        while let Some(piece) = pieces.recv().await {
            match piece {
                Ok(Text::Delta(p)) => {
                    let mut g = self.lock();
                    if g.closed {
                        break;
                    }
                    let partials = g.partials;
                    let Some(live) = g.live.as_mut() else { break };
                    live.full.push_str(&p);
                    live.last_piece_at = Some(Instant::now());
                    let text = live.full[live.mark..].trim().to_owned();
                    drop(g);
                    if !text.is_empty() && partials {
                        self.send(
                            json!({ "type": "transcript", "text": text, "final": false }),
                            None,
                        );
                    }
                }
                Ok(Text::Final(_)) => {}
                Err(err) => {
                    if !self.lock().closed {
                        tracing::error!(%err, "Live transcription failed");
                        self.send(
                            json!({ "type": "error", "message": format!("Transcription stopped: {err}") }),
                            None,
                        );
                    }
                    break;
                }
            }
        }
        {
            let mut g = self.lock();
            if g.live.take().is_some() && !g.closed {
                g.partials = false;
            }
        }
        let heard = self.lock().live_heard_bytes;
        // `Math.round(bytes / 32000)`.
        self.deps
            .record_heard(((heard + 16_000) / 32_000) as u64)
            .await;
    }

    /// The live engine may no longer hear this chat: turns go through the lane.
    fn stop_live(&self, g: &mut Inner) {
        if g.live.take().is_none() {
            return;
        }
        g.partials = false;
        self.send(json!({ "type": "error", "message": "This chat's protection level no longer lets the streaming speech engine hear it; turns are transcribed by an engine it allows." }), None);
    }

    /// Microphone audio: 16 kHz mono s16le.
    pub(crate) fn push_audio(&self, pcm: &[u8]) {
        let mut g = self.lock();
        if g.closed {
            return;
        }
        let was_speaking = g.speaking_on;
        let was_active = g.endpointer.active();
        let events = g.endpointer.push(pcm);
        let barged = events.iter().any(|e| matches!(e, EndpointEvent::BargeIn));
        let manual = g.live.as_ref().is_some_and(|live| live.manual_turns);
        let started = manual
            && events
                .iter()
                .any(|e| matches!(e, EndpointEvent::SpeechStart));
        let discarded = manual
            && was_active
            && !g.endpointer.active()
            && !events
                .iter()
                .any(|e| matches!(e, EndpointEvent::SpeechEnd(_)));
        for event in events {
            self.on_endpoint(&mut g, event);
        }
        let speaking_now = g.speaking_on;
        let current = (barged || started).then(|| g.endpointer.current());
        let active = g.endpointer.active();
        let mut sent = 0;
        if let Some(live) = g.live.as_mut() {
            if discarded && let Some(up) = &live.up {
                let _ = up.send(Input::Discard);
                live.full.clear();
                live.mark = 0;
            }
            // While the reply plays the recogniser hears nothing (mostly the
            // reply itself); talking over it reopens the line.
            // ponytail: no shedding at Node's 10 s high-water mark: the
            // socket pump drains this channel as fast as frames arrive.
            let feed = match current {
                Some(c) => Some(c),
                None if manual && !active => None,
                None if was_speaking || speaking_now => None,
                None => Some(pcm.to_vec()),
            };
            if let (Some(feed), Some(up)) = (feed.filter(|f| !f.is_empty()), live.up.as_ref()) {
                sent = feed.len();
                let _ = up.send(Input::Audio(feed));
            }
        } else if g.partials && active {
            self.partial(&mut g);
        }
        g.live_heard_bytes += sent;
    }

    fn on_endpoint(&self, g: &mut Inner, event: EndpointEvent) {
        match event {
            EndpointEvent::BargeIn => {
                self.interrupt_locked(g);
                self.send(json!({ "type": "barge_in" }), None);
            }
            EndpointEvent::SpeechStart => {
                g.partial_at = 0;
                // A reply on its way but not yet heard: the person spoke first.
                if !g.speaking_on && !g.queue.is_empty() && self.options.barge_in {
                    self.interrupt_locked(g);
                    self.send(json!({ "type": "barge_in" }), None);
                }
                self.send(json!({ "type": "speech_start" }), None);
            }
            EndpointEvent::SpeechEnd(pcm) => {
                if let Some(h) = &g.hearing {
                    let final_text = g
                        .live
                        .as_ref()
                        .filter(|live| live.manual_turns)
                        .and_then(|live| live.up.as_ref())
                        .map(|up| {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            let _ = up.send(Input::Commit(tx));
                            rx
                        });
                    let _ = h.send(Utterance { pcm, final_text });
                }
            }
        }
    }

    /// A batch engine's look at the turn so far, skipped while one runs.
    fn partial(&self, g: &mut Inner) {
        if g.partial_busy
            || g.endpointer.current_bytes().saturating_sub(g.partial_at) < PARTIAL_EVERY_BYTES
        {
            return;
        }
        let pcm = g.endpointer.current();
        g.partial_busy = true;
        g.partial_at = pcm.len();
        let Some(me) = self.me.upgrade() else { return };
        let look = self.deps.transcribe(pcm_to_wav(&pcm, 16_000), true);
        tokio::spawn(async move {
            match look.await {
                Ok(text) => {
                    let text = text.trim();
                    let g = me.lock();
                    let show = !text.is_empty() && g.endpointer.active() && !g.closed;
                    drop(g);
                    if show {
                        me.send(
                            json!({ "type": "transcript", "text": text, "final": false }),
                            None,
                        );
                    }
                }
                Err(err) => {
                    tracing::debug!(%err, "Interim transcript failed; the turn is transcribed when it ends");
                }
            }
            me.lock().partial_busy = false;
        });
    }

    async fn utterance(&self, turn: Utterance) -> Result<(), String> {
        let Utterance { pcm, final_text } = turn;
        let live = self
            .lock()
            .live
            .as_ref()
            .is_some_and(|live| !live.manual_turns);
        let text = if let Some(final_text) = final_text {
            let result = final_text.await;
            if let Some(live) = self.lock().live.as_mut() {
                live.full.clear();
                live.mark = 0;
            }
            if !self.deps.may_keep_listening().await {
                self.stop_live(&mut self.lock());
            }
            match result {
                Ok(text) => text.trim().to_owned(),
                Err(_) if !self.lock().closed => self
                    .deps
                    .transcribe(pcm_to_wav(&pcm, 16_000), false)
                    .await?
                    .trim()
                    .to_owned(),
                Err(_) => return Ok(()),
            }
        } else if live {
            // The recogniser is a little behind the microphone: wait until
            // its text stops growing (an engine that only reports finished
            // segments may not have said anything yet).
            let started = Instant::now();
            let floor = started
                .checked_sub(SETTLE_QUIET.saturating_sub(SETTLE_MIN))
                .unwrap_or(started);
            loop {
                let waiting = {
                    let g = self.lock();
                    let Some(l) = g.live.as_ref() else { break };
                    let last = l.last_piece_at.map_or(floor, |t| t.max(floor));
                    started.elapsed() < SETTLE_MAX
                        && (last.elapsed() < SETTLE_QUIET || l.full[l.mark..].trim().is_empty())
                };
                if !waiting {
                    break;
                }
                tokio::time::sleep(TICK).await;
            }
            let text = {
                let mut g = self.lock();
                g.live.as_mut().map_or_else(String::new, |l| {
                    let t = l.full[l.mark..].trim().to_owned();
                    l.mark = l.full.len();
                    t
                })
            };
            if !self.deps.may_keep_listening().await {
                let mut g = self.lock();
                self.stop_live(&mut g);
            }
            text
        } else {
            self.deps
                .transcribe(pcm_to_wav(&pcm, 16_000), false)
                .await?
                .trim()
                .to_owned()
        };
        if text.is_empty() || self.lock().closed {
            return Ok(());
        }
        // The client sends it as a spoken chat message; that turn's reply is
        // marked spoken, which is what makes it heard here.
        self.send(json!({ "type": "utterance", "text": text }), None);
        Ok(())
    }

    /// Speak the next turn although it was not sent as spoken.
    pub(crate) fn expect_reply(&self) {
        if self.options.speak {
            self.lock().expect_next = true;
        }
    }

    /// A gateway event of this chat (`chat.delta`, `chat.response`,
    /// `chat.error`, `chat.message`, `voice.speak`).
    pub(crate) fn on_event(&self, event: &TurnEvent) {
        if !self.options.speak {
            return;
        }
        let mut g = self.lock();
        if g.closed
            || event.session_id.as_deref() != Some(self.options.session_id.as_str())
            || event
                .user_id
                .as_deref()
                .is_some_and(|u| !u.is_empty() && u != self.options.user_id)
        {
            return;
        }
        let p = &event.payload;
        match event.kind.as_str() {
            "voice.speak" => {
                // A narration fills a silence; it would only cut into an answer.
                if let Some(text) = p["text"].as_str()
                    && g.run.as_ref().is_none_or(|r| r.text.is_empty())
                    && g.queue.is_empty()
                {
                    self.enqueue(&mut g, sentences_of(text));
                }
            }
            "chat.message" => {
                if p["injected"] == true && p["spoken"] == true {
                    Self::adopt(&mut g);
                }
            }
            "chat.delta" => {
                if let (Some(delta), Some(agent)) = (p["delta"].as_str(), p["agentId"].as_str()) {
                    #[allow(clippy::cast_possible_truncation)]
                    let iteration = p["iteration"].as_f64().map_or(0, |i| i as i64);
                    self.on_delta(&mut g, agent, delta, iteration, p["spoken"] == true);
                }
            }
            "chat.response" => {
                let r = &p["response"];
                // A typed command's answer (`/status`): the reply that is
                // being spoken goes on, and the next one is still to come.
                if p["control"] == true && r["spoken"] != true {
                    return;
                }
                let final_text = r["response"].as_str().unwrap_or_default().to_owned();
                self.on_response(
                    &mut g,
                    r["agentId"].as_str(),
                    &final_text,
                    r["spoken"] == true,
                );
            }
            "chat.error" => {
                if let Some(run) = g.run.take() {
                    self.finish_run(&mut g, run, "");
                }
                g.expect_next = false;
            }
            _ => {}
        }
    }

    /// The turn this text belongs to, started when it is new.
    fn run_for(&self, g: &mut Inner, agent: &str, spoken: bool) {
        if g.run.as_ref().is_some_and(|r| r.agent_id == agent) {
            return;
        }
        if let Some(old) = g.run.take() {
            self.finish_run(g, old, "");
        }
        g.run = Some(ReplyRun {
            agent_id: agent.to_owned(),
            spoken: spoken || g.expect_next || g.adopt_next,
            chunker: SentenceChunker::default(),
            iteration: -1,
            text: String::new(),
            muted_through: -1,
        });
        g.expect_next = false;
        g.adopt_next = false;
    }

    fn on_delta(&self, g: &mut Inner, agent: &str, delta: &str, iteration: i64, spoken: bool) {
        self.run_for(g, agent, spoken);
        let Some(mut run) = g.run.take() else { return };
        if spoken && !run.spoken {
            // Steered mid-way: spoken from this model call on.
            run.spoken = true;
            run.muted_through = run.muted_through.max(iteration - 1);
        }
        if iteration != run.iteration {
            // A new model call: what the last one said is complete.
            self.flush_run(g, &mut run);
            run.iteration = iteration;
            run.text.clear();
        }
        run.text.push_str(delta);
        let sentences = run.chunker.push(delta);
        if audible(&run) {
            self.enqueue(g, sentences);
        }
        g.run = Some(run);
    }

    fn on_response(&self, g: &mut Inner, agent: Option<&str>, final_text: &str, spoken: bool) {
        if let Some(mut run) = g.run.take() {
            if agent.is_none_or(|a| a == run.agent_id) {
                if spoken && !run.spoken && run.muted_through < 0 {
                    // Its text was not followed: the answer is read whole.
                    run.spoken = true;
                    run.text.clear();
                }
                self.finish_run(g, run, final_text);
                return;
            }
            // An answer nothing streamed for: the run it interrupts ends.
            self.finish_run(g, run, "");
        }
        if spoken || g.expect_next {
            self.enqueue(g, sentences_of(final_text));
        }
        g.expect_next = false;
    }

    fn adopt(g: &mut Inner) {
        let Some(run) = g.run.as_mut() else {
            g.adopt_next = true;
            return;
        };
        if run.spoken {
            return;
        }
        run.spoken = true;
        // The model call writing now did not hear the message yet.
        run.muted_through = run.muted_through.max(run.iteration);
    }

    fn flush_run(&self, g: &mut Inner, run: &mut ReplyRun) {
        let rest = run.chunker.flush();
        if audible(run) {
            self.enqueue(g, rest);
        }
        run.chunker = SentenceChunker::default();
    }

    fn finish_run(&self, g: &mut Inner, mut run: ReplyRun, final_text: &str) {
        let audible = audible(&run);
        self.flush_run(g, &mut run);
        if audible && !final_text.is_empty() {
            self.enqueue(g, unspoken(final_text, &run.text));
        }
    }

    /// Speak a line that is not a chat reply.
    pub(crate) fn say(&self, text: &str) {
        let mut g = self.lock();
        if g.closed || !self.options.speak {
            return;
        }
        self.enqueue(&mut g, sentences_of(text));
    }

    fn enqueue(&self, g: &mut Inner, sentences: Vec<String>) {
        for text in sentences.into_iter().filter(|t| !t.is_empty()) {
            g.next_id += 1;
            let id = g.next_id;
            g.queue.push_back(Queued {
                id,
                text,
                stream: None,
            });
        }
        if !g.queue.is_empty() && !g.pumping {
            g.pumping = true;
            if let Some(me) = self.me.upgrade() {
                tokio::spawn(me.pump());
            }
        }
    }

    /// Synthesis starts here (a prefetch is the item's own).
    fn begin(&self, item: &mut Queued) {
        if item.stream.is_none() {
            let speak = self.deps.speak(item.text.clone());
            item.stream = Some(tokio::spawn(speak));
        }
    }

    async fn pump(self: Arc<Self>) {
        loop {
            let (epoch, id, text, pending) = {
                let mut g = self.lock();
                if g.closed || g.queue.is_empty() {
                    break;
                }
                let epoch = g.epoch;
                let mut queue = std::mem::take(&mut g.queue);
                if let Some(first) = queue.front_mut() {
                    self.begin(first);
                }
                // The next sentence is synthesised while this one is sent and played.
                if let Some(second) = queue.get_mut(1) {
                    self.begin(second);
                }
                g.queue = queue;
                let Some(item) = g.queue.front_mut() else {
                    break;
                };
                (epoch, item.id, item.text.clone(), item.stream.take())
            };
            let Some(pending) = pending else { continue };
            let stream = match pending.await.map_err(|e| e.to_string()).and_then(|r| r) {
                Ok(s) => s,
                Err(err) => {
                    let mut g = self.lock();
                    if epoch == g.epoch {
                        tracing::error!(%err, "Speech synthesis failed");
                        self.send(json!({ "type": "error", "message": err }), None);
                        // One failure ends this reply's speech: the rest would fail the same way.
                        Self::drop_queue(&mut g);
                        if let Some(run) = g.run.as_mut() {
                            run.muted_through = i64::MAX;
                        }
                    }
                    continue;
                }
            };
            if epoch != self.epoch() {
                continue; // dropping the stream stops it
            }
            // Not over the person: a reply waits while they are talking.
            while self.held_back(epoch) {
                tokio::time::sleep(TICK).await;
            }
            if self.stale(epoch) {
                continue;
            }
            if let Err(err) = self.forward(stream, &text, epoch).await
                && epoch == self.epoch()
            {
                tracing::error!(%err, "Speech stream failed");
                self.send(json!({ "type": "error", "message": err }), None);
            }
            let mut g = self.lock();
            if epoch == g.epoch && g.queue.front().is_some_and(|q| q.id == id) {
                g.queue.pop_front();
            }
        }
        let mut g = self.lock();
        g.pumping = false;
        self.settle(&mut g);
    }

    fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    /// The person is talking: this reply waits.
    fn held_back(&self, epoch: u64) -> bool {
        let g = self.lock();
        g.endpointer.active() && epoch == g.epoch && !g.closed
    }

    /// An interruption or the close came since `epoch`.
    fn stale(&self, epoch: u64) -> bool {
        let g = self.lock();
        epoch != g.epoch || g.closed
    }

    async fn forward(
        &self,
        mut stream: SpeechStream,
        text: &str,
        epoch: u64,
    ) -> Result<(), String> {
        let rate = stream.sample_rate;
        let frame =
            usize::try_from(((u64::from(rate) * 2 * u64::from(FRAME_MS) + 500) / 1000) & !1)
                .unwrap_or(2)
                .max(2);
        let mut first = true;
        // Node cuts each chunk its fetch hands over, so its frames follow
        // the transport; here they are whole 200 ms frames, the rest last.
        let mut whole: Vec<u8> = vec![];
        let mut emit_frames = |g: &mut Inner, pending: &mut Vec<u8>, all: bool| {
            let cut = if all {
                pending.len()
            } else {
                pending.len() - pending.len() % frame
            };
            for part in pending.drain(..cut).as_slice().chunks(frame) {
                self.emit(g, part.to_vec(), rate, "pcm", first.then_some(text), None);
                first = false;
            }
        };
        while let Some(chunk) = stream.chunks.recv().await {
            let chunk = chunk?;
            let mut g = self.lock();
            if epoch != g.epoch || g.closed {
                return Ok(());
            }
            whole.extend_from_slice(&chunk);
            if !self.options.wav {
                emit_frames(&mut g, &mut whole, false);
            }
        }
        let mut g = self.lock();
        if !self.options.wav && epoch == g.epoch && !g.closed {
            emit_frames(&mut g, &mut whole, true);
        }
        if self.options.wav && !whole.is_empty() && epoch == g.epoch && !g.closed {
            let len = whole.len();
            self.emit(
                &mut g,
                pcm_to_wav(&whole, rate),
                rate,
                "wav",
                Some(text),
                Some(len),
            );
        }
        Ok(())
    }

    fn emit(
        &self,
        g: &mut Inner,
        data: Vec<u8>,
        rate: u32,
        format: &str,
        text: Option<&str>,
        pcm_bytes: Option<usize>,
    ) {
        let bytes = pcm_bytes.unwrap_or(data.len());
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let ms = ((bytes as f64 / 2.0 / f64::from(rate)) * 1000.0 + 0.5).floor() as u64;
        if !g.speaking_on {
            g.speaking_on = true;
            g.endpointer.set_speaking(true);
            self.send(json!({ "type": "speaking", "on": true }), None);
        }
        g.stop_timer();
        let now = Instant::now();
        g.play_until = Some(g.play_until.map_or(now, |p| p.max(now)) + Duration::from_millis(ms));
        let seq = g.seq;
        g.seq += 1;
        let mut frame =
            json!({ "type": "audio", "seq": seq, "format": format, "sampleRate": rate, "ms": ms });
        if let Some(t) = text.filter(|t| !t.is_empty()) {
            frame["text"] = t.into();
        }
        self.send(frame, Some(data));
    }

    /// Nothing left to send: the reply is over once the client has played it.
    fn settle(&self, g: &mut Inner) {
        if !g.speaking_on || !g.queue.is_empty() || g.quiet_timer.is_some() || g.closed {
            return;
        }
        let wait = g.play_until.map_or(Duration::ZERO, |p| {
            p.saturating_duration_since(Instant::now())
        });
        let me = self.me.clone();
        g.quiet_timer = Some(spawn(async move {
            tokio::time::sleep(wait).await;
            if let Some(me) = me.upgrade() {
                let mut g = me.lock();
                g.quiet_timer = None;
                me.quiet(&mut g);
            }
        }));
    }

    fn quiet(&self, g: &mut Inner) {
        if !g.speaking_on || !g.queue.is_empty() || g.pumping {
            return;
        }
        g.speaking_on = false;
        g.play_until = None;
        g.endpointer.set_speaking(false);
        if !g.closed {
            self.send(json!({ "type": "speaking", "on": false }), None);
        }
    }

    /// The client has played everything it was sent.
    pub(crate) fn playback_ended(&self) {
        let mut g = self.lock();
        g.stop_timer();
        self.quiet(&mut g);
    }

    fn drop_queue(g: &mut Inner) {
        g.epoch += 1;
        for item in g.queue.drain(..) {
            if let Some(s) = item.stream {
                s.abort();
            }
        }
    }

    /// Stop speaking now: the person talked over the reply, or tapped stop.
    pub(crate) fn interrupt(&self) {
        let mut g = self.lock();
        self.interrupt_locked(&mut g);
    }

    fn interrupt_locked(&self, g: &mut Inner) {
        Self::drop_queue(g);
        // The rest of this model call goes unsaid; a later one may be heard.
        if let Some(run) = g.run.as_mut() {
            run.muted_through = run.muted_through.max(run.iteration);
        }
        g.expect_next = false;
        g.stop_timer();
        if g.speaking_on {
            g.speaking_on = false;
            g.play_until = None;
            g.endpointer.set_speaking(false);
            if !g.closed {
                self.send(json!({ "type": "speaking", "on": false }), None);
            }
        }
    }

    pub(crate) async fn close(&self) {
        {
            let mut g = self.lock();
            if g.closed {
                return;
            }
            g.closed = true;
            Self::drop_queue(&mut g);
            g.stop_timer();
            // Closing the live stream lets the engine drain; the hearing
            // queue ends after the utterances already heard.
            if let Some(l) = g.live.as_mut() {
                l.up = None;
            }
            g.hearing = None;
        }
        let hearing = self
            .hearing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(h) = hearing {
            let _ = h.await;
        }
    }
}

fn audible(run: &ReplyRun) -> bool {
    run.spoken && run.iteration > run.muted_through
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    struct Protected {
        live: Mutex<Option<LiveIo>>,
        heard: Arc<Mutex<Vec<u64>>>,
    }

    impl ConversationDeps for Protected {
        fn resolve_stt(&self) -> BoxFuture<'static, Result<Ears, String>> {
            let live = self.live.lock().unwrap().take();
            Box::pin(async move {
                Ok(Ears {
                    name: "live".into(),
                    local: false,
                    live,
                })
            })
        }
        fn may_keep_listening(&self) -> BoxFuture<'static, bool> {
            Box::pin(async { false })
        }
        fn transcribe(&self, _: Vec<u8>, _: bool) -> BoxFuture<'static, Result<String, String>> {
            Box::pin(async { Ok(String::new()) })
        }
        fn speak(&self, _: String) -> BoxFuture<'static, Result<SpeechStream, String>> {
            Box::pin(async { Err("unused".into()) })
        }
        fn warm_up(&self) -> BoxFuture<'static, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn record_heard(&self, seconds: u64) -> BoxFuture<'static, ()> {
            self.heard.lock().unwrap().push(seconds);
            Box::pin(async {})
        }
    }

    /// The protection level ends the live engine mid-chat: what it heard
    /// before that is still counted.
    #[tokio::test]
    async fn protection_stop_keeps_live_usage() {
        let (up, mut up_rx) = mpsc::unbounded_channel();
        let (pieces_tx, pieces) = mpsc::unbounded_channel();
        let heard = Arc::default();
        let c = Conversation::new(
            Options {
                user_id: "u1".into(),
                session_id: "s1".into(),
                speak: false,
                wav: false,
                silence_ms: 700,
                barge_in: true,
                partials: false,
            },
            Arc::new(Protected {
                live: Mutex::new(Some(LiveIo {
                    up,
                    pieces,
                    manual_turns: false,
                })),
                heard: Arc::clone(&heard),
            }),
            Box::new(|_, _| {}),
        );
        c.start().await.unwrap();
        c.push_audio(&vec![0; 32_000]);
        assert!(matches!(up_rx.recv().await, Some(Input::Audio(pcm)) if pcm.len() == 32_000));
        pieces_tx.send(Ok(Text::Delta("hello".into()))).unwrap();
        c.utterance(Utterance {
            pcm: vec![],
            final_text: None,
        })
        .await
        .unwrap();
        assert!(
            c.lock().live.is_none(),
            "protection must end the live engine"
        );
        drop(pieces_tx);
        tokio::time::timeout(Duration::from_secs(2), async {
            while heard.lock().unwrap().is_empty() {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*heard.lock().unwrap(), [1]);
    }

    #[tokio::test]
    async fn manual_conversation_captions_precede_commit_and_only_final_text_becomes_a_turn() {
        let (up, mut input) = mpsc::unbounded_channel();
        let (pieces_tx, pieces) = mpsc::unbounded_channel();
        let (frames_tx, mut frames) = mpsc::unbounded_channel();
        let c = Conversation::new(
            Options {
                user_id: "u1".into(),
                session_id: "s1".into(),
                speak: false,
                wav: false,
                silence_ms: 700,
                barge_in: true,
                partials: true,
            },
            Arc::new(Protected {
                live: Mutex::new(Some(LiveIo {
                    up,
                    pieces,
                    manual_turns: true,
                })),
                heard: Arc::default(),
            }),
            Box::new(move |frame, _| {
                let _ = frames_tx.send(frame);
            }),
        );
        c.start().await.unwrap();
        let loud: Vec<u8> = (0..640)
            .flat_map(|i| (if i % 2 == 0 { 9000i16 } else { -9000i16 }).to_le_bytes())
            .collect();
        tokio::time::timeout(Duration::from_secs(3), async {
            for _ in 0..10 {
                c.push_audio(&[0; 1280]);
            }
            assert!(
                input.try_recv().is_err(),
                "idle silence stays out of the provider buffer"
            );
            for _ in 0..30 {
                c.push_audio(&loud);
            }
            let mut heard_audio = false;
            while let Ok(frame) = input.try_recv() {
                assert!(matches!(frame, Input::Audio(_)), "speech has not ended");
                heard_audio = true;
            }
            assert!(heard_audio);
            pieces_tx
                .send(Ok(Text::Delta("Search for".into())))
                .unwrap();
            loop {
                let frame = frames.recv().await.unwrap();
                assert_ne!(frame["type"], "utterance");
                if frame["type"] == "transcript" {
                    assert_eq!(frame["text"], "Search for");
                    break;
                }
            }
            for _ in 0..25 {
                c.push_audio(&[0; 1280]);
            }
            loop {
                if let Input::Commit(reply) = input.recv().await.unwrap() {
                    reply.send("Search the knowledge base.".into()).unwrap();
                    break;
                }
            }
            loop {
                let frame = frames.recv().await.unwrap();
                if frame["type"] == "utterance" {
                    assert_eq!(frame["text"], "Search the knowledge base.");
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(pieces_tx);
        c.close().await;
    }
}
