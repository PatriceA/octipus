//! The full assistant on a phone call (src/voice/telephony/assistant.ts):
//! a call the webhook let through (`metadata.assistant`, a listed number
//! with STIR/SHAKEN A) is answered by its owner's root agent on a chat
//! session made for the call. Each finished utterance is one spoken turn;
//! the agent's spoken `chat.delta`s for that session are the reply. A
//! permission or approval question is spoken and the caller's next
//! utterance answers it: a plain yes allows, anything else refuses.
//!
//! What the caller says answers a question only when all that says what is
//! asked had been played before they began to speak, and the question is still
//! the open one ([`PhoneAssistant::answers`]); how to answer may still be
//! playing. Several questions are asked one after the other; one that was not
//! read out that far is asked again, and refused when the caller keeps
//! answering too early. One that yes or no cannot answer (a secret, a form) is
//! refused. The caller is told of both.
//! When the call is over, those still open are refused, and so is every
//! later one of its turn.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use regex::Regex;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::media::{sentences_of, unspoken};
use super::reply::ReplyPiece;
use super::speech_text::leaves_out;
use super::telephony::phrase;

/// `PHONE_CHANNEL`.
pub(crate) const PHONE_CHANNEL: &str = "phone";

/// Answers that came before the question was out, after which it is refused.
const EARLY_ANSWERS: u8 = 3;

/// A gateway event the assistant reads (`VoiceTurnEvent`).
#[derive(Clone, Debug)]
pub(crate) struct TurnEvent {
    pub(crate) kind: String,
    pub(crate) session_id: Option<String>,
    pub(crate) user_id: Option<String>,
    pub(crate) payload: Value,
}

/// `PhoneAssistantDeps`, without `subscribe`: events come in through
/// [`PhoneAssistant::on_event`].
pub(crate) trait AssistantDeps: Send + Sync {
    /// One spoken turn to the root agent; its final text.
    fn send(&self, text: String) -> BoxFuture<'static, Result<String, String>>;
    fn answer_permission(
        &self,
        request_id: String,
        allow: bool,
    ) -> BoxFuture<'static, Result<(), String>>;
    fn answer_approval(
        &self,
        request_id: String,
        approve: bool,
        said: String,
    ) -> BoxFuture<'static, Result<(), String>>;
}

/// `spokenAnswer(text)`: a spoken yes or no, the whole utterance.
pub(crate) fn spoken_answer(text: &str) -> Option<bool> {
    static PATTERNS: LazyLock<Option<(Regex, Regex, Regex, Regex)>> = LazyLock::new(|| {
        Some((
            Regex::new(r"[^\p{L}\p{N}' ]+").ok()?,
            Regex::new(r"\s+").ok()?,
            Regex::new(r"^(yes|yeah|yep|sure|ok|okay|allow|allow it|approve|approved|go ahead|do it|yes please|ja|ja bitte|klar|okay bitte)$").ok()?,
            Regex::new(r"^(no|nope|deny|don't|do not|no thanks|no thank you|stop|cancel|nein|nein danke)$").ok()?,
        ))
    });
    let (strip, space, yes, no) = PATTERNS.as_ref()?;
    let lower = text.to_lowercase();
    let stripped = strip.replace_all(&lower, " ");
    let said = space.replace_all(&stripped, " ");
    let said = said.trim();
    if yes.is_match(said) {
        Some(true)
    } else if no.is_match(said) {
        Some(false)
    } else {
        None
    }
}

#[derive(Clone)]
struct OpenQuestion {
    permission: bool,
    request_id: String,
    /// What is asked.
    what: String,
    /// How to answer it; read out after `what`.
    how: &'static str,
    /// When this reading of `what` was over for the caller; `None`: not yet.
    told: Option<Instant>,
    /// All of it was played to the end: the caller is next.
    finished: bool,
    /// It has been put into a reply.
    read: bool,
    /// How often the caller spoke before `what` was out.
    early: u8,
}

