//! A Codex run over `codex app-server` (JSON-RPC lines on stdio), which takes
//! messages while a turn runs. It is Codex's only transport.
//!
//! [`CodexApp`] is the client side of one run: it opens the thread, starts the
//! turn, steers it, and turns the server's notifications into the events of
//! `codex exec --json`, the format Octipus first read Codex in. Everything
//! behind it (parser, usage, budgets) reads that one format.
//!
//! A steered message is read once Codex reports it as a `userMessage` item
//! with our id ([`STEER_READ`]). A message whose turn ended without that was
//! not read and starts the next turn. The recorded behaviour is in
//! `tests/fixtures/codex-app-server/` and docs/plans/steering-v2-2026-11.md, S3.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use futures_util::future::{AbortHandle, AbortRegistration};
use octipus_models::js::stringify;
use serde_json::{Map, Value, json};

/// The event for a message the agent has read: `{ "type": STEER_READ, "id": … }`.
pub const STEER_READ: &str = "octipus.steer_read";

/// How long Codex may take to open the thread. A binary that never answers
/// would otherwise hold the chat for ever.
pub const OPEN_LIMIT: Duration = Duration::from_mins(2);

const INITIALIZE: u64 = 1;
const THREAD: u64 = 2;
const RATE_LIMITS: &str = "octipus-rate-limits";

/// What a launch passes to [`CodexApp`] ([`super::args`] builds it).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodexLaunch {
    /// The thread to resume; `None` starts one.
    pub resume: Option<String>,
    /// `thread/start` or `thread/resume` parameters, without the thread id.
    pub thread: Map<String, Value>,
    /// The first turn's input items.
    pub input: Vec<Value>,
    /// [`OPEN_LIMIT`], or none.
    pub open_limit: Option<Duration>,
}

/// What the runner does after a server message.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    /// Lines for the server's stdin.
    pub write: Vec<String>,
    /// Events for the parser (and [`STEER_READ`]): those of `codex exec --json`,
    /// or of Antigravity's stream-json for an ACP agent.
    pub events: Vec<Value>,
}

#[derive(Debug, PartialEq)]
enum Turn {
    /// Requested; its id is not known yet.
    Starting,
    Running(String),
    /// Codex refused a steer: the turn is over, its end is on the way.
    Ending(String),
    Idle,
}

#[derive(Debug)]
struct Message {
    id: String,
    text: String,
    /// The `turn/steer` request that carried it.
    request: Option<u64>,
}

/// One run's connection to `codex app-server`.
#[derive(Debug)]
pub struct CodexApp {
    launch: CodexLaunch,
    thread: Option<String>,
    turn: Turn,
    next_request: u64,
    turn_request: u64,
    /// Messages Codex has not read, in order.
    unread: VecDeque<Message>,
    /// The thread's token total before this turn, and the latest one in it.
    used_before: Option<Value>,
    used: Option<Value>,
    file_changes: HashMap<String, Value>,
    native_approvals: Vec<(Value, AbortHandle)>,
    native_approval_enabled: bool,
    last_completed: Option<String>,
    /// The request and turn being interrupted by the owner.
    interrupt: Option<(u64, String)>,
    finished: bool,
}

fn line(v: &Value) -> String {
    stringify(v) + "\n"
}

fn request(id: u64, method: &str, params: &Value) -> String {
    line(&json!({ "id": id, "method": method, "params": params }))
}

