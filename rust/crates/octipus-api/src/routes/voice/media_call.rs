//! One phone call on a carrier's media stream: `PhoneMediaCall`
//! (src/voice/telephony/media-call.ts) and the socket end of
//! `/voice/media/{provider}` (src/api/voice-media-ws.ts).
//!
//!   caller μ-law ─▶ 16 kHz PCM ─▶ endpointer ─▶ transcription ─▶ the caller's turn
//!   caller ◀─ paced 20 ms μ-law frames ◀─ speech ◀─ sentence chunker ◀─ the reply, as written
//!
//! What the caller says while a reply is prepared cancels it; talking over
//! a reply being spoken (barge-in) stops it and clears what the carrier holds.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use base64::Engine as _;
use futures_util::future::BoxFuture;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::{OnceCell, mpsc};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;

use super::assistant::{AssistantDeps, PhoneAssistant, TurnEvent};
use super::engines::{SpeechReq, pcm16k_mono_to_wav};
use super::media::{
    EndpointEvent, Endpointer, FRAME_MS, InboundDecoder, OutboundEncoder, SentenceChunker, Wire,
    WireEvent, sentences_of,
};
use super::reply::{ReplyPiece, stream_phone_reply};
use super::speech::{Dir, Speech};
use super::telephony::{self, Call};
use crate::AppState;
use crate::routes::settings::ctx;

/// Audio is sent this far ahead of real time.
const LEAD: Duration = Duration::from_millis(100);
/// How long before the endpointer reports speech it may have begun: the audio
/// it holds back plus the longest onset it waits for.
const ONSET: Duration = Duration::from_millis(600);
/// After the last frame's play time, the line is quiet this much later.
const PLAYOUT_MARGIN: Duration = Duration::from_millis(120);

/// What the call sends to the carrier (`PhoneMediaTransport`), and its hangup.
#[derive(Debug)]
enum Out {
    Audio(Vec<u8>),
    Clear,
    Mark(String),
    Hangup,
}

/// A sentence's synthesis: its sample rate and PCM.
type Synth = JoinHandle<Result<(u32, Vec<u8>), String>>;

struct Queued {
    seq: u64,
    text: String,
    synth: Option<Synth>,
    /// The open question this belongs to.
    question: Option<Asks>,
}

/// A sentence of an open question's line.
#[derive(Clone)]
struct Asks {
    id: String,
    /// With it the caller has been told what is asked.
    told: bool,
}

/// `ReplyTurn`, field for field.
#[allow(clippy::struct_excessive_bools)]
struct Turn {
    id: u64,
    writer: Option<AbortHandle>,
    chunker: SentenceChunker,
    encoder: OutboundEncoder,
    queue: VecDeque<Queued>,
    pumping: bool,
    written: bool,
    finished: bool,
    sent_audio: bool,
    spoken: Vec<String>,
    recorded: bool,
    end_call: bool,
    mark: String,
    /// The question this reply has put to the caller, once all of it is sent.
    asked: Option<String>,
}

/// What the caller says as text, and text as speech: the install's engines.
trait Voice: Send + Sync {
    fn listen(&self, call_id: &str) -> BoxFuture<'static, Result<(), String>>;
    fn transcribe(&self, pcm: Vec<u8>) -> BoxFuture<'static, Result<String, String>>;
    fn speak(&self, text: String) -> BoxFuture<'static, Result<(u32, Vec<u8>), String>>;
}

struct LiveVoice {
    state: Arc<AppState>,
    /// The conversation the call belongs to: its level decides which engines
    /// may hear and speak it.
    session: Option<String>,
}

impl Voice for LiveVoice {
    fn listen(&self, call_id: &str) -> BoxFuture<'static, Result<(), String>> {
        let (state, call_id) = (Arc::clone(&self.state), call_id.to_owned());
        let session = self.session.clone();
        Box::pin(async move {
            // ponytail: every engine transcribes each utterance whole; a
            // live (realtime) engine's continuous hearing is 3j-3b-7d's.
            let sp = Speech::new(&state).map_err(|e| e.to_string())?;
            let req = SpeechReq {
                session: session.as_deref(),
                allow_hosted: true,
                ..SpeechReq::default()
            };
            match sp.pick_for(Dir::Stt, &req).await {
                Ok(Ok(row)) => {
                    tracing::info!(callId = %call_id, engine = %row.name, live = false, "Phone media call listening");
                    Ok(())
                }
                Ok(Err((e, _))) => Err(e),
                Err(e) => Err(e.to_string()),
            }
        })
    }

    fn transcribe(&self, pcm: Vec<u8>) -> BoxFuture<'static, Result<String, String>> {
        let state = Arc::clone(&self.state);
        let session = self.session.clone();
        Box::pin(async move {
            let sp = Speech::new(&state).map_err(|e| e.to_string())?;
            let req = SpeechReq {
                session: session.as_deref(),
                allow_hosted: true,
                ..SpeechReq::default()
            };
            let heard = sp
                .transcribe_with_lane(&pcm16k_mono_to_wav(&pcm), &req, Some("wav"), false)
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("{e:?}"))?;
            Ok(heard.text)
        })
    }

    fn speak(&self, text: String) -> BoxFuture<'static, Result<(u32, Vec<u8>), String>> {
        let state = Arc::clone(&self.state);
        let session = self.session.clone();
        Box::pin(async move { speak(&state, &text, session.as_deref()).await })
    }
}