impl OpenQuestion {
    /// `template` (a [`phrase`]) with `value` for `slot`. The sentence that
    /// `slot` stands in ends what is asked; the rest tells how to answer.
    fn new(
        permission: bool,
        request_id: String,
        template: &'static str,
        slot: &str,
        value: &str,
    ) -> Self {
        let (before, after) = template.split_once(slot).unwrap_or((template, ""));
        let (end, how) = after.split_once(' ').unwrap_or((after, ""));
        Self {
            permission,
            request_id,
            what: format!("{before}{value}{end}"),
            how,
            told: None,
            finished: false,
            read: false,
            early: 0,
        }
    }
}

/// The longest approval that is read out; nobody can weigh more by ear.
const LONGEST: usize = 600;

/// All that an approval shows the person: its summary, then its question.
fn approval_text(p: &Value) -> String {
    let text = |key: &str| js_text(&p[key]).unwrap_or_default().trim().to_owned();
    let (summary, question) = (text("summary"), text("question"));
    if summary.is_empty() && question.is_empty() {
        "May I go ahead?".into()
    } else if question.is_empty() || summary.contains(&question) {
        summary
    } else if question.contains(&summary) {
        question
    } else {
        let end = if summary.ends_with(char::is_alphanumeric) {
            "."
        } else {
            ""
        };
        format!("{summary}{end}\n\n{question}")
    }
}

/// Whether a caller who hears `text` knows all of approval `p`, and a yes or
/// no answers it: nothing is left out, it is not too long to follow, and it
/// offers no other choice.
fn fits_yes_or_no(p: &Value, text: &str) -> bool {
    let choice = match p["options"].as_array() {
        None => false,
        Some(options) if options.is_empty() => false,
        Some(options) => {
            let said: Vec<_> = options
                .iter()
                .map(|o| spoken_answer(o.as_str().unwrap_or_default()))
                .collect();
            !matches!(said[..], [Some(a), Some(b)] if a != b)
        }
    };
    !choice
        && p["kind"] != "question"
        && text.chars().count() <= LONGEST
        && !leaves_out(text)
        && !sentences_of(text).is_empty()
}

/// What the caller said, and the question that was put to them before they
/// began to say it.
struct Heard {
    text: String,
    answers: Option<String>,
}

/// The last turn sent, settled to its text (a failed one to nothing).
type Turn = Shared<BoxFuture<'static, Option<String>>>;

struct State {
    pending: Vec<Heard>,
    turn: Turn,
    /// The open questions, oldest first: asked one after the other.
    open: VecDeque<OpenQuestion>,
    /// Refusals that could not be saved: tried again with the next answer
    /// and when the call ends.
    unsaved: Vec<OpenQuestion>,
    /// What the caller is still to be told besides the questions.
    notices: Vec<&'static str>,
    readers: Vec<mpsc::UnboundedSender<TurnEvent>>,
    closed: bool,
}

/// `PhoneAssistant`: one call's conversation with the owner's root agent.
pub(crate) struct PhoneAssistant {
    call_id: String,
    user_id: String,
    session_id: String,
    language: Option<String>,
    deps: Arc<dyn AssistantDeps>,
    state: Mutex<State>,
    me: Weak<Self>,
    /// Called when there is something to say and no reply may be reading.
    wake: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// JavaScript truthiness of a payload field, as `String(value)`.
fn js_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) if n.as_f64() != Some(0.0) => Some(n.to_string()),
        Value::Bool(true) => Some("true".into()),
        _ => None,
    }
}