fn text_input(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn failed(message: &str) -> Value {
    json!({ "type": "turn.failed", "error": { "message": message } })
}

impl CodexApp {
    #[must_use]
    pub fn new(launch: CodexLaunch) -> Self {
        let native_approval_enabled = launch
            .thread
            .get("approvalPolicy")
            .is_some_and(|p| p == "on-request");
        Self {
            launch,
            thread: None,
            turn: Turn::Starting,
            next_request: THREAD,
            turn_request: 0,
            unread: VecDeque::new(),
            used_before: None,
            used: None,
            file_changes: HashMap::new(),
            native_approvals: Vec::new(),
            native_approval_enabled,
            last_completed: None,
            interrupt: None,
            finished: false,
        }
    }

    /// The first line of the connection.
    #[must_use]
    pub fn open() -> String {
        request(
            INITIALIZE,
            "initialize",
            &json!({ "clientInfo": { "name": "octipus", "version": env!("CARGO_PKG_VERSION") } }),
        )
    }

    /// Whether Codex has opened the thread, or refused to.
    #[must_use]
    pub const fn opened(&self) -> bool {
        self.thread.is_some() || self.finished
    }

    /// Whether the last turn has ended (or could not start).
    #[must_use]
    pub const fn finished(&self) -> bool {
        self.finished
    }

    /// Interrupt the active turn before the runner closes the process.
    pub fn interrupt(&mut self) -> Option<String> {
        let (Turn::Running(turn) | Turn::Ending(turn), Some(thread)) = (&self.turn, &self.thread)
        else {
            return None;
        };
        let params = json!({ "threadId": thread, "turnId": turn });
        let turn = turn.clone();
        let id = self.request_id();
        self.interrupt = Some((id, turn));
        self.cancel_approvals();
        Some(request(id, "turn/interrupt", &params))
    }

    fn request_id(&mut self) -> u64 {
        self.next_request += 1;
        self.next_request
    }

    /// Sends `text` to the running turn, or starts one with it.
    pub fn steer(&mut self, id: &str, text: &str) -> Vec<String> {
        self.unread.push_back(Message {
            id: id.to_owned(),
            text: text.to_owned(),
            request: None,
        });
        self.send_unread()
    }

    /// Sends what is not on its way yet; waits while a turn starts or ends.
    fn send_unread(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.interrupt.is_some() {
            return out;
        }
        if self.turn == Turn::Idle
            && let Some(first) = self.unread.front()
        {
            let (id, input) = (first.id.clone(), vec![text_input(&first.text)]);
            out.push(self.start_turn(&input, Some(&id)));
        }
        let (Turn::Running(turn), Some(thread)) = (&self.turn, &self.thread) else {
            return out;
        };
        for m in self.unread.iter_mut().filter(|m| m.request.is_none()) {
            self.next_request += 1;
            m.request = Some(self.next_request);
            out.push(request(
                self.next_request,
                "turn/steer",
                &json!({ "threadId": thread, "expectedTurnId": turn,
                    "clientUserMessageId": m.id, "input": [text_input(&m.text)] }),
            ));
        }
        out
    }

    fn start_turn(&mut self, input: &[Value], message: Option<&str>) -> String {
        self.turn = Turn::Starting;
        self.finished = false;
        self.turn_request = self.request_id();
        if let Some(m) = self.unread.iter_mut().find(|m| Some(&*m.id) == message) {
            m.request = Some(self.turn_request);
        }
        let mut params = json!({ "threadId": self.thread, "input": input });
        if let Some(id) = message {
            params["clientUserMessageId"] = json!(id);
        }
        request(self.turn_request, "turn/start", &params)
    }

    /// Turn a bounded, current Codex request into the runner's permission
    /// request. Unknown requests are answered by the ordinary denial path.
    pub(super) fn take_approval(
        &mut self,
        message: &Value,
    ) -> Option<(NativeApproval, AbortRegistration)> {
        let Turn::Running(turn) = &self.turn else {
            return None;
        };
        let params = &message["params"];
        if self.interrupt.is_some()
            || !self.native_approval_enabled
            || params["threadId"].as_str() != self.thread.as_deref()
            || params["turnId"].as_str() != Some(turn.as_str())
            || !params["networkApprovalContext"].is_null()
            || !params["additionalPermissions"].is_null()
            || !params["proposedExecpolicyAmendment"].is_null()
            || !params["grantRoot"].is_null()
            || params["availableDecisions"]
                .as_array()
                .is_some_and(|choices| !choices.contains(&json!("accept")))
        {
            return None;
        }
        let id = message
            .get("id")
            .filter(|id| id.is_string() || id.is_number())?;
        if self
            .native_approvals
            .iter()
            .any(|(pending, _)| pending == id)
        {
            return None;
        }
        let (tool, args) = match message["method"].as_str()? {
            "item/commandExecution/requestApproval" => {
                let cmd = params["command"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())?;
                ("Bash", json!({ "command": cmd, "cwd": params["cwd"] }))
            }
            "item/fileChange/requestApproval" => {
                let files = self.file_changes.get(params["itemId"].as_str()?)?;
                ("Edit", json!({ "files": files }))
            }
            _ => return None,
        };
        let (handle, registration) = AbortHandle::new_pair();
        self.native_approvals.push((id.clone(), handle));
        Some((
            NativeApproval {
                id: id.clone(),
                tool,
                args,
            },
            registration,
        ))
    }

    /// The turn may have ended while Octipus waited for the owner.
    pub(super) fn finish_approval(&mut self, response: &Value) -> bool {
        if let Some(at) = self
            .native_approvals
            .iter()
            .position(|(id, _)| id == &response["id"])
        {
            self.native_approvals.swap_remove(at);
            true
        } else {
            false
        }
    }

    fn cancel_approvals(&mut self) {
        for (_, pending) in self.native_approvals.drain(..) {
            pending.abort();
        }
    }

    /// Handles one line of the server.
    pub fn step(&mut self, message: &Value) -> Step {
        let id = message.get("id").filter(|i| !i.is_null());
        match (message["method"].as_str(), id) {
            (Some(method), Some(id)) => Step {
                write: vec![answer(method, id)],
                events: Vec::new(),
            },
            (Some(method), None) => self.notification(method, &message["params"]),
            (None, Some(id)) if id == RATE_LIMITS => Step {
                events: rate_limit_events(&message["result"]),
                ..Step::default()
            },
            (None, Some(id)) => self.response(id.as_u64(), message),
            (None, None) => Step::default(),
        }
    }

    fn response(&mut self, id: Option<u64>, message: &Value) -> Step {
        let mut step = Step::default();
        let error = message.get("error").filter(|e| !e.is_null());
        if self.interrupt.as_ref().is_some_and(|(i, _)| Some(*i) == id) {
            // An acknowledgement alone does not end the turn. On refusal,
            // the runner must stop the process itself.
            if error.is_some() {
                self.finished = true;
            }
            return step;
        }
        if let Some(m) = self
            .unread
            .iter_mut()
            .find(|m| m.request.is_some() && m.request == id && id != Some(self.turn_request))
        {
            if error.is_some() {
                // Nothing was taken: the turn is over, or a version without
                // `turn/steer`. It goes into the next turn.
                m.request = None;
                if let Turn::Running(id) = &self.turn {
                    self.turn = Turn::Ending(id.clone());
                }
            }
            return step;
        }
        if let Some(e) = error {
            // Late refusals of a message that has moved on are not failures.
            if id.is_some_and(|i| i <= THREAD || i == self.turn_request) {
                self.finished = true;
                self.turn = Turn::Idle;
                let reason = e["message"].as_str().unwrap_or("codex refused the request");
                step.events.push(failed(reason));
            }
            return step;
        }
        match id {
            Some(INITIALIZE) => {
                step.write
                    .push(line(&json!({ "method": "initialized", "params": {} })));
                let mut params = std::mem::take(&mut self.launch.thread);
                let method = if let Some(thread) = &self.launch.resume {
                    params.insert("threadId".into(), json!(thread));
                    params.insert("excludeTurns".into(), json!(true));
                    "thread/resume"
                } else {
                    "thread/start"
                };
                step.write
                    .push(request(THREAD, method, &Value::Object(params)));
            }
            Some(THREAD) => {
                let thread = message["result"]["thread"]["id"].as_str().unwrap_or("");
                self.thread = Some(thread.to_owned());
                step.events
                    .push(json!({ "type": "thread.started", "thread_id": thread }));
                let input = std::mem::take(&mut self.launch.input);
                step.write.push(self.start_turn(&input, None));
                step.write.push(line(
                    &json!({ "id": RATE_LIMITS, "method": "account/rateLimits/read" }),
                ));
            }
            Some(i) if i == self.turn_request => {
                step.write = self.running(&message["result"]["turn"]);
            }
            _ => {}
        }
        step
    }

    /// Both the reply to `turn/start` and `turn/started` name the turn.
    fn running(&mut self, turn: &Value) -> Vec<String> {
        match turn["id"].as_str() {
            Some(id) if self.turn == Turn::Starting => {
                self.turn = Turn::Running(id.to_owned());
                self.send_unread()
            }
            _ => Vec::new(),
        }
    }

    fn notification(&mut self, method: &str, params: &Value) -> Step {
        let mut step = Step::default();
        // Other threads (a sub-agent's) are not this run's conversation.
        if params["threadId"].is_string() && params["threadId"].as_str() != self.thread.as_deref() {
            return step;
        }
        match method {
            "account/rateLimits/updated" => step.events = rate_limit_events(params),
            "turn/started" => {
                if self.stale_turn(&params["turn"]) {
                    return step;
                }
                step.events.push(json!({ "type": "turn.started" }));
                // The message a turn starts with is read by definition; older
                // versions may not name it in the item.
                if let Some(at) = self
                    .unread
                    .iter()
                    .position(|m| m.request == Some(self.turn_request))
                    && let Some(m) = self.unread.remove(at)
                {
                    step.events.push(json!({ "type": STEER_READ, "id": m.id }));
                }
                step.write = self.running(&params["turn"]);
            }
            "thread/tokenUsage/updated" => {
                let usage = &params["tokenUsage"];
                let own = match &self.turn {
                    Turn::Running(id) | Turn::Ending(id) => params["turnId"].as_str() == Some(id),
                    // A resumed thread first reports what it used before.
                    Turn::Starting | Turn::Idle => false,
                };
                if own {
                    // A turn's first report already counts its first request.
                    self.used_before
                        .get_or_insert_with(|| difference(&usage["total"], &usage["last"]));
                    self.used = Some(usage["total"].clone());
                } else {
                    self.used_before = Some(usage["total"].clone());
                }
            }
            "item/started" | "item/completed" => self.item_event(method, params, &mut step),
            "serverRequest/resolved" => {
                if let Some(at) = self
                    .native_approvals
                    .iter()
                    .position(|(id, _)| id == &params["requestId"])
                {
                    let (_, pending) = self.native_approvals.swap_remove(at);
                    pending.abort();
                }
            }
            "warning" => step.events.push(json!({ "type": "item.completed", "item": {
                "type": "error", "severity": "warning", "message": params["message"] } })),
            "turn/completed" => self.complete_turn(&params["turn"], &mut step),
            _ => {}
        }
        step
    }

    fn item_event(&mut self, method: &str, params: &Value, step: &mut Step) {
        let item = &params["item"];
        if item["type"] == "fileChange"
            && matches!(&self.turn, Turn::Running(active) if params["turnId"].as_str() == Some(active))
            && let Some(id) = item["id"].as_str()
        {
            if method == "item/started" {
                let paths: Vec<&str> = item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|change| change["path"].as_str())
                    .collect();
                if !paths.is_empty() && paths.iter().all(|p| !p.contains("[REDACTED_CREDENTIAL]")) {
                    self.file_changes.insert(id.to_owned(), json!(paths));
                }
            } else {
                self.file_changes.remove(id);
            }
        }
        if item["type"] == "userMessage" {
            if let Some(at) = item["clientId"]
                .as_str()
                .and_then(|id| self.unread.iter().position(|m| m.id == id))
                && let Some(m) = self.unread.remove(at)
            {
                step.events.push(json!({ "type": STEER_READ, "id": m.id }));
            }
        } else if let Some(item) = exec_item(item) {
            let kind = method.replace('/', ".");
            step.events.push(json!({ "type": kind, "item": item }));
        }
    }

    fn complete_turn(&mut self, turn: &Value, step: &mut Step) {
        if let Some((_, interrupted)) = &self.interrupt {
            if turn["id"].as_str() == Some(interrupted.as_str()) {
                self.turn = Turn::Idle;
                self.finished = true;
                // Keep captured usage and leave unread steers with the worker.
                step.events.push(self.turn_completed());
            }
            return;
        }
        if self.stale_turn(turn) {
            return;
        }
        self.last_completed = turn["id"].as_str().map(str::to_owned);
        self.file_changes.clear();
        self.cancel_approvals();
        self.turn = Turn::Idle;
        self.finished = true;
        match turn["status"].as_str() {
            Some("completed") => {
                for m in &mut self.unread {
                    m.request = None;
                }
                step.events.push(self.turn_completed());
                step.write = self.send_unread();
            }
            status => {
                let reason = turn["error"]["message"].as_str().map_or_else(
                    || format!("codex turn {}", status.unwrap_or("failed")),
                    str::to_owned,
                );
                step.events.push(failed(&reason));
            }
        }
    }

    fn stale_turn(&self, turn: &Value) -> bool {
        turn["id"].as_str().is_some_and(|id| {
            self.last_completed.as_deref() == Some(id)
                || matches!(&self.turn, Turn::Running(active) | Turn::Ending(active) if active != id)
        })
    }

    /// `turn.completed` with the tokens of this turn alone.
    fn turn_completed(&mut self) -> Value {
        let mut event = json!({ "type": "turn.completed" });
        if let (Some(before), Some(now)) = (&self.used_before, self.used.take()) {
            let used = difference(&now, before);
            event["usage"] = json!({
                "input_tokens": used["inputTokens"],
                "cached_input_tokens": used["cachedInputTokens"],
                "output_tokens": used["outputTokens"],
            });
            self.used_before = Some(now);
        }
        event
    }
}