/// An utterance to transcribe, and the question it answers
/// ([`PhoneAssistant::answers`]).
type Utterance = (Vec<u8>, Option<String>);

#[allow(clippy::struct_excessive_bools)] // `PhoneMediaCall`'s own flags
struct Inner {
    endpointer: Endpointer,
    decoder: InboundDecoder,
    closed: bool,
    ending: bool,
    hearing: Option<mpsc::UnboundedSender<Utterance>>,
    /// The question the utterance being heard answers.
    answers: Option<String>,
    pending_utterances: usize,
    unanswered: bool,
    /// Speech synthesis failed: nothing is said unasked until something new
    /// comes up.
    mute: bool,
    turn: Option<Turn>,
    turn_seq: u64,
    item_seq: u64,
    speaking_on: bool,
    play_cursor: Option<Instant>,
    quiet_timer: Option<AbortHandle>,
}

impl Inner {
    fn turn(&mut self, id: u64) -> Option<&mut Turn> {
        self.turn.as_mut().filter(|t| t.id == id)
    }

    fn stop_timer(&mut self) {
        if let Some(t) = self.quiet_timer.take() {
            t.abort();
        }
    }
}

/// `PhoneMediaCall`.
pub(crate) struct MediaCall {
    me: Weak<Self>,
    state: Arc<AppState>,
    voice: Arc<dyn Voice>,
    call_id: String,
    trouble: String,
    assistant: Option<Arc<PhoneAssistant>>,
    out: mpsc::UnboundedSender<Out>,
    started: OnceCell<Result<(), String>>,
    hearing_task: Mutex<Option<JoinHandle<()>>>,
    inner: Mutex<Inner>,
}

fn spawn<F: Future<Output = ()> + Send + 'static>(f: F) -> AbortHandle {
    tokio::spawn(f).abort_handle()
}

