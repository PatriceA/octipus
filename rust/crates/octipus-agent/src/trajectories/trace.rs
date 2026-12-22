//! Full traces: every request one agent run sent and every reply it got,
//! captured in memory while it runs and handed over once when it ends.
//!
//! The capture keeps the message list of the last request and stores only
//! what the next one adds. When earlier messages changed (compaction, output
//! truncation, a dropped turn) the whole list is stored again, found by
//! comparing the lists, so no place that edits the history has to report it.
//! Replaying the requests of [`FinishedTrace::to_jsonl`] gives the list the
//! loop sent, without what the format has no field for: attached media and
//! the opaque provider payload.
//!
//! Who is traced, the masking and the file are the [`TraceScope`]'s.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use octipus_models::{ClassifiedError, Completion, Message, Request, ToolCall, ToolSpec, Usage};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::{Outcome, iso};

/// The root turn a trace decision is made for.
#[derive(Debug, Clone)]
pub struct TraceTurn {
    pub root_session_id: String,
    pub user_id: String,
    pub workspace_id: String,
    pub channel: Option<String>,
    /// The install's workspace root (`workspace.rootPath`, absolute).
    pub workspace_root: PathBuf,
}

/// Decides whether a root turn is traced; `None`: it is not.
pub type TraceHost =
    Arc<dyn Fn(TraceTurn) -> BoxFuture<'static, Option<Arc<dyn TraceScope>>> + Send + Sync>;

/// One traced root turn: its rules, shared by the turn's child agents.
pub trait TraceScope: Send + Sync {
    /// The most bytes one run may take: about the size of its file, and more
    /// than it holds in memory.
    fn limit(&self) -> usize;
    /// Mask and write a finished run. The file's path relative to the
    /// workspace root; `None` when nothing was written (logged).
    fn store(&self, trace: FinishedTrace) -> BoxFuture<'static, Option<String>>;
    /// The turn left nothing to record: remove what its runs stored and store
    /// no more of them. Does not wait for the files.
    fn discard(&self);
}

/// The agent a run belongs to and the model row it runs on.
#[derive(Debug, Clone)]
pub struct RunInfo {
    pub agent_id: String,
    /// `None` for the root agent.
    pub parent_agent_id: Option<String>,
    pub role: String,
    pub model_name: String,
    pub model_id: String,
    pub provider: String,
}

/// What a trace keeps of a [`Message`].
#[derive(Debug, PartialEq)]
struct Entry {
    role: &'static str,
    content: String,
    tool_calls: Vec<ToolCall>,
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    reasoning: Option<String>,
}

impl Entry {
    fn new(m: &Message) -> Self {
        Self {
            role: m.role.as_str(),
            content: m.content.clone(),
            tool_calls: m.tool_calls.clone(),
            tool_call_id: m.tool_call_id.clone(),
            tool_name: m.name.clone(),
            reasoning: m.reasoning_content.clone(),
        }
    }

    fn is(&self, m: &Message) -> bool {
        self.role == m.role.as_str()
            && self.content == m.content
            && self.tool_calls == m.tool_calls
            && self.tool_call_id == m.tool_call_id
            && self.tool_name == m.name
            && self.reasoning == m.reasoning_content
    }

    fn size(&self) -> usize {
        PER_LINE
            + written(&self.content)
            + self.reasoning.as_deref().map_or(0, written)
            + calls_size(&self.tool_calls)
    }
}

/// Bytes counted for the keys and ids of one stored entry.
const PER_LINE: usize = 128;