impl PhoneAssistant {
    pub(crate) fn new(
        call_id: String,
        user_id: String,
        session_id: String,
        language: Option<String>,
        deps: Arc<dyn AssistantDeps>,
    ) -> Arc<Self> {
        let settled: BoxFuture<'static, Option<String>> = Box::pin(async { None });
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            wake: OnceLock::new(),
            call_id,
            user_id,
            session_id,
            language,
            deps,
            state: Mutex::new(State {
                pending: Vec::new(),
                turn: settled.shared(),
                open: VecDeque::new(),
                unsaved: Vec::new(),
                notices: Vec::new(),
                readers: Vec::new(),
                closed: false,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn on_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake.set(Box::new(wake));
    }

    /// The caller began to speak at `began`: the question that this answers,
    /// if they had been told what it asks by then.
    pub(crate) fn answers(&self, began: Instant) -> Option<String> {
        let s = self.lock();
        let q = s.open.front()?;
        let told = q.told.is_some_and(|at| at <= began);
        told.then(|| q.request_id.clone())
    }

    /// The caller finished an utterance; `answers` as [`Self::answers`] said
    /// when it began.
    pub(crate) fn heard(&self, text: &str, answers: Option<String>) {
        self.lock().pending.push(Heard {
            text: text.to_owned(),
            answers,
        });
    }

    /// The caller has heard at `at` all that question `id` asks.
    pub(crate) fn told(&self, id: &str, at: Instant) {
        if let Some(q) = self.lock().open.front_mut()
            && q.request_id == id
        {
            q.told = Some(at);
        }
    }

    /// The line of question `id` was played to its end.
    pub(crate) fn finished(&self, id: &str) {
        if let Some(q) = self.lock().open.front_mut()
            && q.request_id == id
        {
            q.finished = q.told.is_some();
        }
    }

    /// The reply was cut off: a line that was not played to its end is read
    /// out again, and what is said before that is not its answer. Take what
    /// cut it off ([`Self::answers`]) first.
    pub(crate) fn cut_off(&self) {
        if let Some(q) = self.lock().open.front_mut()
            && !q.finished
        {
            q.told = None;
        }
    }

    /// Whether the caller is still to be told or asked something.
    pub(crate) fn owes(&self) -> bool {
        Self::due(&self.lock())
    }

    fn due(s: &State) -> bool {
        !s.closed && (!s.notices.is_empty() || s.open.front().is_some_and(|q| !q.finished))
    }

    /// `onEvent`: the user's gateway events, filtered to this call's session.
    pub(crate) fn on_event(&self, event: &TurnEvent) {
        if event.session_id.as_deref() != Some(&self.session_id)
            || event
                .user_id
                .as_deref()
                .is_some_and(|u| !u.is_empty() && u != self.user_id)
        {
            return;
        }
        let mut s = self.lock();
        let p = &event.payload;
        let request_id = p["requestId"].as_str().unwrap_or_default().to_owned();
        let lang = self.language.as_deref();
        if event.kind == "permission.request" && !request_id.is_empty() {
            let raw = js_text(&p["toolName"])
                .or_else(|| js_text(&p["action"]))
                .unwrap_or_else(|| "a tool".into());
            let spaced = RUNS
                .as_ref()
                .map_or_else(|| raw.clone(), |r| r.replace_all(&raw, " ").into_owned());
            self.opened(
                &mut s,
                OpenQuestion::new(
                    true,
                    request_id,
                    phrase("askPermission", lang),
                    "{tool}",
                    &spaced,
                ),
                // Its questions need more than yes or no.
                p["toolId"] != octipus_agent::swarm::CLI_QUESTION_TOOL,
            );
        } else if event.kind == "agent.approval_required" && !request_id.is_empty() {
            let q = approval_text(p);
            let by_voice = p["secret"].is_null() && fits_yes_or_no(p, &q);
            self.opened(
                &mut s,
                OpenQuestion::new(
                    false,
                    request_id,
                    phrase("askApproval", lang),
                    "{question}",
                    &q,
                ),
                by_voice,
            );
        } else if matches!(
            event.kind.as_str(),
            "permission.resolved" | "approval.resolved"
        ) {
            // Answered somewhere else (the web app, the mobile app).
            s.open.retain(|o| o.request_id != request_id);
        }
        s.readers.retain(|r| r.send(event.clone()).is_ok());
        let due = Self::due(&s);
        drop(s);
        if due && let Some(wake) = self.wake.get() {
            wake();
        }
    }

    /// A question of the call's turn: queued, or refused when nobody is on
    /// the line any more or the caller could not answer it by voice.
    fn opened(&self, s: &mut State, q: OpenQuestion, by_voice: bool) {
        if s.open.iter().any(|o| o.request_id == q.request_id) {
            return;
        }
        if by_voice && !s.closed {
            s.open.push_back(q);
            return;
        }
        if !by_voice {
            s.notices
                .push(phrase("notByVoice", self.language.as_deref()));
        }
        if let Some(me) = self.me.upgrade() {
            tokio::spawn(async move { me.refuse(q).await });
        }
    }

    /// Refuse `q`. One that cannot be saved is kept for another try.
    async fn refuse(&self, q: OpenQuestion) {
        if !answer(&*self.deps, &self.call_id, &q, false, "").await {
            let mut s = self.lock();
            if !s.closed {
                s.unsaved.push(q);
            }
        }
    }

    /// Say what the caller is still to be told, then ask the oldest open
    /// question; true: the reply ends here, the turn waits on the caller.
    fn ask(&self, tx: &mpsc::UnboundedSender<ReplyPiece>, gap: &str) -> bool {
        let mut s = self.lock();
        let mut gap = gap;
        for notice in std::mem::take(&mut s.notices) {
            let _ = tx.send(ReplyPiece::Delta(format!("{gap}{notice}\n\n")));
            gap = "";
        }
        let Some(q) = s.open.front_mut().filter(|q| !q.finished) else {
            return false;
        };
        // Only this reading counts from here on.
        q.told = None;
        q.read = true;
        if !gap.is_empty() {
            let _ = tx.send(ReplyPiece::Delta(gap.to_owned()));
        }
        let _ = tx.send(ReplyPiece::Question {
            id: q.request_id.clone(),
            what: q.what.clone(),
            how: q.how,
        });
        true
    }

    /// The last turn sent has ended; no question of it can follow.
    pub(crate) fn ended(&self) -> impl Future<Output = ()> + use<> {
        let turn = self.lock().turn.clone();
        async move {
            turn.await;
        }
    }

    /// The reply to what the caller said since the last reply, as it is
    /// written. Dropping the receiver stops the reading, not the turn.
    pub(crate) fn reply(self: &Arc<Self>) -> mpsc::UnboundedReceiver<ReplyPiece> {
        let (tx, rx) = mpsc::unbounded_channel();
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let piece = match me.deltas(&tx).await {
                Ok(()) => ReplyPiece::Done { end_call: false },
                Err(e) => ReplyPiece::Failed(e),
            };
            let _ = tx.send(piece);
        });
        rx
    }

