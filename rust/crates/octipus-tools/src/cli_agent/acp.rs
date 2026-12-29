//! An agent run over the Agent Client Protocol (JSON-RPC lines on stdio),
//! protocol version 1.
//!
//! [`AcpClient`] is the client side of one run: it signs in, opens the
//! session, sends the prompt, takes messages while the turn runs, answers
//! permission questions, and turns the agent's updates into the events of
//! Antigravity's stream-json output. Everything behind it (parser, usage,
//! budgets, isolation check) reads one format for both transports.
//!
//! What differs between agents is declared in [`Flavor`], never guessed from
//! a name: Antigravity and Copilot. Antigravity's token report per model step
//! (`_meta.antigravity`) is read here directly; Copilot reports per turn only.

use std::collections::HashMap;
use std::time::Duration;

use octipus_models::js::stringify;
use serde_json::{Map, Value, json};

use super::codex_app::{STEER_READ, Step};

const INITIALIZE: u64 = 1;
const AUTHENTICATE: u64 = 2;
const SESSION: u64 = 3;

/// After this long the tool server answers "still running" and lets the agent
/// ask again. ACP has no field for a tool's time limit, and Antigravity's is 3
/// minutes, whatever progress is reported.
pub const CALL_LIMIT: Duration = Duration::from_secs(150);

/// "Authentication required" in ACP.
const AUTH_REQUIRED: i64 = -32000;

/// How an agent takes a message while a turn runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidTurn {
    /// A second `session/prompt` joins the running turn.
    Prompt,
    /// Copilot's `_session/steering` adds to the running turn. A second
    /// `session/prompt` would replace it.
    Steering,
    /// Not at all: the message is the next turn. The protocol says nothing
    /// about a second prompt, so this holds until an agent documents one.
    None,
}

/// What one ACP agent does its own way.
#[derive(Debug, PartialEq, Eq)]
pub struct Flavor {
    pub name: &'static str,
    /// The first version whose ACP mode has everything a run needs.
    pub since: &'static str,
    pub mid_turn: MidTurn,
    /// How the owner signs in on this machine, for the error message.
    pub sign_in: &'static str,
    /// Text the agent sends as an answer when the model call failed. The turn
    /// then still ends normally.
    pub failure_text: Option<&'static str>,
    /// The method that continues an earlier session.
    pub resume_method: &'static str,
    /// Whether `inputTokens` already counts what came from the cache.
    pub cached_in_input: bool,
    /// What the agent puts before the name of a tool of the `octipus` server;
    /// `None` when it says so itself.
    pub tool_prefix: Option<&'static str>,
}

pub static ANTIGRAVITY: Flavor = Flavor {
    name: "Antigravity",
    since: "1.5",
    mid_turn: MidTurn::Prompt,
    sign_in: "Run `agy acp --login` on this machine, as the user Octipus runs as",
    failure_text: Some("⚠ agent executor error:"),
    resume_method: "session/resume",
    cached_in_input: false,
    tool_prefix: None,
};

pub static COPILOT: Flavor = Flavor {
    name: "Copilot",
    since: "1.0.129",
    mid_turn: MidTurn::Steering,
    sign_in: "Run `copilot login` on this machine, as the user Octipus runs as",
    failure_text: None,
    resume_method: "session/load",
    cached_in_input: true,
    tool_prefix: Some("octipus-"),
};

/// What a launch passes to [`AcpClient`] ([`super::args`] builds it).
#[derive(Debug, Clone, PartialEq)]
pub struct AcpLaunch {
    pub flavor: &'static Flavor,
    /// The session to resume; `None` starts one.
    pub resume: Option<String>,
    /// `session/new` or `session/resume` parameters, without the session id.
    pub session: Map<String, Value>,
    /// The sign-in to use. `None` relies on the agent's stored one.
    pub auth_method: Option<&'static str>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub prompt: String,
    /// How long the agent may take to open the session.
    pub open_limit: Option<Duration>,
}

#[derive(Debug)]
struct Message {
    id: String,
    text: String,
    /// The request that carried it.
    request: Option<u64>,
    /// Whether that was a steering request.
    steered: bool,
    /// Whether the agent took a steered message into the turn.
    injected: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Tokens {
    /// With what came from the cache.
    input: u64,
    output: u64,
    cached: u64,
}

impl Tokens {
    fn read(v: &Value, cached_in_input: bool) -> Self {
        let n = |k: &str| v[k].as_u64().unwrap_or(0);
        let beside = if cached_in_input {
            0
        } else {
            n("cachedReadTokens") + n("cachedWriteTokens")
        };
        Self {
            input: n("inputTokens") + beside,
            output: n("outputTokens"),
            cached: n("cachedReadTokens"),
        }
    }

    const fn plus(self, o: Self) -> Self {
        Self {
            input: self.input + o.input,
            output: self.output + o.output,
            cached: self.cached + o.cached,
        }
    }

    const fn minus(self, o: Self) -> Self {
        Self {
            input: self.input.saturating_sub(o.input),
            output: self.output.saturating_sub(o.output),
            cached: self.cached.saturating_sub(o.cached),
        }
    }