/// The bytes of `s` in the file, its JSON escapes included. Masking may still
/// change them.
fn written(s: &str) -> usize {
    s.bytes()
        .map(|b| match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

fn calls_size(calls: &[ToolCall]) -> usize {
    calls
        .iter()
        .map(|c| PER_LINE + c.name.len() + c.arguments.to_string().len())
        .sum()
}

#[derive(Debug)]
enum Event {
    Tools(Vec<ToolSpec>),
    Request {
        step: usize,
        reset: bool,
        messages: Vec<Arc<Entry>>,
    },
    Response {
        step: usize,
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<ToolCall>,
        finish_reason: String,
        usage: Usage,
        latency_ms: u64,
    },
    Error {
        step: usize,
        message: String,
    },
}

/// The run so far.
#[derive(Debug, Default)]
struct Buffer {
    events: Vec<Event>,
    /// The messages of the last request.
    sent: Vec<Arc<Entry>>,
    step: usize,
    bytes: usize,
    too_large: bool,
}

/// Records a run's requests and replies; shared by the agent loop and its
/// [`TraceRun`].
#[derive(Debug)]
pub struct Capture {
    limit: usize,
    buffer: Mutex<Buffer>,
}

impl Capture {
    /// Run `record` on the buffer unless the run is already over the limit;
    /// over it now, the capture lets go of everything it held.
    fn with(&self, record: impl FnOnce(&mut Buffer)) {
        let mut b = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        if b.too_large {
            return;
        }
        record(&mut b);
        if b.bytes > self.limit {
            *b = Buffer {
                too_large: true,
                ..Buffer::default()
            };
        }
    }

    /// A request about to be sent.
    pub fn request(&self, r: &Request) {
        self.with(|b| b.request(r));
    }

    /// How the last request was answered.
    pub fn answer(&self, out: &Result<Completion, ClassifiedError>, latency_ms: u64) {
        self.with(|b| b.answer(out, latency_ms));
    }
}

impl Buffer {
    fn request(&mut self, r: &Request) {
        let last_tools = self.events.iter().rev().find_map(|e| match e {
            Event::Tools(t) => Some(t),
            _ => None,
        });
        if last_tools != Some(&r.tools) {
            self.bytes += r
                .tools
                .iter()
                .map(|t| {
                    PER_LINE
                        + t.name.len()
                        + written(&t.description)
                        + t.parameters.to_string().len()
                })
                .sum::<usize>();
            self.events.push(Event::Tools(r.tools.clone()));
        }
        // Entries both lists start and end with are shared, not copied.
        let head = self
            .sent
            .iter()
            .zip(&r.messages)
            .take_while(|(a, b)| a.is(b))
            .count();
        let reset = self.step == 0 || head < self.sent.len();
        let tail = self.sent[head..]
            .iter()
            .rev()
            .zip(r.messages[head..].iter().rev())
            .take_while(|(a, b)| a.is(b))
            .count();
        let fresh = &r.messages[head..r.messages.len() - tail];
        let mut now: Vec<Arc<Entry>> = self.sent[..head].to_vec();
        now.extend(fresh.iter().map(|m| Arc::new(Entry::new(m))));
        now.extend_from_slice(&self.sent[self.sent.len() - tail..]);
        self.step += 1;
        let messages = now[if reset { 0 } else { head }..].to_vec();
        // A list stored again shares its entries here but not in the file.
        self.bytes += messages.iter().map(|m| m.size()).sum::<usize>();
        self.events.push(Event::Request {
            step: self.step,
            reset,
            messages,
        });
        self.sent = now;
    }

    fn answer(&mut self, out: &Result<Completion, ClassifiedError>, latency_ms: u64) {
        let step = self.step;
        let event = match out {
            Ok(c) => {
                self.bytes += PER_LINE
                    + written(&c.content)
                    + c.reasoning_content.as_deref().map_or(0, written)
                    + calls_size(&c.tool_calls);
                Event::Response {
                    step,
                    content: c.content.clone(),
                    reasoning: c.reasoning_content.clone(),
                    tool_calls: c.tool_calls.clone(),
                    finish_reason: c.finish_reason.clone(),
                    usage: c.usage.clone(),
                    latency_ms,
                }
            }
            Err(e) => {
                self.bytes += PER_LINE + written(&e.message);
                Event::Error {
                    step,
                    message: e.message.clone(),
                }
            }
        };
        self.events.push(event);
    }
}

/// The trace of one running agent. It is stored exactly once: by
/// [`TraceRun::store`], or in the background when dropped, with the settled
/// outcome or, when nothing settled it (the run's future was dropped), as
/// `cancelled`.
pub struct TraceRun {
    scope: Arc<dyn TraceScope>,
    /// Taken when the run is stored or discarded.
    run: Option<RunInfo>,
    started_at: DateTime<Utc>,
    capture: Arc<Capture>,
    outcome: Outcome,
    final_response: String,
}

impl std::fmt::Debug for TraceRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TraceRun")
            .field("run", &self.run)
            .finish_non_exhaustive()
    }
}

impl TraceRun {
    #[must_use]
    pub fn new(scope: Arc<dyn TraceScope>, run: RunInfo) -> Self {
        let capture = Arc::new(Capture {
            limit: scope.limit(),
            buffer: Mutex::default(),
        });
        Self {
            scope,
            run: Some(run),
            started_at: Utc::now(),
            capture,
            outcome: Outcome::Cancelled,
            final_response: String::new(),
        }
    }