impl MediaCall {
    #[allow(clippy::too_many_arguments)] // what one connection brings
    fn new(
        state: Arc<AppState>,
        voice: Arc<dyn Voice>,
        call_id: String,
        silence_ms: u32,
        barge_in: bool,
        trouble: String,
        assistant: Option<Arc<PhoneAssistant>>,
        out: mpsc::UnboundedSender<Out>,
    ) -> Arc<Self> {
        let (hear_tx, mut hear_rx) = mpsc::unbounded_channel::<Utterance>();
        let call = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            state,
            voice,
            call_id,
            trouble,
            assistant,
            out,
            started: OnceCell::new(),
            hearing_task: Mutex::default(),
            inner: Mutex::new(Inner {
                endpointer: Endpointer::new(silence_ms, barge_in),
                decoder: InboundDecoder::default(),
                closed: false,
                ending: false,
                hearing: Some(hear_tx),
                answers: None,
                pending_utterances: 0,
                unanswered: false,
                mute: false,
                turn: None,
                turn_seq: 0,
                item_seq: 0,
                speaking_on: false,
                play_cursor: None,
                quiet_timer: None,
            }),
        });
        if let Some(a) = &call.assistant {
            let me = Arc::downgrade(&call);
            a.on_wake(move || {
                if let Some(me) = me.upgrade() {
                    let mut g = me.lock();
                    g.mute = false;
                    me.answer(&mut g);
                }
            });
        }
        // Utterances are transcribed one after the other.
        let me = Arc::clone(&call);
        let task = tokio::spawn(async move {
            while let Some((pcm, answers)) = hear_rx.recv().await {
                if let Err(err) = me.utterance(pcm, answers).await {
                    tracing::error!(%err, callId = %me.call_id, "Utterance could not be transcribed");
                    me.apologise();
                }
                let mut g = me.lock();
                g.pending_utterances -= 1;
                me.answer(&mut g);
            }
        });
        *call
            .hearing_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        call
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arc(&self) -> Option<Arc<Self>> {
        self.me.upgrade()
    }

    /// `start()`: the Transcription lane must have an engine.
    async fn start(&self) -> Result<(), String> {
        self.started
            .get_or_init(|| self.voice.listen(&self.call_id))
            .await
            .clone()
    }

    /// One media frame from the caller, base64 μ-law.
    fn push_media(&self, payload: &str) {
        let Some(mulaw) = telephony::node_base64(payload) else {
            return;
        };
        let mut g = self.lock();
        if g.closed {
            return;
        }
        let pcm = g.decoder.push(&mulaw);
        let was_active = g.endpointer.active();
        let events = g.endpointer.push(&pcm);
        let mut ended = false;
        let mut barged = false;
        for event in events {
            match event {
                // The start of the speech that has just barged in.
                EndpointEvent::SpeechStart if std::mem::take(&mut barged) => {}
                EndpointEvent::BargeIn | EndpointEvent::SpeechStart => {
                    barged = matches!(event, EndpointEvent::BargeIn);
                    // Before the reply is cut off: what is cut off here may be
                    // the line that this answers.
                    let began = Instant::now().checked_sub(ONSET);
                    g.answers = self
                        .assistant
                        .as_ref()
                        .zip(began)
                        .and_then(|(a, began)| a.answers(began));
                    self.cancel_reply(&mut g);
                }
                EndpointEvent::SpeechEnd(pcm) => {
                    ended = true;
                    g.pending_utterances += 1;
                    let answers = g.answers.take();
                    if let Some(h) = &g.hearing {
                        let _ = h.send((pcm, answers));
                    }
                }
            }
        }
        // A sound too short to be a turn ended without one: a cancelled reply is owed again.
        if was_active && !g.endpointer.active() && !ended {
            self.answer(&mut g);
        }
    }

    async fn utterance(&self, pcm: Vec<u8>, answers: Option<String>) -> Result<(), String> {
        self.start().await?;
        let text = self.voice.transcribe(pcm).await?;
        let text = text.trim();
        if text.is_empty() || self.lock().closed {
            return Ok(());
        }
        tracing::info!(callId = %self.call_id, heard = %text.chars().take(200).collect::<String>(), "Phone turn heard");
        telephony::record_turn(&self.call_id, "user", text);
        if let Some(a) = &self.assistant {
            a.heard(text, answers);
        }
        let mut g = self.lock();
        g.unanswered = true;
        g.mute = false;
        Ok(())
    }

    /// Reply to what is unanswered, or ask an open question that was not
    /// read out, unless the caller is still talking or being transcribed.
    fn answer(&self, g: &mut Inner) {
        if g.closed || g.ending || g.turn.is_some() {
            return;
        }
        if g.endpointer.active() || g.pending_utterances > 0 {
            return;
        }
        let owes = !g.mute && self.assistant.as_ref().is_some_and(|a| a.owes());
        if !g.unanswered && !owes {
            return;
        }
        let id = Self::new_turn(g);
        if let Some(me) = self.arc() {
            let writer = spawn(async move { me.write(id).await });
            if let Some(t) = g.turn(id) {
                t.writer = Some(writer);
            }
        }
    }

    fn new_turn(g: &mut Inner) -> u64 {
        g.turn_seq += 1;
        let id = g.turn_seq;
        g.turn = Some(Turn {
            id,
            writer: None,
            chunker: SentenceChunker::default(),
            encoder: OutboundEncoder::default(),
            queue: VecDeque::new(),
            pumping: false,
            written: false,
            finished: false,
            sent_audio: false,
            spoken: Vec::new(),
            recorded: false,
            end_call: false,
            mark: format!("reply-{id}"),
            asked: None,
        });
        id
    }

    /// Read the reply as it is written, queueing each sentence as it completes.
    async fn write(self: Arc<Self>, id: u64) {
        let mut rx = match &self.assistant {
            Some(a) => a.reply(),
            None => stream_phone_reply(Arc::clone(&self.state), self.call_id.clone()),
        };
        loop {
            let piece = rx
                .recv()
                .await
                .unwrap_or_else(|| ReplyPiece::Failed("the reply stopped".into()));
            let mut g = self.lock();
            let trouble = self.trouble.clone();
            let Some(t) = g.turn(id) else { return };
            match piece {
                ReplyPiece::Delta(d) => {
                    let s = t.chunker.push(&d);
                    self.enqueue(&mut g, id, s, None);
                }
                ReplyPiece::Question {
                    id: question,
                    what,
                    how,
                } => {
                    // Sentences of their own: when the caller has been told
                    // what is asked is known.
                    let s = t.chunker.flush();
                    self.enqueue(&mut g, id, s, None);
                    for (part, told) in [(what.as_str(), true), (how, false)] {
                        let asks = Asks {
                            id: question.clone(),
                            told,
                        };
                        self.enqueue(&mut g, id, sentences_of(part), Some(&asks));
                    }
                }
                ReplyPiece::Done { end_call } => {
                    t.end_call = end_call;
                    let s = t.chunker.flush();
                    self.enqueue(&mut g, id, s, None);
                    break;
                }
                ReplyPiece::Failed(err) => {
                    tracing::error!(%err, callId = %self.call_id, "Phone reply failed");
                    // Nothing said yet: tell the caller rather than leave them in silence.
                    if t.queue.is_empty() && !t.sent_audio && !trouble.is_empty() {
                        t.recorded = true;
                        g.item_seq += 1;
                        let seq = g.item_seq;
                        if let Some(t) = g.turn(id) {
                            t.queue.push_back(Queued {
                                seq,
                                text: trouble,
                                synth: None,
                                question: None,
                            });
                        }
                    }
                    break;
                }
            }
        }
        let mut g = self.lock();
        if let Some(t) = g.turn(id) {
            t.written = true;
            spawn(Arc::clone(&self).pump(id));
        }
    }

    fn enqueue(&self, g: &mut Inner, id: u64, sentences: Vec<String>, question: Option<&Asks>) {
        let mut sentences = sentences.into_iter().filter(|s| !s.is_empty()).peekable();
        while let Some(text) = sentences.next() {
            let last = sentences.peek().is_none();
            g.item_seq += 1;
            let seq = g.item_seq;
            if let Some(t) = g.turn(id) {
                t.queue.push_back(Queued {
                    seq,
                    text,
                    synth: None,
                    question: question.map(|q| Asks {
                        id: q.id.clone(),
                        told: q.told && last,
                    }),
                });
            }
        }
        let Some(t) = g.turn(id) else { return };
        // A sentence that completes while the one before it is spoken is synthesised now.
        if t.pumping
            && let Some(next) = t.queue.get_mut(1)
        {
            self.begin(next);
        }
        if !t.queue.is_empty()
            && let Some(me) = self.arc()
        {
            spawn(me.pump(id));
        }
    }

    /// Start synthesising `item` (once).
    fn begin(&self, item: &mut Queued) {
        if item.synth.is_some() {
            return;
        }
        item.synth = Some(tokio::spawn(self.voice.speak(item.text.clone())));
    }

    async fn pump(self: Arc<Self>, id: u64) {
        {
            let mut g = self.lock();
            let Some(t) = g.turn(id) else { return };
            if t.pumping || t.finished {
                return;
            }
            t.pumping = true;
        }
        loop {
            let (seq, text, synth, question) = {
                let mut g = self.lock();
                if g.closed {
                    break;
                }
                let Some(t) = g.turn(id) else { break };
                let Some(item) = t.queue.front_mut() else {
                    break;
                };
                self.begin(item);
                let picked = (
                    item.seq,
                    item.text.clone(),
                    item.synth.take(),
                    item.question.clone(),
                );
                // The next sentence is synthesised while this one is sent and played.
                if let Some(next) = t.queue.get_mut(1) {
                    self.begin(next);
                }
                picked
            };
            let spoken = match synth {
                Some(h) => h.await.unwrap_or_else(|e| Err(e.to_string())),
                None => Err("synthesis was not started".into()),
            };
            // A question's sentence without a sound was not asked.
            let spoken = match spoken {
                Ok((_, pcm)) if pcm.is_empty() && question.is_some() => {
                    Err("the engine returned no sound".into())
                }
                other => other,
            };
            let (rate, pcm) = match spoken {
                Ok(v) => v,
                Err(err) => {
                    let mut g = self.lock();
                    if let Some(t) = g.turn(id) {
                        tracing::error!(%err, callId = %self.call_id, "Phone speech synthesis failed");
                        // One failure ends this reply's speech. A question in
                        // it was not asked.
                        t.queue.clear();
                        t.asked = None;
                        g.mute = true;
                    }
                    break;
                }
            };
            {
                let mut g = self.lock();
                let closed = g.closed;
                let Some(t) = g.turn(id).filter(|_| !closed) else {
                    break;
                };
                t.spoken.push(text);
            }
            self.forward(id, rate, &pcm).await;
            let mut g = self.lock();
            let over = g.play_cursor.unwrap_or_else(Instant::now);
            if let Some(t) = g.turn(id)
                && t.queue.front().is_some_and(|q| q.seq == seq)
            {
                t.queue.pop_front();
                if let (Some(a), Some(q)) = (&self.assistant, &question)
                    && q.told
                {
                    a.told(&q.id, over);
                }
                t.asked = question.map(|q| q.id);
            }
        }
        let done = {
            let mut g = self.lock();
            let closed = g.closed;
            g.turn(id).is_some_and(|t| {
                t.pumping = false;
                !closed && t.written && t.queue.is_empty()
            })
        };
        if done {
            self.finish(id).await;
        }
    }

    /// One sentence's PCM → frames, paced.
    async fn forward(&self, id: u64, rate: u32, pcm: &[u8]) {
        let frames = {
            let mut g = self.lock();
            let Some(t) = g.turn(id) else { return };
            t.encoder.push(pcm, rate)
        };
        for frame in frames {
            if !self.emit(id, frame).await {
                return;
            }
        }
    }

    /// Send one frame and keep at most `LEAD` ahead of real time.
    async fn emit(&self, id: u64, frame: Vec<u8>) -> bool {
        let ahead = {
            let mut g = self.lock();
            if g.closed || g.turn(id).is_none() {
                return false;
            }
            if !g.speaking_on {
                g.speaking_on = true;
                g.endpointer.set_speaking(true);
            }
            g.stop_timer();
            if let Some(t) = g.turn(id) {
                t.sent_audio = true;
            }
            let now = Instant::now();
            let cursor = g.play_cursor.filter(|c| *c >= now).unwrap_or(now);
            let _ = self.out.send(Out::Audio(frame));
            let cursor = cursor + Duration::from_millis(FRAME_MS);
            g.play_cursor = Some(cursor);
            cursor.saturating_duration_since(now + LEAD)
        };
        if !ahead.is_zero() {
            tokio::time::sleep(ahead).await;
        }
        true
    }

    /// The whole reply has been handed over: it is over once the carrier played it.
    async fn finish(&self, id: u64) {
        let tail = {
            let mut g = self.lock();
            let Some(t) = g.turn(id) else { return };
            if t.finished {
                return;
            }
            t.finished = true;
            t.encoder.flush()
        };
        if let Some(tail) = tail {
            self.emit(id, tail).await;
        }
        let mut g = self.lock();
        if g.closed || g.turn(id).is_none() {
            return;
        }
        g.unanswered = false;
        let Some(t) = g.turn(id) else { return };
        self.record(t);
        if !t.sent_audio {
            // Nothing could be said, and trying again at once would not help.
            g.mute = true;
            self.quiet(&mut g, id);
            return;
        }
        let _ = self.out.send(Out::Mark(t.mark.clone()));
        // The carrier reports the mark when it gets there; this is for one that does not.
        let wait = g.play_cursor.map_or(Duration::ZERO, |c| {
            c.saturating_duration_since(Instant::now())
        }) + PLAYOUT_MARGIN;
        if let Some(me) = self.arc() {
            g.quiet_timer = Some(spawn(async move {
                tokio::time::sleep(wait).await;
                let mut g = me.lock();
                g.quiet_timer = None;
                me.quiet(&mut g, id);
            }));
        }
    }

    /// `markReached(name)`.
    fn mark_reached(&self, name: &str) {
        let mut g = self.lock();
        let reached = g
            .turn
            .as_ref()
            .filter(|t| t.finished && t.mark == name)
            .map(|t| t.id);
        if let Some(id) = reached {
            self.quiet(&mut g, id);
        }
    }

    /// The reply has been played to its end: the line is the caller's again.
    fn quiet(&self, g: &mut Inner, id: u64) {
        if g.closed || g.turn(id).is_none() {
            return;
        }
        g.stop_timer();
        let turn = g.turn.take();
        let asked = turn.as_ref().and_then(|t| t.asked.as_ref());
        if let (Some(a), Some(q)) = (&self.assistant, asked) {
            a.finished(q);
        }
        g.speaking_on = false;
        g.play_cursor = None;
        g.endpointer.set_speaking(false);
        if turn.is_some_and(|t| t.end_call) {
            g.ending = true;
            let _ = self.out.send(Out::Hangup);
            return;
        }
        self.answer(g);
    }

    /// Put what the caller was told on the call's history, once.
    fn record(&self, t: &mut Turn) {
        if t.recorded {
            return;
        }
        t.recorded = true;
        let text = t.spoken.join(" ");
        let text = text.trim();
        if !text.is_empty() && t.sent_audio {
            telephony::record_turn(&self.call_id, "assistant", text);
        }
    }

    /// Say the stock apology (a turn could not be transcribed).
    fn apologise(&self) {
        let mut g = self.lock();
        if g.closed || g.ending || g.turn.is_some() || self.trouble.is_empty() {
            return;
        }
        let id = Self::new_turn(&mut g);
        g.item_seq += 1;
        let seq = g.item_seq;
        if let Some(t) = g.turn(id) {
            t.written = true;
            t.recorded = true;
            t.queue.push_back(Queued {
                seq,
                text: self.trouble.clone(),
                synth: None,
                question: None,
            });
        }
        if let Some(me) = self.arc() {
            spawn(me.pump(id));
        }
    }

    /// Stop the reply in flight: the caller talked over it, or went on talking.
    fn cancel_reply(&self, g: &mut Inner) {
        let Some(mut t) = g.turn.take() else { return };
        if let Some(w) = t.writer.take() {
            w.abort();
        }
        t.queue.clear();
        if let Some(a) = &self.assistant {
            a.cut_off();
        }
        g.stop_timer();
        if g.speaking_on {
            g.speaking_on = false;
            g.endpointer.set_speaking(false);
        }
        if t.sent_audio {
            let _ = self.out.send(Out::Clear);
            g.play_cursor = None;
            g.unanswered = false;
            self.record(&mut t);
            tracing::info!(callId = %self.call_id, "Phone reply interrupted by the caller");
        }
        // Else not a word was heard: it stays unanswered, answered with what comes now.
    }

    /// The call is over: stop its work, wait for the transcriptions in flight.
    async fn close(&self) {
        {
            let mut g = self.lock();
            if g.closed {
                return;
            }
            g.closed = true;
            if let Some(mut t) = g.turn.take() {
                if let Some(w) = t.writer.take() {
                    w.abort();
                }
                t.queue.clear();
            }
            g.stop_timer();
            g.hearing = None;
        }
        let task = self
            .hearing_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

/// `streamSpeechWithLane(text)`: its rate and samples.
// ponytail: an engine that streams PCM is read to its end before the first
// frame leaves; feed the encoder chunk by chunk if a long sentence's first
// audio comes too late.
async fn speak(
    state: &Arc<AppState>,
    text: &str,
    session: Option<&str>,
) -> Result<(u32, Vec<u8>), String> {
    let req = SpeechReq {
        session,
        allow_hosted: true,
        ..SpeechReq::default()
    };
    let mut stream = super::engines::stream_speech_with_lane(state, text, &req)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| match e {
            super::engines::LaneError::NotConfigured => Dir::Tts.not_configured().to_owned(),
            super::engines::LaneError::Failed(m) => m,
        })?;
    let mut pcm = Vec::new();
    while let Some(chunk) = stream.chunks.recv().await {
        pcm.extend_from_slice(&chunk?);
    }
    Ok((stream.sample_rate, pcm))
}