    async fn deltas(&self, tx: &mpsc::UnboundedSender<ReplyPiece>) -> Result<(), String> {
        let (reader, mut events) = mpsc::unbounded_channel();
        let said = {
            let mut s = self.lock();
            if s.closed {
                return Ok(());
            }
            s.readers.push(reader);
            let mut said = std::mem::take(&mut s.pending);
            said.retain(|h| !h.text.trim().is_empty());
            said
        };
        let (follow, fresh) = if said.is_empty() {
            // Nothing new was said (a noise cut the reply off, or a question
            // came up while nobody read): go on with the running turn.
            let turn = self.lock().turn.clone();
            if self.ask(tx, "") || turn.clone().now_or_never().is_some() {
                return Ok(());
            }
            (follow(turn), None)
        } else {
            match self.dispatch(&said).await {
                Some(next) => next,
                None => return Ok(()),
            }
        };
        // The turn waits for every open question: ask the next one.
        if self.ask(tx, "") {
            return Ok(());
        }
        if let Some(fresh) = fresh {
            // A fresh turn waits behind the one before it: what that one
            // still says is not this reply, but what it asks holds up both.
            tokio::pin!(fresh);
            loop {
                tokio::select! {
                    biased;
                    () = tx.closed() => return Ok(()),
                    Some(event) = events.recv() => {
                        if is_question(&event) && self.ask(tx, "") {
                            return Ok(());
                        }
                    }
                    _ = &mut fresh => break,
                }
            }
        }
        let mut follow = follow;
        let mut result: Option<Result<String, String>> = None;
        let mut agent: Option<String> = None;
        let mut iteration = f64::NAN;
        let mut streamed = String::new();
        let mut open_events = true;
        loop {
            while let Ok(event) = events.try_recv() {
                if !self.read(&event, tx, &mut agent, &mut iteration, &mut streamed) {
                    return Ok(());
                }
            }
            if result.is_some() {
                break;
            }
            tokio::select! {
                biased;
                () = tx.closed() => return Ok(()),
                r = &mut follow => result = Some(r),
                e = events.recv(), if open_events => match e {
                    Some(event) => {
                        if !self.read(&event, tx, &mut agent, &mut iteration, &mut streamed) {
                            return Ok(());
                        }
                    }
                    None => open_events = false,
                },
            }
        }
        let final_text = result.unwrap_or(Ok(String::new()))?;
        let rest = unspoken(&final_text, &streamed);
        if !rest.is_empty() {
            let gap = if streamed.is_empty() { "" } else { "\n\n" };
            let _ = tx.send(ReplyPiece::Delta(format!("{gap}{}", rest.join(" "))));
        }
        Ok(())
    }