    /// What the agent loop records into.
    #[must_use]
    pub fn capture(&self) -> Arc<Capture> {
        Arc::clone(&self.capture)
    }

    /// How the run ended; it is still stored later.
    pub fn settle(&mut self, outcome: Outcome, final_response: impl Into<String>) {
        self.outcome = outcome;
        self.final_response = final_response.into();
    }

    /// Write nothing.
    pub fn discard(mut self) {
        self.run = None;
    }

    /// Store the run; its file's path relative to the workspace root.
    pub async fn store(mut self) -> Option<String> {
        self.finish()?.await
    }

    /// `None` when the run was stored or discarded, or called no model.
    fn finish(&mut self) -> Option<BoxFuture<'static, Option<String>>> {
        let run = self.run.take()?;
        let buffer = std::mem::take(
            &mut *self
                .capture
                .buffer
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        if buffer.events.is_empty() && !buffer.too_large {
            return None;
        }
        Some(self.scope.store(FinishedTrace {
            run,
            started_at: self.started_at,
            ended_at: Utc::now(),
            outcome: self.outcome,
            final_response: std::mem::take(&mut self.final_response),
            too_large: buffer.too_large,
            events: buffer.events,
        }))
    }
}

impl Drop for TraceRun {
    fn drop(&mut self) {
        if let Ok(rt) = tokio::runtime::Handle::try_current()
            && let Some(store) = self.finish()
        {
            rt.spawn(store);
        }
    }
}

/// A finished run, unmasked. Never write or log it other than through
/// [`FinishedTrace::to_jsonl`].
pub struct FinishedTrace {
    pub run: RunInfo,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub outcome: Outcome,
    pub final_response: String,
    /// The run outgrew [`TraceScope::limit`]: its steps are gone, so there is
    /// nothing to write.
    pub too_large: bool,
    events: Vec<Event>,
}

impl std::fmt::Debug for FinishedTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FinishedTrace")
            .field("run", &self.run)
            .field("outcome", &self.outcome)
            .field("events", &self.events.len())
            .finish_non_exhaustive()
    }
}

/// Masks the strings of a trace, one value at a time: never serialised JSON,
/// where escaping could split a secret or the mask break the syntax.
struct Masked<'a> {
    mask: &'a dyn Fn(&str) -> String,
    /// Call ids the mask would change (an id can look like a phone number):
    /// renamed, so a call and its result still match.
    ids: HashMap<String, String>,
}

impl Masked<'_> {
    fn text(&self, s: &str) -> Value {
        Value::String((self.mask)(s))
    }

    /// `numbers`: mask whole numbers too, as a string. A secret or a phone
    /// number may be sent as one; the bounds of a tool's schema are none.
    fn value(&self, v: &Value, numbers: bool) -> Value {
        match v {
            Value::String(s) => self.text(s),
            Value::Array(a) => a.iter().map(|v| self.value(v, numbers)).collect(),
            Value::Object(o) => o
                .iter()
                .map(|(k, v)| ((self.mask)(k), self.value(v, numbers)))
                .collect::<Map<_, _>>()
                .into(),
            Value::Number(n) if numbers && !n.is_f64() => {
                let plain = n.to_string();
                let masked = (self.mask)(&plain);
                if masked == plain {
                    v.clone()
                } else {
                    Value::String(masked)
                }
            }
            _ => v.clone(),
        }
    }

    fn id(&mut self, id: &str) -> Value {
        if (self.mask)(id) == id {
            return json!(id);
        }
        let next = self.ids.len() + 1;
        json!(
            self.ids
                .entry(id.to_owned())
                .or_insert_with(|| format!("masked_call_{next}"))
        )
    }

    fn calls(&mut self, calls: &[ToolCall]) -> Vec<Value> {
        calls
            .iter()
            .map(|c| {
                // The format has objects only; anything else a model sent is
                // kept under a name no tool uses.
                let arguments = match self.value(&c.arguments, true) {
                    Value::Object(o) => Value::Object(o),
                    Value::Null => json!({}),
                    other => json!({"_arguments": other}),
                };
                json!({"id": self.id(&c.id), "name": self.text(&c.name), "arguments": arguments})
            })
            .collect()
    }

    fn message(&mut self, m: &Entry) -> Value {
        let mut out = json!({"role": m.role, "content": self.text(&m.content)});
        if !m.tool_calls.is_empty() {
            out["toolCalls"] = self.calls(&m.tool_calls).into();
        }
        if let Some(id) = &m.tool_call_id {
            out["toolCallId"] = self.id(id);
        }
        if let Some(name) = &m.tool_name {
            out["toolName"] = self.text(name);
        }
        if let Some(r) = &m.reasoning {
            out["reasoning"] = self.text(r);
        }
        out
    }
}