// ── the socket (voice-media-ws.ts) ──────────────────────────────────────

/// The live dependencies of the call assistant: the process's agent
/// service, its permission manager and the gateway bus.
struct LiveDeps {
    state: Weak<AppState>,
    user_id: String,
    session_id: String,
}

impl AssistantDeps for LiveDeps {
    fn send(&self, text: String) -> BoxFuture<'static, Result<String, String>> {
        let state = self.state.clone();
        let (user, session) = (self.user_id.clone(), self.session_id.clone());
        Box::pin(async move {
            let state = state.upgrade().ok_or("front shut down")?;
            let chat = state
                .gateway_handler()
                .and_then(|d| d.chat())
                .ok_or("No agent service runs in this process.")?;
            chat.phone_turn(session, user, text).await
        })
    }

    fn answer_permission(
        &self,
        request_id: String,
        allow: bool,
    ) -> BoxFuture<'static, Result<(), String>> {
        let state = self.state.clone();
        let user = self.user_id.clone();
        Box::pin(async move {
            let state = state.upgrade().ok_or("front shut down")?;
            let d = state.gateway_handler().ok_or("no gateway")?;
            let p = d.permissions();
            let done = if allow {
                p.approve(&request_id, &user, Some("allowed by voice on a phone call"))
                    .await
            } else {
                p.deny(&request_id, &user, Some("refused on a phone call"))
                    .await
            };
            // Too late for a yes: an expired row would keep its tool waiting.
            if allow && matches!(done, Ok(false)) {
                return p
                    .deny(&request_id, &user, Some("expired before the answer"))
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string());
            }
            done.map(|_| ()).map_err(|e| e.to_string())
        })
    }

    fn answer_approval(
        &self,
        request_id: String,
        approve: bool,
        said: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        let state = self.state.clone();
        let user = self.user_id.clone();
        Box::pin(async move {
            use crate::approvals::{Decision, Responder};
            let state = state.upgrade().ok_or("front shut down")?;
            let said = Some(said.as_str()).filter(|s| !s.is_empty());
            let owner = Responder::Owner(&user);
            match state
                .approvals
                .decide(&state, &request_id, owner, approve, said)
                .await
                .map_err(|e| e.to_string())?
            {
                // A yes to what cannot be allowed this way: still open.
                Decision::Refused(why) if approve => Err(why),
                _ => Ok(()),
            }
        })
    }
}

