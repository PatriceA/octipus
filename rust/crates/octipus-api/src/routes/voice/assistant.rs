//! The full assistant on a phone call (src/voice/telephony/assistant.ts):
//! a call the webhook let through (`metadata.assistant`, a listed number
//! with STIR/SHAKEN A) is answered by its owner's root agent on a chat
//! session made for the call. Each finished utterance is one spoken turn;
//! the agent's spoken `chat.delta`s for that session are the reply. A
//! permission or approval question is spoken and the caller's next
//! utterance answers it: a plain yes allows, anything else refuses.
//! Several questions are asked one after the other. When the call is over,
//! those still open are refused, and so is every later one of its turn.

use std::collections::VecDeque;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use regex::Regex;
use serde_json::Value;
use tokio::sync::mpsc;

use super::media::unspoken;
use super::reply::ReplyPiece;
use super::telephony::phrase;

/// `PHONE_CHANNEL`.
pub(crate) const PHONE_CHANNEL: &str = "phone";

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
    line: String,
    /// The caller was asked it: only then is what they say its answer.
    asked: bool,
}

/// The last turn sent, settled to its text (a failed one to nothing).
type Turn = Shared<BoxFuture<'static, Option<String>>>;

struct State {
    pending: String,
    turn: Turn,
    /// The open questions, oldest first: asked one after the other.
    open: VecDeque<OpenQuestion>,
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
        Arc::new(Self {
            call_id,
            user_id,
            session_id,
            language,
            deps,
            state: Mutex::new(State {
                pending: String::new(),
                turn: settled.shared(),
                open: VecDeque::new(),
                readers: Vec::new(),
                closed: false,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The caller finished an utterance.
    pub(crate) fn heard(&self, text: &str) {
        let mut s = self.lock();
        s.pending = if s.pending.is_empty() {
            text.to_owned()
        } else {
            format!("{} {text}", s.pending)
        };
    }

    /// `onEvent`: the user's gateway events, filtered to this call's session.
    pub(crate) fn on_event(&self, event: &TurnEvent) {
        let mut s = self.lock();
        if event.session_id.as_deref() != Some(&self.session_id)
            || event
                .user_id
                .as_deref()
                .is_some_and(|u| !u.is_empty() && u != self.user_id)
        {
            return;
        }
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
                OpenQuestion {
                    permission: true,
                    request_id,
                    line: phrase("askPermission", lang).replace("{tool}", &spaced),
                    asked: false,
                },
            );
        } else if event.kind == "agent.approval_required" && !request_id.is_empty() {
            let q = js_text(&p["question"])
                .or_else(|| js_text(&p["summary"]))
                .unwrap_or_default();
            let q = q.trim();
            let q = if q.is_empty() { "May I go ahead?" } else { q };
            self.opened(
                &mut s,
                OpenQuestion {
                    permission: false,
                    request_id,
                    line: phrase("askApproval", lang).replace("{question}", q),
                    asked: false,
                },
            );
        } else if matches!(
            event.kind.as_str(),
            "permission.resolved" | "approval.resolved"
        ) {
            // Answered somewhere else (the web app, the mobile app).
            s.open.retain(|o| o.request_id != request_id);
        }
        s.readers.retain(|r| r.send(event.clone()).is_ok());
    }

    /// A question of the call's turn: queued, or refused when nobody is on
    /// the line any more.
    fn opened(&self, s: &mut State, mut q: OpenQuestion) {
        if s.closed {
            let (deps, call_id) = (Arc::clone(&self.deps), self.call_id.clone());
            tokio::spawn(async move { answer(&*deps, &call_id, &q, false, "").await });
            return;
        }
        if s.open.iter().any(|o| o.request_id == q.request_id) {
            return;
        }
        // The reply that is being spoken asks it at once.
        q.asked = s.open.is_empty();
        s.open.push_back(q);
    }

    /// The line that asks the oldest open question.
    fn ask(&self) -> Option<String> {
        let mut s = self.lock();
        let q = s.open.front_mut()?;
        q.asked = true;
        Some(q.line.clone())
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
        let said = {
            let mut s = self.lock();
            let said = std::mem::take(&mut s.pending).trim().to_owned();
            if said.is_empty() || s.closed {
                return Ok(());
            }
            said
        };
        let (reader, mut events) = mpsc::unbounded_channel();
        self.lock().readers.push(reader);
        let (follow, fresh) = self.dispatch(&said).await;
        // The turn waits for every open question: ask the next one.
        if let Some(line) = self.ask() {
            let _ = tx.send(ReplyPiece::Delta(line));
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
                        if is_question(&event)
                            && let Some(line) = self.ask()
                        {
                            let _ = tx.send(ReplyPiece::Delta(line));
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
        } else if is_question(event)
            && let Some(line) = self.ask()
        {
            // The turn waits on the caller: ask, and give them the line.
            let gap = if streamed.is_empty() { "" } else { "\n\n" };
            let _ = tx.send(ReplyPiece::Delta(format!("{gap}{line}")));
            return false;
        }
        true
    }

    /// `dispatch(said)`: answer the open question, or send a turn.
    async fn dispatch(
        &self,
        said: &str,
    ) -> (BoxFuture<'static, Result<String, String>>, Option<Turn>) {
        let question = {
            let mut s = self.lock();
            // One the caller was not asked yet is not answered by this.
            let asked = s.open.front().is_some_and(|q| q.asked);
            asked.then(|| s.open.pop_front()).flatten()
        };
        if let Some(q) = question {
            let yes = spoken_answer(said);
            // Only a plain yes allows.
            answer(&*self.deps, &self.call_id, &q, yes == Some(true), said).await;
            if yes.is_some() {
                let turn = self.lock().turn.clone();
                return (Box::pin(turn.map(|t| Ok(t.unwrap_or_default()))), None);
            }
        }
        // The turn runs whether or not a reply still reads it (Node's promise does).
        let task = tokio::spawn(self.deps.send(said.to_owned()));
        let sent: BoxFuture<'static, Result<String, String>> =
            Box::pin(task.map(|r| r.unwrap_or_else(|e| Err(e.to_string()))));
        let sent = sent.shared();
        let settled: BoxFuture<'static, Option<String>> = Box::pin(sent.clone().map(Result::ok));
        let before = std::mem::replace(&mut self.lock().turn, settled.shared());
        (Box::pin(sent), Some(before))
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
            std::mem::take(&mut s.open)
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

async fn answer(deps: &dyn AssistantDeps, call_id: &str, q: &OpenQuestion, yes: bool, said: &str) {
    tracing::info!(callId = %call_id, kind = if q.permission { "permission" } else { "approval" }, allowed = yes, "Phone caller answered a question of the agent");
    let id = q.request_id.clone();
    let done = if q.permission {
        deps.answer_permission(id, yes).await
    } else {
        deps.answer_approval(id, yes, said.to_owned()).await
    };
    if let Err(err) = done {
        tracing::error!(%err, callId = %call_id, requestId = %q.request_id, "Could not answer the agent's question");
    }
}

static RUNS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[_-]+").ok());

#[cfg(test)]
mod tests {
    use super::spoken_answer;

    #[test]
    fn spoken_answers() {
        assert_eq!(spoken_answer("Yes, please!"), Some(true));
        assert_eq!(spoken_answer("  OK. "), Some(true));
        assert_eq!(spoken_answer("Nein danke"), Some(false));
        assert_eq!(spoken_answer("don't"), Some(false));
        assert_eq!(spoken_answer("yes but first check"), None);
    }
}