    /// One event of the followed turn; false: the reply ends here (a question).
    fn read(
        &self,
        event: &TurnEvent,
        tx: &mpsc::UnboundedSender<ReplyPiece>,
        agent: &mut Option<String>,
        iteration: &mut f64,
        streamed: &mut String,
    ) -> bool {
        let p = &event.payload;
        if event.kind == "chat.delta"
            && let Some(delta) = p["delta"].as_str()
            && p["spoken"] == Value::Bool(true)
        {
            if let Some(id) = p["agentId"].as_str()
                && agent.get_or_insert_with(|| id.to_owned()) != id
            {
                return true;
            }
            let at = p["iteration"].as_f64().unwrap_or(0.0);
            if at.to_bits() != iteration.to_bits() {
                // A new model call: what the last one said is complete.
                if !streamed.is_empty() {
                    let _ = tx.send(ReplyPiece::Delta("\n\n".into()));
                }
                *iteration = at;
            }
            streamed.push_str(delta);
            let _ = tx.send(ReplyPiece::Delta(delta.to_owned()));
        } else if is_question(event) {
            // The turn waits on the caller: ask, and give them the line.
            let gap = if streamed.is_empty() { "" } else { "\n\n" };
            return !self.ask(tx, gap);
        }
        true
    }

    /// `dispatch(said)`: answer the open question, or send a turn. `None`
    /// when the call is over.
    async fn dispatch(&self, said: &[Heard]) -> Option<(Followed, Option<Turn>)> {
        let texts: Vec<&str> = said.iter().map(|h| h.text.trim()).collect();
        let text = texts.join(" ");
        let plain = spoken_answer(&text);
        // `again`: nothing was said but a yes or no to no question.
        let (question, refused, again) = {
            let mut s = self.lock();
            if s.closed {
                return None;
            }
            // What the caller began with, and went on with before it was
            // understood: the first of it may have cut the question's line off.
            let to = said.first().and_then(|h| h.answers.as_ref());
            let to = to.filter(|_| {
                said.iter()
                    .all(|h| h.answers.is_none() || h.answers.as_ref() == to)
            });
            let all_plain = texts.iter().all(|t| spoken_answer(t).is_some());
            let mut refused = std::mem::take(&mut s.unsaved);
            let (question, again) = match s.open.front_mut() {
                // Only what was said to this very question answers it.
                Some(q) if to == Some(&q.request_id) => (s.open.pop_front(), false),
                Some(q) => {
                    // Said before the caller knew what is asked: ask it (again).
                    q.finished = false;
                    q.told = None;
                    q.early += u8::from(q.read);
                    if q.early >= EARLY_ANSWERS {
                        refused.extend(s.open.pop_front());
                        s.notices
                            .push(phrase("answeredTooEarly", self.language.as_deref()));
                    }
                    (None, all_plain)
                }
                // To a question that was answered elsewhere meanwhile.
                None => (None, to.is_some() && all_plain),
            };
            (question, refused, again)
        };
        for q in refused {
            self.refuse(q).await;
        }
        let answered = question.is_some();
        if let Some(q) = question {
            // Only a plain yes allows.
            let yes = plain == Some(true);
            if !answer(&*self.deps, &self.call_id, &q, yes, &text).await {
                self.lock()
                    .notices
                    .push(phrase("answerNotSaved", self.language.as_deref()));
                self.refuse(q).await;
            }
        }
        // The call may have ended meanwhile: nothing new starts then.
        let mut s = self.lock();
        if s.closed {
            return None;
        }
        if again || (answered && plain.is_some()) {
            return Some((follow(s.turn.clone()), None));
        }
        // The turn runs whether or not a reply still reads it (Node's promise does).
        let task = tokio::spawn(self.deps.send(text));
        let sent: Followed = Box::pin(task.map(|r| r.unwrap_or_else(|e| Err(e.to_string()))));
        let sent = sent.shared();
        let settled: BoxFuture<'static, Option<String>> = Box::pin(sent.clone().map(Result::ok));
        let before = std::mem::replace(&mut s.turn, settled.shared());
        Some((Box::pin(sent), Some(before)))
    }