/// `Number(value)` of a setting.
fn js_number(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if s.trim().is_empty() => 0.0,
        Value::String(s) => s.trim().parse().unwrap_or(f64::NAN),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Null => 0.0,
        _ => f64::NAN,
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The carrier opened the stream: the call, its settings, its assistant.
async fn start_call(
    state: &Arc<AppState>,
    provider: &str,
    call_sid: &str,
    out: mpsc::UnboundedSender<Out>,
) -> Result<
    (
        Arc<MediaCall>,
        Option<(Arc<PhoneAssistant>, Vec<u64>)>,
        String,
    ),
    String,
> {
    // The webhook that answered the call registered it; a stream without one gets its own.
    let call = if let Some(c) = telephony::call_by_provider_id(call_sid) {
        c
    } else {
        let rand = uuid::Uuid::new_v4().simple().to_string();
        let now = now_ms();
        let mut metadata = serde_json::Map::new();
        metadata.insert("mode".into(), "conversation".into());
        metadata.insert("conversationHistory".into(), json!([]));
        let c = Call {
            id: format!("stream-{now}-{}", &rand[..6]),
            provider: provider.to_owned(),
            provider_call_id: call_sid.to_owned(),
            direction: "inbound",
            from: String::new(),
            to: String::new(),
            status: "active",
            started_at: now,
            answered_at: Some(now),
            ended_at: None,
            metadata,
        };
        telephony::create_call(c.clone());
        c
    };
    let c = ctx(state).await.map_err(|e| e.to_string())?;
    let get = async |k: &str| c.get(k).await.map_err(|e| e.to_string());
    let silence = js_number(&get("voice.endpointSilenceMs").await?);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let silence_ms = if silence.is_finite() && silence > 0.0 {
        silence.clamp(300.0, 3000.0) as u32
    } else {
        700
    };
    let barge_in = get("voice.bargeIn").await? != Value::Bool(false);
    let language = get("voice.language").await?.as_str().map(str::to_owned);
    telephony::update_status(&call.id, "active");
    telephony::set_metadata(&call.id, "streaming", Value::Bool(true));

    let owner = call.metadata.get("assistant");
    let assistant = match (
        owner.and_then(|o| o["userId"].as_str()),
        owner.and_then(|o| o["sessionId"].as_str()),
    ) {
        (Some(user), Some(session)) => {
            let a = PhoneAssistant::new(
                call.id.clone(),
                user.to_owned(),
                session.to_owned(),
                language.clone(),
                Arc::new(LiveDeps {
                    state: Arc::downgrade(state),
                    user_id: user.to_owned(),
                    session_id: session.to_owned(),
                }),
            );
            let token = state.gateway().map(|gw| {
                let weak = Arc::downgrade(&a);
                let handler: octipus_agent::hub::Handler = Arc::new(move |e| {
                    if let Some(a) = weak.upgrade() {
                        a.on_event(&TurnEvent {
                            kind: e.event.kind.clone(),
                            session_id: e.event.session_id.clone(),
                            user_id: e.event.user_id.clone(),
                            payload: e.event.payload.clone(),
                        });
                    }
                });
                let bus = gw.hub().bus();
                [
                    "chat.delta",
                    "permission.request",
                    "permission.resolved",
                    "agent.approval_required",
                    "approval.resolved",
                ]
                .map(|kind| bus.subscribe(kind, Arc::clone(&handler)))
            });
            tracing::info!(callId = %call.id, userId = user, "phone call answered by the full assistant");
            Some((a, token.map(Vec::from).unwrap_or_default()))
        }
        _ => None,
    };
    let media = MediaCall::new(
        Arc::clone(state),
        Arc::new(LiveVoice {
            state: Arc::clone(state),
            session: telephony::session_of(&call.id),
        }),
        call.id.clone(),
        silence_ms,
        barge_in,
        telephony::phrase("trouble", language.as_deref()).to_owned(),
        assistant.as_ref().map(|(a, _)| Arc::clone(a)),
        out,
    );
    Ok((media, assistant, call.id))
}

/// Per socket: what `MediaState` holds.
struct MediaSocket {
    state: Arc<AppState>,
    provider: String,
    wire: Wire,
    call_sid: String,
    stream_id: Option<String>,
    call_id: Option<String>,
    call: Option<Arc<MediaCall>>,
    assistant: Option<(Arc<PhoneAssistant>, Vec<u64>)>,
    stopped: bool,
}

impl MediaSocket {
    /// `markEnded`: the call is over; hang it up when the carrier did not stop it.
    async fn mark_ended(&mut self) {
        if let Some((a, tokens)) = self.assistant.take() {
            a.close().await;
            // Its turn runs on without the caller: what it still asks is
            // refused until it ends.
            let state = Arc::downgrade(&self.state);
            tokio::spawn(async move {
                a.ended().await;
                if let Some(gw) = state.upgrade().as_ref().and_then(|s| s.gateway()) {
                    for t in tokens {
                        gw.hub().bus().unsubscribe(t);
                    }
                }
            });
        }
        let Some(id) = &self.call_id else { return };
        let Some(call) = telephony::call(id) else {
            return;
        };
        if telephony::is_final_status(call.status) {
            return;
        }
        telephony::update_status(id, "ended");
        if self.stopped {
            return;
        }
        // The socket went away without the carrier stopping the stream: hang it up.
        if let Err(err) = self.end_carrier_call().await {
            tracing::debug!(%err, callId = %id, "carrier call was already over");
        }
    }

    async fn end_carrier_call(&self) -> Result<(), String> {
        let c = ctx(&self.state).await.map_err(|e| e.to_string())?;
        match super::telephony_provider(&self.state, &c, Some(&self.provider))
            .await
            .map_err(|e| e.to_string())?
        {
            Some(p) => p.end_call(&self.call_sid).await,
            None => Ok(()),
        }
    }

    fn frame(&self, out: &Out) -> Option<Value> {
        let sid = self.stream_id.as_deref()?;
        Some(match out {
            Out::Audio(f) => self
                .wire
                .audio(sid, &base64::engine::general_purpose::STANDARD.encode(f)),
            Out::Clear => self.wire.clear(sid),
            Out::Mark(name) => self.wire.mark(sid, name),
            Out::Hangup => return None,
        })
    }
}

/// What a carrier frame asks of the socket loop.
enum Next {
    Go,
    Close(u16, &'static str),
    End,
}

/// One frame from the carrier (`handleMediaFrame`).
async fn handle_frame(st: &mut MediaSocket, raw: &str, out: &mpsc::UnboundedSender<Out>) -> Next {
    let Ok(frame) = serde_json::from_str::<Value>(raw) else {
        tracing::warn!("voice media stream sent a frame that is not JSON");
        return Next::Go;
    };
    match st.wire.read(&frame) {
        WireEvent::Start { call_id, stream_id } => {
            if st.stream_id.is_some() {
                return Next::Go; // one stream per socket
            }
            if call_id != st.call_sid {
                tracing::warn!(provider = %st.provider, "voice media stream is for another call than its token; closing");
                return Next::Close(4003, "Stream does not match its token");
            }
            st.stream_id = Some(if stream_id.is_empty() {
                call_id
            } else {
                stream_id
            });
            match start_call(&st.state, &st.provider, &st.call_sid, out.clone()).await {
                Ok((media, assistant, call_id)) => {
                    st.call_id = Some(call_id);
                    st.assistant = assistant;
                    st.call = Some(Arc::clone(&media));
                    let out = out.clone();
                    tokio::spawn(async move {
                        if let Err(err) = media.start().await {
                            // Nothing can hear the caller: end the call.
                            tracing::error!(%err, callId = %media.call_id, "phone media call cannot listen (no transcription engine); hanging up");
                            let _ = out.send(Out::Hangup);
                        }
                    });
                    Next::Go
                }
                Err(err) => {
                    tracing::error!(%err, "phone media call could not start");
                    Next::Close(1011, "Call could not start")
                }
            }
        }
        WireEvent::Stop => {
            st.stopped = true;
            Next::End
        }
        WireEvent::Mark(name) => {
            if let Some(c) = st.call.as_ref().filter(|_| !name.is_empty()) {
                c.mark_reached(&name);
            }
            Next::Go
        }
        WireEvent::Error(detail) => {
            tracing::warn!(provider = %st.provider, callId = ?st.call_id, %detail, "carrier reported a media stream error");
            Next::Go
        }
        WireEvent::Media(payload) => {
            if let Some(c) = &st.call {
                c.push_media(&payload);
            }
            Next::Go
        }
        WireEvent::Other => Next::Go,
    }
}

async fn send_close(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    code: u16,
    reason: &str,
) {
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_owned().into(),
        })))
        .await;
}