    fn event(self) -> Value {
        json!({ "input_tokens": self.input, "output_tokens": self.output,
            "cache_read_tokens": self.cached })
    }
}

/// One run's connection to an ACP agent.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // separate facts of the protocol, not modes
pub struct AcpClient {
    launch: AcpLaunch,
    session: Option<String>,
    next_request: u64,
    /// Requests that set the model and the effort, before the first prompt.
    setup: Vec<u64>,
    /// Prompts without an answer, oldest first.
    prompts: Vec<u64>,
    /// Steering requests without an answer.
    steers: Vec<u64>,
    /// The turn has ended, but its result waits for [`Self::steers`].
    held: bool,
    /// Messages the agent has not read, in order.
    unread: Vec<Message>,
    /// A tool has ended since the agent took the newest message, so its next
    /// model request contains that message.
    tool_ended: bool,
    /// The number of the current model step, and the message id it shows.
    step: Option<u64>,
    shown: Option<(String, u64)>,
    steps: u64,
    /// The step and the name of each tool call.
    tools: HashMap<String, (u64, String)>,
    /// The text of the latest message: the answer when the turn ends.
    answer: String,
    /// Whether the model showed anything in this turn: text, a thought, a
    /// tool call or output tokens.
    active: bool,
    failure: Option<String>,
    /// Tokens of answered prompts, of the running one, and already reported.
    settled: Tokens,
    running: Tokens,
    reported: Tokens,
    finished: bool,
}

/// `1.6.3-beta.2` as `[1, 6, 3, 0]`: the numbers before any suffix, with
/// missing ones as 0, so `1.5` equals `1.5.0`. `None` for what does not read
/// as a version (`""`, `dev`, `1.x`, `copilot/1.0`).
fn version_parts(version: &str) -> Option<[u64; 4]> {
    let core = version.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+', ' ']).next().unwrap_or_default();
    let mut out = [0; 4];
    for (i, part) in core.split('.').enumerate() {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || digits.len() != part.len() {
            return None;
        }
        if let Some(slot) = out.get_mut(i) {
            *slot = digits.parse().ok()?;
        }
    }
    Some(out)
}

fn line(v: &Value) -> String {
    stringify(v) + "\n"
}

fn request(id: u64, method: &str, params: &Value) -> String {
    line(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
}

impl AcpClient {
    #[must_use]
    pub fn new(launch: AcpLaunch) -> Self {
        Self {
            launch,
            session: None,
            next_request: SESSION,
            setup: Vec::new(),
            prompts: Vec::new(),
            steers: Vec::new(),
            held: false,
            unread: Vec::new(),
            tool_ended: false,
            step: None,
            shown: None,
            steps: 0,
            tools: HashMap::new(),
            answer: String::new(),
            active: false,
            failure: None,
            settled: Tokens::default(),
            running: Tokens::default(),
            reported: Tokens::default(),
            finished: false,
        }
    }

    /// The first line of the connection. No file or terminal access is
    /// offered: Octipus's own tools do that work.
    #[must_use]
    pub fn open() -> String {
        request(
            INITIALIZE,
            "initialize",
            &json!({ "protocolVersion": 1, "clientCapabilities": {},
                "clientInfo": { "name": "octipus", "version": env!("CARGO_PKG_VERSION") } }),
        )
    }

    #[must_use]
    pub const fn flavor(&self) -> &'static Flavor {
        self.launch.flavor
    }

    /// Whether the agent has opened the session, or refused to.
    #[must_use]
    pub const fn opened(&self) -> bool {
        self.session.is_some() || self.finished
    }

    /// Whether the last turn has ended (or could not start).
    #[must_use]
    pub const fn finished(&self) -> bool {
        self.finished
    }

    const fn request_id(&mut self) -> u64 {
        self.next_request += 1;
        self.next_request
    }

    /// Sends `text` into the running turn, or starts one with it.
    pub fn steer(&mut self, id: &str, text: &str) -> Vec<String> {
        self.unread.push(Message {
            id: id.to_owned(),
            text: text.to_owned(),
            request: None,
            steered: false,
            injected: false,
        });
        self.send_unread()
    }

    fn prompt(&mut self, text: &str) -> String {
        let id = self.request_id();
        self.prompts.push(id);
        self.finished = false;
        request(
            id,
            "session/prompt",
            &json!({ "sessionId": self.session, "prompt": [{ "type": "text", "text": text }] }),
        )
    }

    /// Sends what is not on its way yet, once the first prompt is out.
    fn send_unread(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        // Held: the turn's result comes first, or it would end a new prompt's
        // run while that runs.
        if self.session.is_none() || !self.setup.is_empty() || self.held {
            return out;
        }
        for i in 0..self.unread.len() {
            let busy = !self.prompts.is_empty();
            if busy && self.launch.flavor.mid_turn == MidTurn::None {
                break;
            }
            if self.unread[i].request.is_none() {
                let text = self.unread[i].text.clone();
                let steered = busy && self.launch.flavor.mid_turn == MidTurn::Steering;
                out.push(if steered {
                    self.steering(&text)
                } else {
                    self.prompt(&text)
                });
                self.unread[i].request = Some(self.next_request);
                self.unread[i].steered = steered;
            }
        }
        out
    }

    fn steering(&mut self, text: &str) -> String {
        let id = self.request_id();
        self.steers.push(id);
        request(
            id,
            "_session/steering",
            &json!({ "sessionId": self.session, "prompt": [{ "type": "text", "text": text }] }),
        )
    }

    /// The agent took a steered message, or says it needs a turn of its own.
    fn steering_answered(&mut self, id: u64, result: &Value) -> Step {
        let mut step = Step::default();
        let injected = result["outcome"] == "injected";
        if let Some(m) = self.unread.iter_mut().find(|m| m.request == Some(id)) {
            if injected {
                m.injected = true;
                // A tool that ended before may already be in a request without it.
                self.tool_ended = false;
            } else {
                // Sent again: as a prompt once no turn runs, else with the
                // next update.
                m.request = None;
            }
        }
        if self.held && self.steers.is_empty() {
            self.held = false;
            if self.unread.iter().any(|m| m.request.is_none()) {
                step.write = self.send_unread();
            } else {
                self.turn_succeeded(&mut step);
            }
        }
        step
    }

    fn turn_succeeded(&mut self, step: &mut Step) {
        // Whatever the turn was given, its model has read by now.
        for m in self.sent() {
            step.events.push(read(&m));
        }
        self.finished = true;
        self.step = None;
        self.reported = self.settled;
        step.events.push(json!({ "event": "result", "result": {
            "conversation_id": self.session, "status": "SUCCESS",
            "response": self.answer.trim(), "usage": self.reported.event() } }));
        // A turn that follows in this process starts with nothing shown.
        self.answer.clear();
        self.active = false;
        step.write = self.send_unread();
    }

    /// Handles one line of the agent.
    pub fn step(&mut self, message: &Value) -> Step {
        let id = message.get("id").filter(|i| !i.is_null());
        match (message["method"].as_str(), id) {
            (Some(method), Some(id)) => Step {
                write: vec![answer(method, id, &message["params"])],
                events: Vec::new(),
            },
            (Some("session/update"), None) => self.update(&message["params"]),
            (None, Some(id)) => self.response(id.as_u64(), message),
            _ => Step::default(),
        }
    }

    fn response(&mut self, id: Option<u64>, message: &Value) -> Step {
        let mut step = Step::default();
        let Some(id) = id else { return step };
        let result = &message["result"];
        let error = message.get("error").filter(|e| !e.is_null());
        if let Some(at) = self.prompts.iter().position(|p| *p == id) {
            self.prompts.remove(at);
            return self.prompt_answered(id, result, error);
        }
        if let Some(at) = self.steers.iter().position(|s| *s == id) {
            self.steers.remove(at);
            // A refusal reads like "not injected".
            return self.steering_answered(id, result);
        }
        if let Some(e) = error {
            step.events.push(self.refused(id, e));
            return step;
        }
        match id {
            INITIALIZE if let Some(old) = self.too_old(result) => {
                step.events.push(self.failed(&old));
                return step;
            }
            INITIALIZE => step.write.push(match self.launch.auth_method {
                Some(method) => {
                    request(AUTHENTICATE, "authenticate", &json!({ "methodId": method }))
                }
                None => self.open_session(),
            }),
            AUTHENTICATE => step.write.push(self.open_session()),
            SESSION => {
                let session = self
                    .launch
                    .resume
                    .clone()
                    .or_else(|| result["sessionId"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                step.events
                    .push(json!({ "event": "init", "conversation_id": session }));
                self.session = Some(session);
                step.write = self.set_up(result);
            }
            _ => self.setup.retain(|r| *r != id),
        }
        if self.setup.is_empty() && self.session.is_some() && !self.launch.prompt.is_empty() {
            let prompt = std::mem::take(&mut self.launch.prompt);
            step.write.push(self.prompt(&prompt));
            step.write.extend(self.send_unread());
        }
        step
    }

    /// Why the agent cannot run, when it says (`agentInfo.version`) it is
    /// older than [`Flavor::since`]. An agent that does not say, or says it
    /// in a form that is not a version, is tried.
    fn too_old(&self, initialized: &Value) -> Option<String> {
        let flavor = self.launch.flavor;
        let version = initialized["agentInfo"]["version"].as_str()?;
        (version_parts(version)? < version_parts(flavor.since)?).then(|| {
            format!(
                "{} {version} is too old: Octipus needs {} or later. Update it on this machine.",
                flavor.name, flavor.since
            )
        })
    }

    fn open_session(&mut self) -> String {
        let mut params = std::mem::take(&mut self.launch.session);
        let method = if let Some(session) = &self.launch.resume {
            params.insert("sessionId".into(), json!(session));
            self.launch.flavor.resume_method
        } else {
            "session/new"
        };
        request(SESSION, method, &Value::Object(params))
    }

    /// Sets the model, then the effort, which depends on it.
    fn set_up(&mut self, opened: &Value) -> Vec<String> {
        // Settings may hold the name the agent shows instead of the id.
        let models = opened["models"]["availableModels"].as_array();
        let model = self.launch.model.take().map(|m| {
            let named = models.into_iter().flatten().find(|a| a["name"] == *m);
            named
                .and_then(|a| a["modelId"].as_str())
                .map_or(m, str::to_owned)
        });
        let options = [
            ("model", model),
            ("thought_level", self.launch.effort.take()),
        ];
        let mut out = Vec::new();
        for (option, value) in options {
            if let Some(value) = value {
                let id = self.request_id();
                self.setup.push(id);
                out.push(request(
                    id,
                    "session/set_config_option",
                    &json!({ "sessionId": self.session, "configId": option, "value": value }),
                ));
            }
        }
        out
    }

    /// The run cannot start.
    fn refused(&mut self, id: u64, error: &Value) -> Value {
        let flavor = self.launch.flavor;
        let reason = error["message"].as_str().unwrap_or("request refused");
        let reason = if error["code"].as_i64() == Some(AUTH_REQUIRED) || id == AUTHENTICATE {
            format!("{reason}. {}.", flavor.sign_in)
        } else if id == SESSION && self.launch.resume.is_some() {
            // The worker starts a new session on these words.
            format!("session not found: {reason}")
        } else {
            reason.to_owned()
        };
        self.failed(&reason)
    }

    fn failed(&mut self, reason: &str) -> Value {
        self.finished = true;
        json!({ "event": "result", "result": { "conversation_id": self.session,
            "status": "ERROR", "error": reason, "usage": self.reported.event() } })
    }

    fn prompt_answered(&mut self, id: u64, result: &Value, error: Option<&Value>) -> Step {
        let mut step = Step::default();
        if let Some(e) = error {
            let turn_runs = !self.prompts.is_empty();
            if turn_runs && let Some(m) = self.unread.iter_mut().find(|m| m.request == Some(id)) {
                // Not taken, for example while a permission question is open.
                // The next update sends it again.
                m.request = None;
                return step;
            }
            let reason = e["message"].as_str().unwrap_or("the prompt was refused");
            step.events.push(self.failed(reason));
            return step;
        }
        let used = &result["usage"];
        let used = if used.is_object() {
            Tokens::read(used, self.launch.flavor.cached_in_input)
        } else {
            self.running
        };
        self.settled = self.settled.plus(used);
        self.running = Tokens::default();
        if !self.prompts.is_empty() {
            // A later prompt has joined this turn and answers for it. A tool
            // that ended before may already be in a request without it.
            self.tool_ended = false;
            return step;
        }
        let reason = result["stopReason"].as_str().unwrap_or("nothing");
        let flavor = self.launch.flavor;
        if let Some(reason) = self.failure.take() {
            step.events.push(self.failed(&reason));
        } else if reason == "end_turn"
            && flavor.failure_text.is_some()
            && !self.active
            && self.answer.trim().is_empty()
        {
            // Antigravity 1.6.5 and newer send nothing for a model step that
            // failed, so its error prefix never arrives. A turn in which the
            // model showed nothing at all has failed; one that ran tools or
            // thought and ended without text has not.
            let reason = format!(
                "{} ended the turn without an answer. A failed model call, such as a quota limit, sends no reason from agy 1.6.5 on; run `agy` on this machine to see it.",
                flavor.name
            );
            step.events.push(self.failed(&reason));
        } else if reason == "end_turn" {
            if self.steers.is_empty() {
                self.turn_succeeded(&mut step);
            } else {
                self.held = true;
            }
        } else {
            step.events
                .push(self.failed(&format!("the turn ended with {reason}")));
        }
        step
    }

    /// Takes the messages the agent has accepted out of [`Self::unread`]:
    /// those sent before the newest prompt, and that one when it is the only
    /// one left, because the prompt before it has then been answered.
    fn sent(&mut self) -> Vec<Message> {
        let accepted = |m: &Message| {
            m.request.is_some_and(|r| {
                if m.steered {
                    m.injected
                } else {
                    self.prompts.iter().all(|p| *p >= r)
                }
            })
        };
        let (sent, unread) = std::mem::take(&mut self.unread)
            .into_iter()
            .partition(accepted);
        self.unread = unread;
        sent
    }

    fn update(&mut self, params: &Value) -> Step {
        let mut step = Step::default();
        // Another session's (a sub-agent's) updates are not this run's.
        if self.session.is_none() || params["sessionId"].as_str() != self.session.as_deref() {
            return step;
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                self.active = true;
                self.read_after_tool(&mut step);
                if let Some(text) = update["content"]["text"].as_str() {
                    let failed = self
                        .launch
                        .flavor
                        .failure_text
                        .filter(|f| text.trim_start().starts_with(f));
                    if let Some(prefix) = failed {
                        let reason = text.trim().trim_start_matches(prefix).trim();
                        self.failure = Some(reason.to_owned());
                    } else {
                        let event = self.message(update["messageId"].as_str(), text);
                        step.events.push(event);
                    }
                }
            }
            Some("agent_thought_chunk") => {
                self.active = true;
                self.read_after_tool(&mut step);
            }
            Some("tool_call" | "tool_call_update") => {
                self.active = true;
                step.events.extend(self.tool(update));
            }
            Some("usage_update") => {
                let turn = &update["_meta"]["antigravity"]["turnUsage"];
                if turn.is_object() {
                    self.read_after_tool(&mut step);
                    let used = Tokens::read(turn, false);
                    self.active |= used.output > 0;
                    step.events.extend(self.model_step_ended(used));
                }
            }
            _ => {}
        }
        step.write = self.send_unread();
        step
    }

    /// The first sign of the model after a tool ended: it has the messages
    /// sent before that.
    fn read_after_tool(&mut self, step: &mut Step) {
        if self.tool_ended {
            self.tool_ended = false;
            step.events.extend(self.sent().iter().map(read));
        }
    }

    const fn next_step(&mut self) -> u64 {
        self.steps += 1;
        self.steps
    }

    fn event(&self, index: u64, fields: Value) -> Value {
        let mut step = json!({ "conversation_id": self.session, "step_index": index });
        if let (Some(step), Value::Object(fields)) = (step.as_object_mut(), fields) {
            step.extend(fields);
        }
        json!({ "event": "step_update", "step_update": step })
    }

    fn message(&mut self, id: Option<&str>, text: &str) -> Value {
        let known = self
            .shown
            .as_ref()
            .filter(|(shown, _)| Some(&**shown) == id);
        let index = if let Some((_, index)) = known {
            *index
        } else {
            let same = id.is_none().then_some(self.step).flatten();
            let index = same.unwrap_or_else(|| self.next_step());
            if same.is_none() {
                self.answer.clear();
            }
            self.shown = id.map(|id| (id.to_owned(), index));
            self.step = Some(index);
            index
        };
        self.answer.push_str(text);
        self.event(
            index,
            json!({ "step_type": "agent_response", "state": "ACTIVE", "text_delta": text }),
        )
    }

    /// A model request is over: its tokens are the growth of the turn's.
    fn model_step_ended(&mut self, turn: Tokens) -> Option<Value> {
        self.running = turn;
        let total = self.settled.plus(turn);
        let used = total.minus(self.reported);
        if used == Tokens::default() {
            return None;
        }
        self.reported = total;
        let index = self.step.take().unwrap_or_else(|| self.next_step());
        Some(self.event(
            index,
            json!({ "step_type": "agent_response", "state": "DONE", "usage": used.event() }),
        ))
    }

    fn tool(&mut self, update: &Value) -> Option<Value> {
        let id = update["toolCallId"].as_str()?;
        // An update names only what changed; the tool was named at its start.
        let known = self.tools.get(id).cloned();
        let (index, name) = if let Some(known) = known {
            known
        } else {
            let name = update["name"].as_str().or(update["title"].as_str())?;
            let name = match self.launch.flavor.tool_prefix {
                Some(prefix) => name.strip_prefix(prefix).map_or_else(
                    || name.to_owned(),
                    |tool| format!("{}{tool}", super::args::AGY_BRIDGED_PREFIX),
                ),
                None => name.to_owned(),
            };
            let index = self.next_step();
            self.tools.insert(id.to_owned(), (index, name.clone()));
            (index, name)
        };
        let status = update["status"].as_str();
        let done = matches!(status, Some("completed" | "failed"));
        if done {
            self.tool_ended = true;
        }
        let mut input = update["rawInput"].clone();
        if let Some(input) = input.as_object_mut() {
            // Antigravity's own field, in every tool; the tool never gets it.
            input.remove("toolSummary");
        }
        let mut info = json!({ "parameters": input });
        if done {
            // Copilot wraps the text; Antigravity gives it as it is.
            let output = &update["rawOutput"];
            info["output"] = match output["content"].as_str() {
                Some(text) if self.launch.flavor.tool_prefix.is_some() => json!(text),
                _ => output.clone(),
            };
            info["is_error"] = json!(status == Some("failed"));
        }
        Some(self.event(
            index,
            json!({ "step_type": "tool", "state": if done { "DONE" } else { "ACTIVE" },
                "tool_name": name, "tool_info": info }),
        ))
    }
}

fn read(m: &Message) -> Value {
    json!({ "type": STEER_READ, "id": m.id })
}

/// The reply to a request of the agent. Octipus's tools ask their own
/// questions through the bridge, so calls to them pass; nothing else does. A
/// request must get an answer, or the turn waits for ever.
fn answer(method: &str, id: &Value, params: &Value) -> String {
    line(&if method == "session/request_permission" {
        let call = &params["toolCall"];
        let ours = call["name"].as_str().is_some_and(|name| {
            super::args::agy_octipus_tool(name, &call["rawInput"]["ServerName"])
        });
        let kind = if ours { "allow_once" } else { "reject_once" };
        let option = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["kind"] == kind);
        let outcome = match option {
            Some(o) => json!({ "outcome": "selected", "optionId": o["optionId"] }),
            None => json!({ "outcome": "cancelled" }),
        };
        json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } })
    } else {
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601,
            "message": format!("Octipus does not answer {method}") } })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(prompt: &str) -> AcpLaunch {
        AcpLaunch {
            flavor: &ANTIGRAVITY,
            resume: None,
            session: Map::new(),
            auth_method: None,
            model: None,
            effort: None,
            prompt: prompt.into(),
            open_limit: None,
        }
    }

    fn sent(lines: &[String]) -> Vec<Value> {
        lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn update(update: &Value) -> Value {
        json!({ "method": "session/update", "params": { "sessionId": "s", "update": update } })
    }

    fn said(id: &str, text: &str) -> Value {
        update(
            &json!({ "sessionUpdate": "agent_message_chunk", "messageId": id,
            "content": { "type": "text", "text": text } }),
        )
    }

    fn ended(id: u64, stop: &str) -> Value {
        json!({ "id": id, "result": { "stopReason": stop } })
    }

    /// A run whose first prompt is request 4.
    fn running() -> AcpClient {
        let mut app = AcpClient::new(launch("go"));
        app.step(&json!({ "id": 1, "result": {} }));
        let step = app.step(&json!({ "id": 3, "result": { "sessionId": "s" } }));
        assert_eq!(sent(&step.write)[0]["method"], "session/prompt");
        app
    }

    fn outcome(events: &[Value]) -> (&str, &str) {
        let result = &events.last().unwrap()["result"];
        let text = result["response"].as_str().or(result["error"].as_str());
        (result["status"].as_str().unwrap(), text.unwrap())
    }

    /// Recorded with Antigravity 1.6.3; the messages sent must match, too.
    #[test]
    fn a_recorded_message_is_read_in_the_running_turn() {
        let recording: Vec<Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/acp/antigravity-steer.json"
        ))
        .unwrap();
        let of = |dir: &str| -> Vec<Value> {
            let all = recording.iter().filter(|e| e["dir"] == dir);
            all.map(|e| e["message"].clone()).collect()
        };
        let mut start = launch("FIRST");
        start.auth_method = Some("gemini-api-key");
        let mut app = AcpClient::new(start);
        let (mut events, mut writes) = (Vec::new(), vec![AcpClient::open()]);
        for m in of("in") {
            let asked = m["method"] == "session/request_permission";
            let step = app.step(&m);
            writes.extend(step.write);
            events.extend(step.events);
            if asked {
                writes.extend(app.steer("octi-1", "STEER"));
            }
        }
        assert!(app.finished());
        let brief = |all: Vec<Value>| -> Vec<Value> {
            let brief =
                |m: Value| json!([m["id"], m["method"], m["params"]["prompt"], m["result"]]);
            all.into_iter().map(brief).collect()
        };
        assert_eq!(brief(sent(&writes)), brief(of("out")));

        let kinds: Vec<String> = events
            .iter()
            .map(|e| {
                let step = &e["step_update"];
                let kind = e["type"].as_str().or(step["step_type"].as_str());
                let state = step["state"].as_str().unwrap_or("");
                format!("{} {state}", kind.or(e["event"].as_str()).unwrap())
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "init ",
                "agent_response ACTIVE",
                "agent_response DONE",
                "tool ACTIVE",
                "tool ACTIVE",
                "tool ACTIVE",
                "tool DONE",
                &format!("{STEER_READ} "),
                "agent_response ACTIVE",
                "agent_response DONE",
                "result ",
            ]
        );
        assert_eq!(outcome(&events), ("SUCCESS", "read it"));
        // Two requests of 100 tokens in (40 of them cached) and 10 out.
        assert_eq!(
            events.last().unwrap()["result"]["usage"],
            json!({ "input_tokens": 200, "output_tokens": 20, "cache_read_tokens": 80 })
        );
        assert_eq!(events[2]["step_update"]["usage"]["input_tokens"], 100);
        assert_eq!(events[9]["step_update"]["usage"]["input_tokens"], 100);
    }

    /// Recorded with Copilot 1.0.129 and a local model provider: a message
    /// sent while a tool runs.
    #[test]
    fn a_recorded_copilot_message_is_steered_into_the_turn() {
        let recording: Vec<Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/acp/copilot-steer.json"))
                .unwrap();
        let of = |dir: &str| -> Vec<Value> {
            let all = recording.iter().filter(|e| e["dir"] == dir);
            all.map(|e| e["message"].clone()).collect()
        };
        let mut start = launch("FIRST");
        start.flavor = &COPILOT;
        let mut app = AcpClient::new(start);
        let (mut events, mut writes) = (Vec::new(), vec![AcpClient::open()]);
        for m in of("in") {
            let tool = m["params"]["update"]["sessionUpdate"] == "tool_call";
            let step = app.step(&m);
            writes.extend(step.write);
            events.extend(step.events);
            if tool {
                writes.extend(app.steer("octi-1", "STEER"));
            }
        }
        assert!(app.finished());
        let brief = |all: Vec<Value>| -> Vec<Value> {
            let brief =
                |m: Value| json!([m["id"], m["method"], m["params"]["prompt"], m["result"]]);
            all.into_iter().map(brief).collect()
        };
        assert_eq!(brief(sent(&writes)), brief(of("out")));

        let tools: Vec<&Value> = events
            .iter()
            .filter(|e| e["step_update"]["step_type"] == "tool")
            .collect();
        assert_eq!(tools.len(), 2);
        // The names every other part of Octipus knows the tool by.
        for tool in &tools {
            assert_eq!(tool["step_update"]["tool_name"], "mcp_octipus_echo");
        }
        assert_eq!(tools[1]["step_update"]["tool_info"]["output"], "echoed hi");
        let read = json!({ "type": STEER_READ, "id": "octi-1" });
        assert_eq!(events.iter().filter(|e| **e == read).count(), 1);
        assert_eq!(outcome(&events), ("SUCCESS", "All done."));
        // Copilot's input tokens include the cached ones.
        assert_eq!(
            events.last().unwrap()["result"]["usage"],
            json!({ "input_tokens": 200, "output_tokens": 14, "cache_read_tokens": 80 })
        );
    }

    /// A run of Copilot whose first prompt is request 4.
    fn copilot() -> AcpClient {
        let mut app = running();
        app.launch.flavor = &COPILOT;
        app
    }

    #[test]
    fn a_message_copilot_does_not_take_starts_the_next_turn() {
        let mut app = copilot();
        let writes = sent(&app.steer("m", "more"));
        assert_eq!(writes[0]["method"], "_session/steering");
        // The turn ends before the answer to the steering: nothing is final.
        assert_eq!(app.step(&ended(4, "end_turn")), Step::default());
        assert!(!app.finished());
        let step = app.step(&json!({ "id": 5, "result": { "outcome": "promptRequired" } }));
        assert!(step.events.is_empty(), "{:?}", step.events);
        let writes = sent(&step.write);
        assert_eq!(writes[0]["method"], "session/prompt");
        assert_eq!(writes[0]["params"]["prompt"][0]["text"], "more");
        let step = app.step(&ended(6, "end_turn"));
        assert_eq!(step.events[0]["id"], "m");
        assert!(app.finished());
    }

    #[test]
    fn a_message_sent_while_the_result_is_held_waits_for_it() {
        let mut app = copilot();
        app.steer("m", "more");
        app.step(&ended(4, "end_turn"));
        assert!(app.steer("n", "later").is_empty());
        let step = app.step(&json!({ "id": 5, "result": { "outcome": "injected" } }));
        // The run goes on with the later message; the first is read by then.
        assert!(step.events.is_empty(), "{:?}", step.events);
        assert_eq!(sent(&step.write)[0]["method"], "session/prompt");
        assert!(!app.finished());
        let step = app.step(&ended(6, "end_turn"));
        assert_eq!(step.events[0]["id"], "m");
        assert_eq!(step.events[1]["id"], "n");
        assert_eq!(outcome(&step.events).0, "SUCCESS");
    }

    #[test]
    fn a_taken_message_answered_after_the_turn_is_read() {
        let mut app = copilot();
        app.steer("m", "more");
        assert_eq!(app.step(&ended(4, "end_turn")), Step::default());
        let step = app.step(&json!({ "id": 5, "result": { "outcome": "injected" } }));
        assert_eq!(step.events[0], json!({ "type": STEER_READ, "id": "m" }));
        assert_eq!(outcome(&step.events).0, "SUCCESS");
        assert!(app.finished() && step.write.is_empty());
    }

    #[test]
    fn copilot_resumes_with_a_load_and_drops_the_replay() {
        let mut start = launch("go");
        start.flavor = &COPILOT;
        start.resume = Some("s".into());
        let mut app = AcpClient::new(start);
        let writes = sent(&app.step(&json!({ "id": 1, "result": {} })).write);
        assert_eq!(writes[0]["method"], "session/load");
        assert_eq!(writes[0]["params"]["sessionId"], "s");
        // The history comes back before the session is open.
        assert_eq!(
            app.step(&said("old", "An earlier answer.")),
            Step::default()
        );
        app.step(&json!({ "id": 3, "result": {} }));
        app.step(&said("new", "Now."));
        assert_eq!(outcome(&app.step(&ended(4, "end_turn")).events).1, "Now.");
    }

    #[test]
    fn a_refused_message_is_sent_again_and_read_at_the_end() {
        let mut app = running();
        assert_eq!(app.steer("m", "more").len(), 1);
        let busy = json!({ "id": 5, "error": { "code": -32603, "message": "waiting for a permission answer" } });
        assert_eq!(app.step(&busy), Step::default());
        let tool = json!({ "sessionUpdate": "tool_call", "toolCallId": "t", "status": "completed",
            "name": "mcp_octipus_x", "rawInput": { "a": 1, "toolSummary": "s" } });
        let step = app.step(&update(&tool));
        let info = &step.events[0]["step_update"]["tool_info"];
        assert_eq!(info["parameters"], json!({ "a": 1 }));
        assert_eq!(sent(&step.write)[0]["id"], 6);
        // Taken: the first prompt is answered, the turn goes on.
        assert_eq!(app.step(&ended(4, "end_turn")), Step::default());
        // The tool ended before that: this may be an answer without it.
        assert_eq!(app.step(&said("b", "\n\nWith more.")).events.len(), 1);
        let step = app.step(&ended(6, "end_turn"));
        assert_eq!(step.events[0], json!({ "type": STEER_READ, "id": "m" }));
        assert_eq!(outcome(&step.events), ("SUCCESS", "With more."));
        // A message after the turn starts the next one.
        assert_eq!(sent(&app.steer("n", "next"))[0]["id"], 7);
        assert!(!app.finished());
    }

    /// Not every agent takes a second prompt: there the message waits.
    #[test]
    fn without_steering_a_message_is_the_next_turn() {
        static PLAIN: Flavor = Flavor {
            name: "Plain",
            since: "1",
            mid_turn: MidTurn::None,
            sign_in: "",
            failure_text: None,
            resume_method: "session/resume",
            cached_in_input: false,
            tool_prefix: None,
        };
        let mut app = running();
        app.launch.flavor = &PLAIN;
        assert!(app.steer("m", "more").is_empty());
        let step = app.step(&ended(4, "end_turn"));
        assert_eq!(step.events.len(), 1, "not read yet");
        assert_eq!(sent(&step.write)[0]["params"]["prompt"][0]["text"], "more");
        let step = app.step(&ended(5, "end_turn"));
        assert_eq!(step.events[0]["type"], STEER_READ);
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(version_parts("1.10") > version_parts("1.9.9"));
        assert_eq!(version_parts("1.5"), version_parts("1.5.0"));
        assert_eq!(version_parts("v1.6.3-beta.2"), version_parts("1.6.3"));
        assert_eq!(version_parts("V1.6.3"), Some([1, 6, 3, 0]));
        assert!(version_parts("1.0.129") >= version_parts(COPILOT.since));
        assert!(version_parts("1.0.99") < version_parts(COPILOT.since));
        for unreadable in [
            "",
            "dev",
            "1.x",
            "copilot/1.0.130",
            "Copilot CLI 1.0",
            "1.0.99999999999999999999",
        ] {
            assert_eq!(version_parts(unreadable), None, "{unreadable:?}");
        }
        for flavor in [&ANTIGRAVITY, &COPILOT] {
            assert!(version_parts(flavor.since).is_some(), "{}", flavor.name);
        }
    }

    /// An agent older than its flavor needs ends the run at start, saying so;
    /// one that names no version, or a new enough one, is tried.
    #[test]
    fn an_agent_too_old_ends_the_run_at_start() {
        let mut app = AcpClient::new(launch("go"));
        let step = app.step(&json!({ "id": 1, "result": {
            "agentInfo": { "name": "Antigravity ACP Server", "version": "1.4.9" } } }));
        assert!(step.write.is_empty(), "no session is opened");
        assert_eq!(
            outcome(&step.events),
            (
                "ERROR",
                "Antigravity 1.4.9 is too old: Octipus needs 1.5 or later. Update it on this machine."
            )
        );
        assert!(app.finished() && app.opened());
        for info in [
            json!({}),
            json!({ "agentInfo": { "version": "1.6.3" } }),
            json!({ "agentInfo": { "version": "dev" } }),
        ] {
            let mut app = AcpClient::new(launch("go"));
            let step = app.step(&json!({ "id": 1, "result": info }));
            assert_eq!(sent(&step.write)[0]["method"], "session/new");
            assert!(step.events.is_empty());
        }
    }

    /// Antigravity 1.6.5 sends nothing for a failed model step: a turn that
    /// ends with no answer at all is a failure, not an empty success. Copilot
    /// reports failures itself.
    #[test]
    fn an_antigravity_turn_without_an_answer_has_failed() {
        let step = running().step(&ended(4, "end_turn"));
        let (status, reason) = outcome(&step.events);
        assert_eq!(status, "ERROR");
        assert!(
            reason.starts_with("Antigravity ended the turn without an answer."),
            "{reason}"
        );

        let mut app = running();
        app.step(&said("a", "Done."));
        assert_eq!(
            outcome(&app.step(&ended(4, "end_turn")).events).0,
            "SUCCESS"
        );

        // A turn that ran a tool or thought and then said nothing has not.
        for shown in [
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "hm" } }),
            json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "notes", "status": "completed" }),
        ] {
            let mut app = running();
            app.step(&update(&shown));
            let step = app.step(&ended(4, "end_turn"));
            assert_eq!(outcome(&step.events), ("SUCCESS", ""), "{shown}");
        }
    }

    #[test]
    fn failures_are_failures() {
        // Antigravity reports a failed model call as an answer.
        let mut app = running();
        app.step(&said(
            "a",
            "\n⚠ agent executor error: Error 429, RESOURCE_EXHAUSTED\n",
        ));
        let step = app.step(&ended(4, "end_turn"));
        assert_eq!(
            outcome(&step.events),
            ("ERROR", "Error 429, RESOURCE_EXHAUSTED")
        );

        let step = running().step(&ended(4, "max_tokens"));
        assert_eq!(
            outcome(&step.events),
            ("ERROR", "the turn ended with max_tokens")
        );

        let refused = |start: AcpLaunch, code: i64, message: &str| {
            let mut app = AcpClient::new(start);
            app.step(&json!({ "id": 1, "result": {} }));
            let step = app.step(&json!({ "id": 3, "error": { "code": code, "message": message } }));
            assert!(app.opened() && app.finished());
            outcome(&step.events).1.to_owned()
        };
        assert!(
            refused(launch("go"), -32000, "Authentication required").contains("agy acp --login")
        );
        let mut resume = launch("go");
        resume.resume = Some("old".into());
        // These words make the worker start a new session.
        assert!(refused(resume, -32603, "Failed to read").starts_with("session not found"));
    }

    #[test]
    fn the_model_is_set_before_the_prompt() {
        let mut start = launch("go");
        start.model = Some("Gemini 4 Neon (Low)".into());
        start.effort = Some("high".into());
        let mut app = AcpClient::new(start);
        app.step(&json!({ "id": 1, "result": {} }));
        let models = json!({ "availableModels": [{ "modelId": "neon-low", "name": "Gemini 4 Neon (Low)" }] });
        let opened = json!({ "id": 3, "result": { "sessionId": "s", "models": models } });
        let writes = sent(&app.step(&opened).write);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0]["params"]["value"], "neon-low");
        assert_eq!(writes[1]["params"]["configId"], "thought_level");
        assert_eq!(app.step(&json!({ "id": 4, "result": {} })), Step::default());
        let step =
            app.step(&json!({ "id": 5, "error": { "code": -32602, "message": "no such level" } }));
        assert_eq!(outcome(&step.events), ("ERROR", "no such level"));
    }

    #[test]
    fn only_calls_to_octipus_are_allowed() {
        let ask = |name: &str, server: &str| {
            let params = json!({ "sessionId": "s",
                "toolCall": { "name": name, "rawInput": { "ServerName": server } },
                "options": [{ "optionId": "y", "kind": "allow_once" }, { "optionId": "n", "kind": "reject_once" }] });
            let step = running().step(
                &json!({ "id": "p", "method": "session/request_permission", "params": params }),
            );
            sent(&step.write)[0]["result"]["outcome"]["optionId"].clone()
        };
        assert_eq!(ask("mcp_octipus_shell_exec", ""), "y");
        assert_eq!(ask("call_mcp_tool", "octipus"), "y");
        assert_eq!(ask("call_mcp_tool", "github"), "n");
        assert_eq!(ask("run_command", "octipus"), "n");
        let step = running().step(&json!({ "id": 9, "method": "fs/read_text_file", "params": {} }));
        assert_eq!(sent(&step.write)[0]["error"]["code"], -32601);
    }
}