fn rate_limit_events(report: &Value) -> Vec<Value> {
    let mut buckets: Vec<&Value> = report["rateLimitsByLimitId"]
        .as_object()
        .into_iter()
        .flat_map(Map::values)
        .collect();
    if !buckets
        .iter()
        .any(|bucket| bucket["limitId"] == report["rateLimits"]["limitId"])
    {
        buckets.push(&report["rateLimits"]);
    }
    buckets
        .into_iter()
        .filter(|bucket| bucket["primary"].is_object() || bucket["secondary"].is_object())
        .map(|bucket| json!({ "type": "rate_limits.updated", "rate_limits": bucket }))
        .collect()
}

pub(super) struct NativeApproval {
    id: Value,
    tool: &'static str,
    args: Value,
}

impl NativeApproval {
    pub(super) fn request(&self) -> Value {
        json!({
            "request_id": self.id,
            "request": { "tool_name": self.tool, "input": self.args },
            "codexNativeApproval": true
        })
    }

    pub(super) fn reply(self, answer: Option<Value>) -> Value {
        let allowed =
            answer.is_some_and(|answer| answer["response"]["response"]["behavior"] == "allow");
        let decision = if allowed { "accept" } else { "decline" };
        json!({ "id": self.id, "result": { "decision": decision } })
    }
}