/// The socket of a streamed call whose token named `call_sid`.
pub(crate) async fn serve(
    state: Arc<AppState>,
    socket: WebSocket,
    provider: String,
    call_sid: String,
) {
    let Some(wire) = Wire::for_provider(&provider) else {
        return;
    };
    tracing::info!(provider, "voice media stream opened");
    let (mut sink, mut frames) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Out>();
    let mut st = MediaSocket {
        state,
        provider,
        wire,
        call_sid,
        stream_id: None,
        call_id: None,
        call: None,
        assistant: None,
        stopped: false,
    };
    loop {
        tokio::select! {
            msg = frames.next() => match msg {
                Some(Ok(Message::Text(t))) => match handle_frame(&mut st, t.as_str(), &out_tx).await {
                    Next::Go => {}
                    Next::Close(code, reason) => {
                        send_close(&mut sink, code, reason).await;
                        break;
                    }
                    Next::End => break,
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
            Some(o) = out_rx.recv() => {
                if matches!(o, Out::Hangup) {
                    st.stopped = true;
                    if let Err(err) = st.end_carrier_call().await {
                        tracing::error!(%err, callId = ?st.call_id, "phone media call could not be hung up");
                    }
                    send_close(&mut sink, 1000, "end call").await;
                    break;
                }
                if let Some(f) = st.frame(&o)
                    && sink.send(Message::Text(f.to_string().into())).await.is_err()
                {
                    tracing::debug!(callId = ?st.call_id, "voice media socket send failed (closing)");
                    break;
                }
            }
        }
    }
    // `endMediaStream`.
    if let Some(c) = st.call.take() {
        c.close().await;
    }
    st.mark_ended().await;
    tracing::info!("voice media stream closed");
}

#[cfg(test)]
mod tests;