    /// The call is over: the open questions are refused, and every one that
    /// [`Self::on_event`] still hears of.
    pub(crate) async fn close(&self) {
        let questions = {
            let mut s = self.lock();
            if s.closed {
                return;
            }
            s.closed = true;
            s.readers.clear();
            let mut questions = std::mem::take(&mut s.unsaved);
            questions.extend(std::mem::take(&mut s.open));
            questions
        };
        for q in questions {
            answer(&*self.deps, &self.call_id, &q, false, "").await;
        }
    }
}

fn is_question(event: &TurnEvent) -> bool {
    matches!(
        event.kind.as_str(),
        "permission.request" | "agent.approval_required"
    )
}

/// The text a reply follows to its end.
type Followed = BoxFuture<'static, Result<String, String>>;

fn follow(turn: Turn) -> Followed {
    Box::pin(turn.map(|t| Ok(t.unwrap_or_default())))
}

/// Whether the answer was saved, or the question is over.
async fn answer(
    deps: &dyn AssistantDeps,
    call_id: &str,
    q: &OpenQuestion,
    yes: bool,
    said: &str,
) -> bool {
    tracing::info!(callId = %call_id, kind = if q.permission { "permission" } else { "approval" }, allowed = yes, "Phone caller answered a question of the agent");
    let id = q.request_id.clone();
    let done = if q.permission {
        deps.answer_permission(id, yes).await
    } else {
        deps.answer_approval(id, yes, said.to_owned()).await
    };
    if let Err(err) = &done {
        tracing::error!(%err, callId = %call_id, requestId = %q.request_id, "Could not answer the agent's question");
    }
    done.is_ok()
}

static RUNS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[_-]+").ok());

#[cfg(test)]
mod tests {
    use super::{OpenQuestion, phrase, spoken_answer};

    /// What is asked and how to answer it are two parts, in every language.
    #[test]
    fn a_question_is_what_and_how() {
        for (lang, how) in [
            ("en", ["Say yes to allow it, or no.", "Say yes or no."]),
            (
                "de",
                [
                    "Sagen Sie ja, um es zu erlauben, oder nein.",
                    "Sagen Sie ja oder nein.",
                ],
            ),
        ] {
            let q = OpenQuestion::new(
                true,
                "p1".into(),
                phrase("askPermission", Some(lang)),
                "{tool}",
                "shell run",
            );
            assert!(q.what.ends_with(" shell run."), "{}", q.what);
            assert_eq!(q.how, how[0]);
            let asked = "It costs 5. Go on? Really?";
            let template = phrase("askApproval", Some(lang));
            let q = OpenQuestion::new(false, "a1".into(), template, "{question}", asked);
            assert_eq!((q.what.as_str(), q.how), (asked, how[1]));
        }
        let q = OpenQuestion::new(false, "a1".into(), "{question}", "{question}", "Go on?");
        assert_eq!((q.what.as_str(), q.how), ("Go on?", ""));
    }

    #[test]
    fn spoken_answers() {
        assert_eq!(spoken_answer("Yes, please!"), Some(true));
        assert_eq!(spoken_answer("  OK. "), Some(true));
        assert_eq!(spoken_answer("Nein danke"), Some(false));
        assert_eq!(spoken_answer("don't"), Some(false));
        assert_eq!(spoken_answer("yes but first check"), None);
    }
}