/// Decline unsupported requests so they cannot hold a turn open.
fn answer(method: &str, id: &Value) -> String {
    line(&match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({ "id": id, "result": { "decision": "decline" } })
        }
        "item/permissions/requestApproval" => {
            json!({ "id": id, "result": { "permissions": {}, "scope": "turn" } })
        }
        "mcpServer/elicitation/request" => {
            json!({ "id": id, "result": { "action": "cancel", "content": null } })
        }
        _ => json!({ "id": id, "error": { "code": -32601,
            "message": format!("Octipus does not answer {method}") } }),
    })
}

/// `a - b` for the token counters both have.
fn difference(a: &Value, b: &Value) -> Value {
    let n = |v: &Value, k: &str| v[k].as_i64().unwrap_or(0);
    ["inputTokens", "cachedInputTokens", "outputTokens"]
        .into_iter()
        .map(|k| (k.to_owned(), json!((n(a, k) - n(b, k)).max(0))))
        .collect::<Map<_, _>>()
        .into()
}

/// An app-server item as `codex exec --json` writes it; `None` for kinds the
/// parser has no use for.
fn exec_item(item: &Value) -> Option<Value> {
    let status = match item["status"].as_str() {
        Some("inProgress") => json!("in_progress"),
        _ => item["status"].clone(),
    };
    let mut out = match item["type"].as_str()? {
        "agentMessage" => json!({ "type": "agent_message", "text": item["text"] }),
        "reasoning" => {
            let summary: Vec<&str> = item["summary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            json!({ "type": "reasoning", "text": summary.join("\n\n") })
        }
        "commandExecution" => json!({ "type": "command_execution", "command": item["command"],
            "aggregated_output": item["aggregatedOutput"], "exit_code": item["exitCode"], "status": status }),
        "fileChange" => {
            let changes: Vec<Value> = item["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| json!({ "path": c["path"], "kind": c["kind"]["type"] }))
                .collect();
            json!({ "type": "file_change", "changes": changes, "status": status })
        }
        "mcpToolCall" => {
            json!({ "type": "mcp_tool_call", "server": item["server"], "tool": item["tool"],
            "arguments": item["arguments"], "result": item["result"], "error": item["error"], "status": status })
        }
        "webSearch" => json!({ "type": "web_search", "query": item["query"] }),
        _ => return None,
    };
    out["id"] = item["id"].clone();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server's messages of a recording made with Codex 0.180.0.
    fn recorded(json: &str) -> Vec<Value> {
        serde_json::from_str::<Vec<Value>>(json)
            .unwrap()
            .into_iter()
            .filter(|e| e["dir"] == "in")
            .map(|e| e["message"].clone())
            .collect()
    }

    fn sent(lines: &[String]) -> Vec<Value> {
        lines
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn kinds(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|e| {
                let kind = e["type"].as_str().unwrap();
                e["item"]["type"]
                    .as_str()
                    .map_or_else(|| kind.to_owned(), |item| format!("{kind} {item}"))
            })
            .collect()
    }

    fn turn(id: &str, status: &str) -> Value {
        json!({ "method": "turn/completed", "params": { "threadId": "th", "turn": { "id": id, "status": status } } })
    }

    /// A run whose first turn `t1` is going (request ids 1 to 3 are used).
    fn running() -> CodexApp {
        let mut app = CodexApp::new(CodexLaunch::default());
        app.step(&json!({ "id": 1, "result": {} }));
        app.step(&json!({ "id": 2, "result": { "thread": { "id": "th" } } }));
        app.step(&json!({ "id": 3, "result": { "turn": { "id": "t1" } } }));
        app
    }

    #[test]
    fn a_recorded_steer_is_read_in_the_same_turn() {
        let mut app = CodexApp::new(CodexLaunch {
            input: vec![text_input("SLEEP please")],
            ..CodexLaunch::default()
        });
        let (mut events, mut writes) = (Vec::new(), Vec::new());
        for m in recorded(include_str!(
            "../../tests/fixtures/codex-app-server/steer.json"
        )) {
            let step = app.step(&m);
            writes.extend(step.write);
            events.extend(step.events);
            if m["method"] == "item/started" && m["params"]["item"]["type"] == "commandExecution" {
                writes.extend(app.steer("octi-1", "STEER now"));
            }
            if app.finished() {
                break;
            }
        }
        assert_eq!(
            kinds(&events),
            [
                "thread.started",
                "item.completed error",
                "turn.started",
                "item.started command_execution",
                "item.completed command_execution",
                STEER_READ,
                "item.started agent_message",
                "item.completed agent_message",
                "turn.completed",
            ]
        );
        assert_eq!(events[4]["item"]["aggregated_output"], "slept\n");
        assert_eq!(events[4]["item"]["exit_code"], 0);
        // Two model requests of 100 (40 cached) in, 10 out.
        assert_eq!(
            events[8]["usage"],
            json!({ "input_tokens": 200, "cached_input_tokens": 80, "output_tokens": 20 })
        );
        let writes = sent(&writes);
        assert_eq!(writes.last().unwrap()["method"], "turn/steer");
        assert_eq!(writes.last().unwrap()["id"], 4);
        assert!(app.unread.is_empty());
    }

    #[test]
    fn a_recorded_resume_counts_only_its_own_tokens_and_declines_approvals() {
        let mut app = CodexApp::new(CodexLaunch {
            resume: Some("old".into()),
            ..CodexLaunch::default()
        });
        let (mut events, mut writes) = (Vec::new(), Vec::new());
        for m in recorded(include_str!(
            "../../tests/fixtures/codex-app-server/resume.json"
        )) {
            let step = app.step(&m);
            writes.extend(step.write);
            events.extend(step.events);
            if app.finished() {
                break;
            }
        }
        let done = events.last().unwrap();
        assert_eq!(done["type"], "turn.completed");
        assert_eq!(done["usage"]["input_tokens"], 200, "{done}");
        let writes = sent(&writes);
        assert_eq!(writes[1]["method"], "thread/resume");
        assert_eq!(
            writes[1]["params"],
            json!({ "threadId": "old", "excludeTurns": true })
        );
        assert!(
            writes
                .iter()
                .any(|w| w["id"] == 0 && w["result"]["decision"] == "decline")
        );
    }

    #[test]
    fn an_interrupt_acknowledgement_does_not_finish_or_retry_the_turn() {
        let mut app = running();
        app.steer("unread", "keep this");
        let interrupt: Value = serde_json::from_str(&app.interrupt().unwrap()).unwrap();
        assert_eq!(interrupt["method"], "turn/interrupt");
        assert_eq!(
            interrupt["params"],
            json!({ "threadId": "th", "turnId": "t1" })
        );

        let ack = app.step(&json!({ "id": interrupt["id"], "result": {} }));
        assert!(ack.events.is_empty());
        assert!(!app.finished());
        assert!(app.step(&turn("other", "interrupted")).events.is_empty());
        let done = app.step(&turn("t1", "interrupted"));
        assert!(app.finished());
        assert_eq!(kinds(&done.events), ["turn.completed"]);
        assert!(done.write.is_empty());
        assert_eq!(app.unread.front().unwrap().id, "unread");
    }

    #[test]
    fn codex_account_rate_limits_are_read_without_blocking_the_turn() {
        let mut app = CodexApp::new(CodexLaunch::default());
        let launched = app.step(&json!({ "id": 2, "result": { "thread": { "id": "th" } } }));
        let sent = sent(&launched.write);
        assert_eq!(sent[0]["method"], "turn/start");
        assert_eq!(sent[1]["method"], "account/rateLimits/read");
        let primary = json!({ "usedPercent": 100, "resetsAt": 2_050_000_000 });
        let result = app.step(&json!({ "id": RATE_LIMITS, "result": {
            "rateLimits": { "limitId": "codex", "primary": primary },
            "rateLimitsByLimitId": { "codex": { "limitId": "codex", "primary": primary } }
        } }));
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0]["rate_limits"]["primary"], primary);
        assert_eq!(
            app.step(&json!({ "id": RATE_LIMITS, "error": { "code": -32600 } })),
            Step::default()
        );
        assert!(!app.finished());
    }

    #[test]
    fn codex_native_approval_is_once_and_only_in_its_active_turn() {
        let mut app = CodexApp::new(CodexLaunch {
            thread: Map::from_iter([("approvalPolicy".into(), json!("on-request"))]),
            ..CodexLaunch::default()
        });
        app.step(&json!({ "id": 1, "result": {} }));
        app.step(&json!({ "id": 2, "result": { "thread": { "id": "th" } } }));
        app.step(&json!({ "id": 3, "result": { "turn": { "id": "t1" } } }));
        let mut request = json!({ "id": "permit", "method": "item/commandExecution/requestApproval",
            "params": { "threadId": "th", "turnId": "t1", "command": "printf hello",
                        "cwd": "/workspace", "availableDecisions": ["accept", "decline"] }
        });
        let (approval, _) = app.take_approval(&request).unwrap();
        assert_eq!(
            approval.request()["request"]["input"]["command"],
            "printf hello"
        );
        let response = approval.reply(Some(
            json!({ "response": { "response": { "behavior": "allow" } } }),
        ));
        assert_eq!(response["result"]["decision"], "accept");
        assert!(app.finish_approval(&response));
        assert!(!app.finish_approval(&response));

        request["params"]["turnId"] = json!("t0");
        assert!(app.take_approval(&request).is_none());
        request["params"]["turnId"] = json!("t1");
        request["params"]["networkApprovalContext"] =
            json!({ "host": "example.test", "protocol": "https" });
        assert!(app.take_approval(&request).is_none());
        request["params"]["networkApprovalContext"] = Value::Null;
        let (approval, registration) = app.take_approval(&request).unwrap();
        app.step(&turn("t1", "completed"));
        assert!(registration.handle().is_aborted());
        assert!(!app.finish_approval(&approval.reply(None)));
    }

    #[test]
    fn codex_ignores_duplicate_turn_notifications_during_the_steer_followup() {
        let mut app = running();
        app.steer("one", "next");
        app.step(&turn("t1", "completed"));
        assert_eq!(app.step(&turn("t1", "completed")), Step::default());
        let stale_start = json!({ "method": "turn/started", "params": {
            "threadId": "th", "turn": { "id": "t1" }
        } });
        assert_eq!(app.step(&stale_start), Step::default());
        assert_eq!(app.unread.len(), 1);
    }

    #[test]
    fn messages_wait_until_the_turn_has_an_id() {
        let mut app = CodexApp::new(CodexLaunch::default());
        assert!(app.steer("a", "early").is_empty());
        app.step(&json!({ "id": 1, "result": {} }));
        app.step(&json!({ "id": 2, "result": { "thread": { "id": "th" } } }));
        let out = sent(
            &app.step(&json!({ "id": 3, "result": { "turn": { "id": "t1" } } }))
                .write,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["params"]["clientUserMessageId"], "a");
    }

    #[test]
    fn an_accepted_message_that_was_never_read_starts_the_next_turn() {
        let mut app = running();
        app.steer("a", "one");
        app.steer("b", "two");
        app.step(&json!({ "id": 4, "result": { "turnId": "t1" } }));
        app.step(&json!({ "id": 5, "result": { "turnId": "t1" } }));
        let step = app.step(&turn("t1", "completed"));
        assert_eq!(kinds(&step.events), ["turn.completed"]);
        assert!(!app.finished());
        let next = sent(&step.write);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["method"], "turn/start");
        assert_eq!(next[0]["params"]["clientUserMessageId"], "a");
        // The second follows as soon as that turn has an id.
        let id = next[0]["id"].clone();
        let step = app.step(&json!({ "id": id, "result": { "turn": { "id": "t2" } } }));
        assert_eq!(sent(&step.write)[0]["params"]["clientUserMessageId"], "b");
    }

    /// A version that takes `turn/steer` but names no message in its items.
    #[test]
    fn a_codex_without_receipts_does_not_loop() {
        let mut app = running();
        app.steer("a", "one");
        app.step(&json!({ "id": 4, "result": {} }));
        let next = sent(&app.step(&turn("t1", "completed")).write);
        app.step(&json!({ "id": next[0]["id"], "result": { "turn": { "id": "t2" } } }));
        let started = app.step(
            &json!({ "method": "turn/started", "params": { "threadId": "th", "turn": { "id": "t2" } } }),
        );
        assert_eq!(kinds(&started.events), ["turn.started", STEER_READ]);
        let step = app.step(&turn("t2", "completed"));
        assert!(step.write.is_empty(), "{step:?}");
        assert!(app.finished());
    }

    #[test]
    fn failures_end_the_run_with_their_reason() {
        let mut app = CodexApp::new(CodexLaunch::default());
        app.step(&json!({ "id": 1, "result": {} }));
        let gone = "no rollout found for thread id x";
        let step = app.step(&json!({ "id": 2, "error": { "code": -32600, "message": gone } }));
        assert_eq!(step.events, [failed(gone)]);
        assert!(app.finished());

        let mut app = running();
        app.steer("a", "unread");
        let mut end = turn("t1", "failed");
        end["params"]["turn"]["error"] = json!({ "message": "You’ve hit your usage limit." });
        let step = app.step(&end);
        assert_eq!(step.events, [failed("You’ve hit your usage limit.")]);
        assert!(step.write.is_empty(), "nothing new starts: {step:?}");
    }

    #[test]
    fn a_rate_limit_update_reaches_the_parser() {
        let limits = json!({ "limitId": "codex", "primary": { "usedPercent": 12 } });
        let step = running().step(
            &json!({ "method": "account/rateLimits/updated", "params": { "rateLimits": limits } }),
        );
        assert_eq!(
            step.events,
            [json!({ "type": "rate_limits.updated", "rate_limits": limits })]
        );
        assert!(step.write.is_empty());
    }

    #[test]
    fn other_threads_and_unknown_requests_do_not_disturb_the_run() {
        let mut app = running();
        let step = app.step(
            &json!({ "method": "turn/completed", "params": { "threadId": "sub",
            "turn": { "id": "x", "status": "completed" } } }),
        );
        assert_eq!(step, Step::default());
        assert!(!app.finished());
        let step = app.step(&json!({ "id": "q", "method": "item/tool/call", "params": {} }));
        assert_eq!(sent(&step.write)[0]["error"]["code"], -32601);
    }

    #[test]
    fn a_patch_and_a_bridge_call_keep_what_the_parser_reads() {
        let patch = exec_item(
            &json!({ "type": "fileChange", "id": "p", "status": "completed",
            "changes": [{ "path": "a.txt", "kind": { "type": "add" }, "diff": "" }] }),
        );
        assert_eq!(
            patch.unwrap(),
            json!({ "type": "file_change", "id": "p", "status": "completed",
                "changes": [{ "path": "a.txt", "kind": "add" }] })
        );
        let call = exec_item(
            &json!({ "type": "mcpToolCall", "id": "c", "server": "octipus_run_1",
            "tool": "notes", "status": "inProgress", "arguments": { "a": 1 } }),
        )
        .unwrap();
        assert_eq!(
            (&call["server"], &call["tool"]),
            (&json!("octipus_run_1"), &json!("notes"))
        );
        assert_eq!(call["status"], "in_progress");
    }
}