impl FinishedTrace {
    /// The trace file (docs/OBSERVABILITY.md "Full traces"): the header, the
    /// captured events and the footer, one JSON object per line. `version` is
    /// Octipus's, `adapter` the model row's `metadata.adapter`. Every string
    /// that came from a user, a model or a tool goes through `mask`.
    #[must_use]
    pub fn to_jsonl(
        &self,
        turn: &TraceTurn,
        version: &str,
        adapter: Option<&Value>,
        verification: Option<&Value>,
        mask: &dyn Fn(&str) -> String,
    ) -> Vec<u8> {
        let mut m = Masked {
            mask,
            ids: HashMap::new(),
        };
        let mut out = Vec::new();
        let mut line = |v: &Value| {
            out.extend_from_slice(v.to_string().as_bytes());
            out.push(b'\n');
        };
        line(&json!({
            "type": "header", "traceVersion": 1,
            "rootSessionId": turn.root_session_id,
            "agentId": self.run.agent_id, "parentAgentId": self.run.parent_agent_id,
            "userId": turn.user_id, "workspaceId": turn.workspace_id, "channel": turn.channel,
            "role": self.run.role, "startedAt": iso(self.started_at), "octipusVersion": version,
            "model": {
                "name": self.run.model_name, "modelId": self.run.model_id,
                "provider": self.run.provider,
                "adapter": adapter.filter(|a| a.is_object())
                    .map(|a| json!({"id": a.get("id"), "weight": a.get("weight")})),
            },
        }));
        let mut hash = String::new();
        for event in &self.events {
            match event {
                Event::Tools(tools) => {
                    let tools: Value = tools
                        .iter()
                        .map(|t| {
                            json!({
                                "name": m.text(&t.name),
                                "description": m.text(&t.description),
                                "parameters": m.value(&t.parameters, false),
                            })
                        })
                        .collect();
                    hash = format!("{:x}", Sha256::digest(tools.to_string()));
                    line(&json!({"type": "tools", "hash": hash, "tools": tools}));
                }
                Event::Request {
                    step,
                    reset,
                    messages,
                } => {
                    let messages: Vec<Value> = messages.iter().map(|e| m.message(e)).collect();
                    line(&json!({
                        "type": "request", "step": step, "toolsHash": hash, "reset": reset,
                        "messages": messages,
                    }));
                }
                Event::Response {
                    step,
                    content,
                    reasoning,
                    tool_calls,
                    finish_reason,
                    usage,
                    latency_ms,
                } => {
                    let mut v =
                        json!({"type": "response", "step": step, "content": m.text(content)});
                    if let Some(r) = reasoning {
                        v["reasoning"] = m.text(r);
                    }
                    v["toolCalls"] = m.calls(tool_calls).into();
                    v["finishReason"] = m.text(finish_reason);
                    v["usage"] = json!({
                        "inputTokens": usage.input_tokens, "outputTokens": usage.output_tokens,
                    });
                    v["latencyMs"] = json!(latency_ms);
                    line(&v);
                }
                Event::Error { step, message } => {
                    line(&json!({"type": "error", "step": step, "message": m.text(message)}));
                }
            }
        }
        let mut footer = json!({
            "type": "footer", "endedAt": iso(self.ended_at), "outcome": self.outcome.as_str(),
            "finalResponse": m.text(&self.final_response),
        });
        if let Some(v) = verification {
            footer["verification"] = v.clone();
        }
        line(&footer);
        out
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_string_counts_as_it_is_written() {
        for s in [
            "plain",
            "a \"b\" \\ \n\r\t \u{8}\u{c}",
            "\u{0}\u{1f}\u{7f}",
            "é/🐙",
        ] {
            let json = serde_json::to_string(s).unwrap();
            assert_eq!(super::written(s), json.len() - 2, "{json}");
        }
    }
}
