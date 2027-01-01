//! `CLIOutputParser` (src/core/cli-adapters.ts): turns one vendor CLI's
//! streamed JSON events into Octipus agent events and worker callbacks.
//!
//! Ported vendors: Claude Code (and the Claude-binary vendors and Grok Build,
//! which share its stream-json), Codex CLI (`exec --json`), Antigravity
//! (`agy` stream-json), Muse Code (`muse serve`, MSP) and Mistral Vibe
//! (buffered, [`CliOutputParser::post_parse_buffered_events`]). Every emission and callback is recorded, in order,
//! as a [`CliSignal`]; the worker drains them after each [`CliOutputParser::parse`].
//!
//! Event contract (consumed by the web chat and the TUI gateway adapter):
//! `cli_tool_use { id, toolName, title?, args }`,
//! `cli_tool_result { id, toolName, args?, output, exitCode?, isError }`,
//! `file_change { action, path (absolute), content?, oldContent?, diff? }`.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use octipus_models::js::{number, stringify, trim};
use serde_json::{Map, Value, json};

use super::command::{
    detect_file_change_from_command, detect_tool_from_command, js_prefix, redacted_command,
    title_from_command,
};
use crate::diff::compute_line_diff;

/// One parser emission (`emitFn(type, data)`) or worker callback, in the
/// order Node raised them.
#[derive(Debug, Clone, PartialEq)]
pub enum CliSignal {
    /// An agent event: `kind` is `action`, `thought`, `error` or `observation`.
    Emit { kind: &'static str, data: Value },
    /// `onContext({ model?, usedTokens?, contextWindow?, source })`.
    Context(Value),
    /// `onCommentary(text)`: public text that preceded further work.
    Commentary(String),
    /// `onTurn()`: a model turn started.
    Turn,
    /// `onToolCall()`: a tool invocation was observed.
    ToolCall,
    /// `onTokenUsage({ input, output, total, cacheRead?, cacheCreation? })`, deltas.
    TokenUsage(Value),
    /// `onTurnCount(n)`: Claude's authoritative `num_turns`.
    TurnCount(Value),
    /// `onRunError(reason)`: the CLI reported the run failed.
    RunError(String),
    /// `onVendorSession(id)`: the vendor's session/thread id (`None`: undefined).
    VendorSession(Option<Value>),
    /// `onSessionInit()`: the vendor opened (or reopened) its session.
    SessionInit,
    /// `onVendorReply()`: the vendor answered this run's prompt.
    VendorReply,
    /// `onAllowance({ usedPercent, resetsAt? })`: the vendor's subscription
    /// allowance (Muse Code, Claude Code); `resetsAt` as `JSON.stringify` prints a `Date`.
    Allowance(Value),
    /// Plan-usage windows the vendor reported (Claude Code, Codex):
    /// `[{ window, label, usedPercent?, resetsAt? }]`. Rust only.
    PlanUsage(Vec<Value>),
}

impl CliSignal {
    /// The signal as the parity trace records it.
    #[must_use]
    pub fn to_trace(&self) -> Value {
        let cb = |name: &str, arg: Option<Value>| match arg {
            Some(arg) => json!({ "cb": name, "arg": arg }),
            None => json!({ "cb": name }),
        };
        match self {
            // Confirmed work-product evidence is an internal Rust runtime
            // marker, separate from the vendor display-event contract.
            Self::Emit { kind, data } => {
                let mut data = data.clone();
                if let Some(fields) = data.as_object_mut() {
                    fields.remove("fileChangeApplied");
                }
                json!({ "emit": kind, "data": data })
            }
            Self::Context(v) => cb("onContext", Some(v.clone())),
            Self::Commentary(t) => cb("onCommentary", Some(Value::String(t.clone()))),
            Self::Turn => cb("onTurn", None),
            Self::ToolCall => cb("onToolCall", None),
            Self::TokenUsage(v) => cb("onTokenUsage", Some(v.clone())),
            Self::TurnCount(v) => cb("onTurnCount", Some(v.clone())),
            Self::RunError(r) => cb("onRunError", Some(Value::String(r.clone()))),
            Self::VendorSession(v) => cb("onVendorSession", v.clone()),
            Self::SessionInit => cb("onSessionInit", None),
            Self::VendorReply => cb("onVendorReply", None),
            Self::Allowance(v) => cb("onAllowance", Some(v.clone())),
            Self::PlanUsage(v) => cb("onPlanUsage", Some(Value::Array(v.clone()))),
        }
    }
}

/// Text a parsed event adds to the answer; `replace` resets what came before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedText {
    pub text: String,
    pub replace: bool,
}

impl ParsedText {
    fn replace(text: String) -> Self {
        Self {
            text,
            replace: true,
        }
    }
}

/// A JSON object built like a JavaScript literal whose `undefined` members
/// `JSON.stringify` drops.
fn obj<const N: usize>(members: [(&str, Option<Value>); N]) -> Value {
    Value::Object(
        members
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k.to_owned(), v)))
            .collect::<Map<_, _>>(),
    )
}

/// `value` as a member: absent (`undefined`) stays absent, JSON `null` stays `null`.
fn raw(v: &Value, key: &str) -> Option<Value> {
    v.get(key).cloned()
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// JavaScript truthiness of a member.
pub(crate) fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// A truthy string member (`(x || '') as string`), else `""`.
fn str_or_empty<'a>(v: &'a Value, key: &str) -> &'a str {
    str_of(v, key).unwrap_or("")
}

/// `(x || 0) as number` for a numeric member.
fn num(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

/// `count(v)`: a finite non-negative number, else 0.
fn count(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f >= 0.0)
        .unwrap_or(0.0)
}

/// JavaScript's `String(v)` for the values a stream carries.
fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(v @ Value::Number(_)) => stringify(v),
        Some(Value::Array(a)) => a
            .iter()
            .map(|e| match e {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// An `Array.join('')` element: `null`/`undefined` are empty.
fn join_part(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        other => js_string(other),
    }
}

fn content_blocks(message: Option<&Value>) -> &[Value] {
    message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Node's `path.resolve(base, p)` for a POSIX path.
pub(crate) fn resolve_path(base: &Path, p: &str) -> String {
    let joined = if p.starts_with('/') {
        PathBuf::from(p)
    } else {
        base.join(p)
    };
    let mut out = PathBuf::from("/");
    for part in joined.components() {
        match part {
            Component::Normal(s) => out.push(s),
            Component::ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out.to_string_lossy().into_owned()
}

/// `agyUsage` (src/core/agy-cli-protocol.ts): AGY input already includes
/// cache hits; thinking is a subset of output.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgyUsage {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub available: bool,
}

#[must_use]
pub fn agy_usage(raw: Option<&Value>) -> AgyUsage {
    let get = |k: &str| raw.filter(|r| r.is_object()).and_then(|r| r.get(k));
    let input = count(get("input_tokens"));
    let valid = |v: Option<&Value>| {
        v.and_then(Value::as_f64)
            .is_some_and(|f| f.is_finite() && f >= 0.0)
    };
    AgyUsage {
        input,
        output: count(get("output_tokens")),
        cache_read: input.min(count(get("cache_read_tokens"))),
        available: valid(get("input_tokens")) && valid(get("output_tokens")),
    }
}

/// `isCodexHookTrustWarning`: Codex's startup advisory sent as an error event.
#[must_use]
pub fn is_codex_hook_trust_warning(message: &str) -> bool {
    let m = trim(message).to_lowercase();
    let m = m.strip_prefix("warning:").map_or(m.as_str(), |r| {
        r.trim_start_matches(octipus_models::js::js_space)
    });
    let m = m.strip_prefix('`').unwrap_or(m);
    let Some(rest) = m.strip_prefix("--dangerously-bypass-hook-trust") else {
        return false;
    };
    let rest = rest.strip_prefix('`').unwrap_or(rest);
    rest == " is enabled. enabled hooks may run without review for this invocation."
}

/// Native Claude command tools; Codex counts its `command_execution` events.
const CLI_COMMAND_TOOLS: [&str; 2] = ["Bash", "shell"];
/// Claude tools whose `run_in_background` work dies with the process.
const CLAUDE_BACKGROUND_TOOLS: [&str; 3] = ["Agent", "Task", "Bash"];

#[derive(Debug, Default, Clone, Copy)]
struct ClaudeMessageUsage {
    fresh_input: f64,
    cache_read: f64,
    cache_creation: f64,
    output: f64,
}

/// Deterministic side-effect tally of a CLI run (`SideEffectCounters`).
#[derive(Debug, Default, Clone)]
struct Counters {
    commands_run: u64,
    tool_errors: u64,
    files_changed: u64,
    by_name: Map<String, Value>,
    /// The latest tool call, and the file changes each call announced: they
    /// are known from its input, and taken back when it fails.
    tool_id: String,
    files_by_tool: HashMap<String, u64>,
}

type BridgedFn = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// `CLIOutputParser`.
pub struct CliOutputParser {
    workspace_cwd: PathBuf,
    is_bridged_tool: Option<BridgedFn>,
    signals: Vec<CliSignal>,
    pending_commentary: Option<(String, String)>,
    published_commentary: HashSet<String>,
    tool_names_by_id: HashMap<String, Option<String>>,
    started_item_ids: HashSet<String>,
    seen_claude_message_ids: HashSet<String>,
    reported_tokens: f64,
    reported_input: f64,
    reported_output: f64,
    reported_cache_read: f64,
    reported_cache_creation: f64,
    counters: Counters,
    claude_usage_by_message: HashMap<String, ClaudeMessageUsage>,
    stream_recognized: bool,
    /// Open background work, in insertion order (a JavaScript `Map`).
    open_background: Vec<(String, String)>,
    background_task_ids: HashMap<String, String>,
    agy_step_usage_available: bool,
    /// The CLI those events are of, for its errors.
    agy_name: &'static str,
    agy_done_steps: HashSet<String>,
    agy_model_steps: HashSet<String>,
    agy_response_text: HashMap<String, String>,
    muse_open_tools: HashSet<String>,
    muse_replied: bool,
    /// The agent message being streamed: `(itemId, text so far)`.
    muse_turn: Option<(String, String)>,
}

impl CliOutputParser {
    /// A parser resolving `file_change` paths against `workspace_cwd`.
    #[must_use]
    pub fn new(workspace_cwd: impl Into<PathBuf>) -> Self {
        Self {
            workspace_cwd: workspace_cwd.into(),
            is_bridged_tool: None,
            signals: Vec::new(),
            pending_commentary: None,
            published_commentary: HashSet::new(),
            tool_names_by_id: HashMap::new(),
            started_item_ids: HashSet::new(),
            seen_claude_message_ids: HashSet::new(),
            reported_tokens: 0.0,
            reported_input: 0.0,
            reported_output: 0.0,
            reported_cache_read: 0.0,
            reported_cache_creation: 0.0,
            counters: Counters::default(),
            claude_usage_by_message: HashMap::new(),
            stream_recognized: false,
            open_background: Vec::new(),
            background_task_ids: HashMap::new(),
            agy_step_usage_available: false,
            agy_name: "Antigravity",
            agy_done_steps: HashSet::new(),
            agy_model_steps: HashSet::new(),
            agy_response_text: HashMap::new(),
            muse_open_tools: HashSet::new(),
            muse_replied: false,
            muse_turn: None,
        }
    }

    /// `isBridgedTool`: bridge calls are tallied by the native executor.
    #[must_use]
    pub fn with_bridged_tools(mut self, f: impl Fn(&str) -> bool + Send + Sync + 'static) -> Self {
        self.is_bridged_tool = Some(Box::new(f));
        self
    }

    /// The signals raised since the last drain, in order.
    pub fn drain_signals(&mut self) -> Vec<CliSignal> {
        std::mem::take(&mut self.signals)
    }

    /// Background tasks the CLI started and never reported finished.
    #[must_use]
    pub fn open_background_tasks(&self) -> Vec<String> {
        self.open_background
            .iter()
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// `getSideEffectCounters()`, as the receipt JSON; `None` when the stream
    /// shape was never recognized (a wrong zero is worse than no evidence).
    #[must_use]
    pub fn side_effect_counters(&self) -> Option<Value> {
        if !self.stream_recognized {
            return None;
        }
        let tool_calls: f64 = self
            .counters
            .by_name
            .values()
            .filter_map(Value::as_f64)
            .sum();
        Some(json!({
            "toolCalls": number(tool_calls),
            "filesChanged": self.counters.files_changed,
            "commandsRun": self.counters.commands_run,
            "approvalsRequired": 0,
            "approvalsDenied": 0,
            "autoApproved": 0,
            "permissionDenials": 0,
            "toolErrors": self.counters.tool_errors,
            "byName": self.counters.by_name,
        }))
    }

    fn signal(&mut self, s: CliSignal) {
        self.signals.push(s);
    }

    fn run_error(&mut self, reason: impl Into<String>) {
        self.signal(CliSignal::RunError(reason.into()));
    }

    fn remember_commentary(&mut self, id: &str, text: &str) {
        if self.published_commentary.contains(id) {
            return;
        }
        if self
            .pending_commentary
            .as_ref()
            .is_some_and(|(p, _)| p != id)
        {
            self.flush_commentary();
        }
        if !trim(text).is_empty() && !self.published_commentary.contains(id) {
            self.pending_commentary = Some((id.to_owned(), text.to_owned()));
        }
    }

    fn flush_commentary(&mut self) {
        let Some((id, text)) = self.pending_commentary.take() else {
            return;
        };
        if self.published_commentary.insert(id) {
            self.signal(CliSignal::Commentary(text));
        }
    }

    /// The single emission chokepoint: maintains the side-effect tally.
    fn emit(&mut self, kind: &'static str, data: Value) {
        let tool_name = data.get("toolName").and_then(Value::as_str);
        let bridged = tool_name
            .filter(|n| !n.is_empty())
            .is_some_and(|n| self.is_bridged_tool.as_ref().is_some_and(|f| f(n)));
        let id = data.get("id").and_then(Value::as_str).unwrap_or_default();
        if !bridged {
            match data.get("type").and_then(Value::as_str) {
                Some("cli_tool_use") => {
                    id.clone_into(&mut self.counters.tool_id);
                    let name = tool_name.unwrap_or("");
                    if truthy(data.get("commandExecution")) || CLI_COMMAND_TOOLS.contains(&name) {
                        self.counters.commands_run += 1;
                    }
                    let key = if name.is_empty() { "tool" } else { name };
                    let n = self
                        .counters
                        .by_name
                        .get(key)
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    self.counters
                        .by_name
                        .insert(key.to_owned(), number(n + 1.0));
                }
                Some("cli_tool_result") if truthy(data.get("isError")) => {
                    self.counters.tool_errors += 1;
                    self.counters.files_changed -=
                        self.counters.files_by_tool.remove(id).unwrap_or(0);
                }
                Some("file_change") => {
                    self.counters.files_changed += 1;
                    let call = self.counters.tool_id.clone();
                    *self.counters.files_by_tool.entry(call).or_default() += 1;
                }
                _ => {}
            }
        }
        self.signal(CliSignal::Emit { kind, data });
    }

    fn emit_file_change(
        &mut self,
        action: &str,
        path: &str,
        content: Option<Value>,
        old_content: Option<Value>,
        diff: Option<Value>,
    ) {
        let path = resolve_path(&self.workspace_cwd, path);
        self.emit(
            "action",
            obj([
                ("type", Some(json!("file_change"))),
                ("action", Some(json!(action))),
                ("path", Some(json!(path))),
                ("content", content),
                ("oldContent", old_content),
                ("diff", diff),
            ]),
        );
    }

    /// Process one streamed event of CLI `tool_name` (the adapter key).
    pub fn parse(&mut self, event: &Value, tool_name: &str) -> Option<ParsedText> {
        match tool_name {
            // Copilot's ACP events arrive in the same shape (`AcpClient`).
            "Antigravity" | "Copilot" => {
                self.stream_recognized = true;
                self.agy_name = if tool_name == "Copilot" {
                    "Copilot"
                } else {
                    "Antigravity"
                };
                self.parse_agy(event)
            }
            "Claude Code" | "Grok Build" => {
                self.stream_recognized = true;
                self.parse_claude(event, tool_name)
            }
            "Codex CLI" => {
                self.stream_recognized = true;
                self.parse_codex(event)
            }
            "Muse Code" => {
                self.stream_recognized = true;
                self.parse_muse(event)
            }
            _ => None,
        }
    }

    // ---- Muse Code (`muse serve`, MSP / JSON-RPC 2.0) ------------------------

    fn muse_fail(&mut self, reason: String) {
        self.emit("error", json!({ "error": reason }));
        self.run_error(reason);
    }

    fn muse_replied(&mut self) {
        if !self.muse_replied {
            self.muse_replied = true;
            self.signal(CliSignal::VendorReply);
        }
    }

    fn muse_start_tool(&mut self, item_id: &str, item: &Value) {
        self.muse_replied();
        self.flush_commentary();
        self.signal(CliSignal::ToolCall);
        self.muse_open_tools.insert(item_id.to_owned());
        self.emit(
            "action",
            obj([
                ("type", Some(json!("cli_tool_use"))),
                ("id", (!item_id.is_empty()).then(|| json!(item_id))),
                ("toolName", Some(json!(muse_tool_name(item)))),
            ]),
        );
    }

    /// A muse run has no native tools (`prepareMuseHome`): every tool is a bridge tool.
    #[allow(clippy::too_many_lines)] // one method per arm, as Node's switch
    fn parse_muse(&mut self, event: &Value) -> Option<ParsedText> {
        if let Some(error) = event.get("error").filter(|e| truthy(Some(e))) {
            let data = error.get("data");
            let kind: Vec<String> = [
                data.and_then(|d| d.get("kind")),
                data.and_then(|d| d.get("reason")),
            ]
            .into_iter()
            .filter(|v| truthy(*v))
            .map(js_string)
            .collect();
            let kind = if kind.is_empty() {
                "error".into()
            } else {
                kind.join(": ")
            };
            let message = match error.get("message") {
                None | Some(Value::Null) => "unknown error".into(),
                m => js_string(m),
            };
            self.muse_fail(format!("Muse Code refused the run ({kind}): {message}"));
            return None;
        }
        let method = str_of(event, "method")?;
        if event.get("id").is_some() {
            self.muse_fail(format!(
                "Muse Code asked for {method}, which an Octipus run does not answer"
            ));
            return None;
        }
        let empty = json!({});
        let params = event
            .get("params")
            .filter(|p| !p.is_null())
            .unwrap_or(&empty);
        let item = params
            .get("item")
            .filter(|p| !p.is_null())
            .unwrap_or(&empty);
        let item_id = str_of(item, "itemId").unwrap_or("").to_owned();
        match method {
            "turn/started" => self.signal(CliSignal::SessionInit),
            "turn/modelAttemptStarted" => self.signal(CliSignal::Turn),
            "item/started" => match str_of(item, "kind") {
                Some("toolCall") => self.muse_start_tool(&item_id, item),
                Some("agentMessage") => self.muse_turn = Some((item_id, String::new())),
                _ => {}
            },
            "item/delta" => {
                let field = match params.get("field") {
                    None | Some(Value::Null) => Some("text"),
                    Some(f) => f.as_str(),
                };
                let delta = str_of(params, "delta")?;
                let (id, text) = self.muse_turn.as_ref()?;
                if params.get("itemId") != Some(&json!(id)) || field != Some("text") {
                    return None;
                }
                let first = text.is_empty();
                let (id, text) = (id.clone(), format!("{text}{delta}"));
                self.muse_replied();
                self.muse_turn = Some((id.clone(), text.clone()));
                self.remember_commentary(&id, &text);
                return Some(ParsedText {
                    text: delta.to_owned(),
                    replace: first,
                });
            }
            "item/completed" => match str_of(item, "kind") {
                Some("toolCall") => {
                    // A call muse refused before it ran completes without a start.
                    if !self.muse_open_tools.contains(&item_id) {
                        self.muse_start_tool(&item_id, item);
                    }
                    self.muse_open_tools.remove(&item_id);
                    let output = ["visibleOutput", "failureReason", "status"]
                        .iter()
                        .find_map(|k| item.get(*k).filter(|v| !v.is_null()))
                        .map_or_else(String::new, |v| js_string(Some(v)));
                    self.emit(
                        "action",
                        obj([
                            ("type", Some(json!("cli_tool_result"))),
                            ("id", (!item_id.is_empty()).then(|| json!(item_id))),
                            ("toolName", Some(json!(muse_tool_name(item)))),
                            ("output", Some(json!(js_prefix(&output, 2000)))),
                            (
                                "isError",
                                Some(json!(item.get("status") != Some(&json!("completed")))),
                            ),
                        ]),
                    );
                }
                Some("agentMessage") => {
                    let text = str_of(item, "text").filter(|t| !t.is_empty())?.to_owned();
                    self.muse_replied();
                    self.muse_turn = Some((item_id.clone(), text.clone()));
                    self.remember_commentary(&item_id, &text);
                    return Some(ParsedText::replace(text));
                }
                _ => {}
            },
            "session/contextUsage" => {
                let finite = |k: &str| {
                    params
                        .get(k)
                        .and_then(Value::as_f64)
                        .filter(|f| f.is_finite())
                };
                if let Some(used) = finite("usedTokens").filter(|u| *u >= 0.0) {
                    self.signal(CliSignal::Context(obj([
                        ("usedTokens", Some(number(used))),
                        (
                            "contextWindow",
                            finite("windowTokens").filter(|w| *w > 0.0).map(number),
                        ),
                        ("source", Some(json!("CLI context event"))),
                    ])));
                }
            }
            "session/tokenUsage" => {
                let raw = params.get("usage").filter(|u| truthy(Some(u)))?;
                let n = |k: &str| raw.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                let (input, cache_read, output) =
                    muse_usage(n("inputTokens"), n("cachedTokens"), n("outputTokens"));
                let total = input + output;
                self.emit(
                    "thought",
                    json!({ "status": "completed", "stats": { "totalTokens": number(total),
                        "inputTokens": number(input), "outputTokens": number(output), "cacheRead": number(cache_read) } }),
                );
                self.reported_tokens += total;
                self.signal(CliSignal::TokenUsage(json!({ "input": number(input),
                    "output": number(output), "total": number(total), "cacheRead": number(cache_read) })));
            }
            "usage/changed" => {
                if let Some(a) = muse_allowance(params) {
                    self.signal(CliSignal::Allowance(a));
                }
            }
            "turn/completed" if params.get("terminal") != Some(&json!("completed")) => {
                let error = params.get("error");
                if let Some(quota) = error
                    .and_then(|e| e.get("quota"))
                    .filter(|q| truthy(Some(q)))
                {
                    self.signal(CliSignal::Allowance(obj([
                        ("usedPercent", Some(json!(100))),
                        (
                            "resetsAt",
                            quota.get("resetsAtMs").and_then(Value::as_f64).map(js_date),
                        ),
                    ])));
                }
                let or = |v: Option<&Value>, d: &str| {
                    match v {
                        None | Some(Value::Null) => None,
                        some => Some(js_string(some)),
                    }
                    .unwrap_or_else(|| d.to_owned())
                };
                let terminal = or(params.get("terminal"), "failed");
                let message = match error.and_then(|e| e.get("message")) {
                    None | Some(Value::Null) => or(params.get("reason"), "unknown reason"),
                    m => js_string(m),
                };
                self.muse_fail(format!("Muse Code run {terminal}: {message}"));
            }
            _ => {}
        }
        None
    }

    /// `postParseBufferedEvents`: tool events from a buffered CLI's whole
    /// stdout (vibe's JSON message array; Antigravity's plain text summary).
    pub fn post_parse_buffered_events(&mut self, tool_name: &str, raw_stdout: &str) {
        if tool_name == "Antigravity" {
            let summary = js_prefix(trim(raw_stdout), 500).to_owned();
            if !summary.is_empty() {
                self.emit(
                    "thought",
                    json!({ "status": "completed", "summary": summary }),
                );
            }
            return;
        }
        if tool_name != "Mistral Vibe" {
            return;
        }
        let Ok(Value::Array(messages)) = serde_json::from_str::<Value>(raw_stdout) else {
            return;
        };
        for msg in &messages {
            let role = msg.get("role");
            if role == Some(&json!("assistant"))
                && let Some(Value::Array(calls)) = msg.get("tool_calls")
            {
                for tc in calls {
                    let func = tc.get("function");
                    let name = [func.and_then(|f| f.get("name")), tc.get("name")]
                        .into_iter()
                        .find(|v| truthy(*v))
                        .flatten()
                        .cloned()
                        .unwrap_or_else(|| json!("tool"));
                    let id = tc.get("id").filter(|v| truthy(Some(v)));
                    if let Some(id) = id {
                        self.tool_names_by_id
                            .insert(js_string(Some(id)), Some(js_string(Some(&name))));
                    }
                    let args = match func
                        .and_then(|f| f.get("arguments"))
                        .filter(|a| !a.is_null())
                    {
                        Some(a) => Some(a),
                        None => tc.get("arguments"),
                    }
                    .cloned()
                    .map(|a| match &a {
                        Value::String(s) => {
                            serde_json::from_str(s).map_or(a, octipus_models::js::normalize)
                        }
                        _ => a,
                    });
                    self.signal(CliSignal::ToolCall);
                    self.emit(
                        "action",
                        obj([
                            ("type", Some(json!("cli_tool_use"))),
                            ("id", id.cloned()),
                            ("toolName", Some(name)),
                            ("args", args),
                        ]),
                    );
                }
            }
            if role == Some(&json!("tool")) {
                let id = msg.get("tool_call_id").filter(|v| truthy(Some(v)));
                let key = id.map_or_else(String::new, |v| js_string(Some(v)));
                let output = str_of(msg, "content").map_or("", |c| js_prefix(c, 2000));
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_result"))),
                        ("id", id.cloned()),
                        ("toolName", Some(self.tool_name_of(&key, "tool"))),
                        ("output", Some(json!(output))),
                        ("isError", Some(json!(false))),
                    ]),
                );
            }
        }
    }

    // ---- Antigravity -------------------------------------------------------

    fn parse_agy(&mut self, event: &Value) -> Option<ParsedText> {
        match str_of(event, "event") {
            Some("init") => {
                if let Some(id) = str_of(event, "conversation_id") {
                    self.signal(CliSignal::VendorSession(Some(json!(id))));
                }
                self.signal(CliSignal::SessionInit);
                self.emit(
                    "thought",
                    obj([
                        ("status", Some(json!("running"))),
                        ("vendorSessionId", raw(event, "conversation_id")),
                    ]),
                );
                None
            }
            Some("step_update") => self.parse_agy_step(event.get("step_update")),
            Some("result") => self.parse_agy_result(event.get("result")),
            _ => None,
        }
    }

    fn parse_agy_step(&mut self, step: Option<&Value>) -> Option<ParsedText> {
        let Some(step) =
            step.filter(|s| truthy(Some(s)) && s.get("step_index").is_some_and(Value::is_number))
        else {
            self.run_error(format!(
                "{} emitted a step without a stable index",
                self.agy_name
            ));
            return None;
        };
        let id = format!(
            "agy-{}-{}",
            js_string(step.get("conversation_id")),
            js_string(step.get("step_index"))
        );
        let done = str_of(step, "state") == Some("DONE");
        let first_done = done && self.agy_done_steps.insert(id.clone());
        let step_type = str_of(step, "step_type");
        if step_type == Some("agent_response") {
            self.signal(CliSignal::VendorReply);
            if self.agy_model_steps.insert(id.clone()) {
                self.signal(CliSignal::Turn);
            }
        }
        if first_done && truthy(step.get("usage")) {
            self.report_agy_usage(step.get("usage"), false);
        }
        if step_type == Some("tool") {
            self.flush_commentary();
            let info = step.get("tool_info");
            let parameters = info.and_then(|i| i.get("parameters"));
            let name = match (
                str_of(step, "tool_name"),
                parameters.and_then(|p| str_of(p, "ServerName")),
                parameters.and_then(|p| str_of(p, "ToolName")),
            ) {
                (Some("call_mcp_tool"), Some("octipus"), Some(tool)) => format!("octipus.{tool}"),
                (Some(name), ..) if name.starts_with(super::args::AGY_BRIDGED_PREFIX) => {
                    format!("octipus.{}", &name[super::args::AGY_BRIDGED_PREFIX.len()..])
                }
                _ => match step.get("tool_name") {
                    None | Some(Value::Null) => "tool".into(),
                    other => js_string(other),
                },
            };
            if self.started_item_ids.insert(id.clone()) {
                self.signal(CliSignal::ToolCall);
                let args = parameters
                    .and_then(|p| p.get("Arguments"))
                    .filter(|a| !a.is_null())
                    .or(parameters)
                    .cloned();
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_use"))),
                        ("id", Some(json!(id))),
                        ("toolName", Some(json!(name))),
                        ("args", args),
                    ]),
                );
            }
            if first_done {
                let output = match info.and_then(|i| i.get("output")) {
                    Some(Value::String(s)) => s.clone(),
                    None | Some(Value::Null) => "\"\"".into(),
                    Some(other) => stringify(other),
                };
                let is_error = truthy(info.and_then(|i| i.get("error")))
                    || info.and_then(|i| i.get("is_error")) == Some(&Value::Bool(true));
                self.emit(
                    "action",
                    json!({ "type": "cli_tool_result", "id": id, "toolName": name,
                        "output": js_prefix(&output, 2000), "isError": is_error }),
                );
            }
        }
        if step_type == Some("agent_response")
            && let Some(delta) = str_of(step, "text_delta")
        {
            let text = self.agy_response_text.get(&id).cloned().unwrap_or_default() + delta;
            self.agy_response_text.insert(id.clone(), text.clone());
            self.remember_commentary(&id, &text);
            return Some(ParsedText {
                text: delta.to_owned(),
                replace: false,
            });
        }
        None
    }

    fn parse_agy_result(&mut self, result: Option<&Value>) -> Option<ParsedText> {
        let Some(result) = result.filter(|r| truthy(Some(r))) else {
            self.run_error(format!("{} emitted an invalid result", self.agy_name));
            return None;
        };
        let aggregate = agy_usage(result.get("usage"));
        let resumed = result
            .get("num_turns")
            .and_then(Value::as_f64)
            .is_some_and(|n| n > 1.0);
        let monotonic = !resumed
            && aggregate.available
            && aggregate.input >= self.reported_input
            && aggregate.output >= self.reported_output
            && aggregate.cache_read >= self.reported_cache_read;
        let usage = if monotonic {
            aggregate
        } else {
            AgyUsage {
                input: self.reported_input,
                output: self.reported_output,
                cache_read: self.reported_cache_read,
                available: self.agy_step_usage_available,
            }
        };
        if monotonic {
            self.report_agy_usage(result.get("usage"), true);
        }
        let failed = str_of(result, "status") != Some("SUCCESS");
        #[allow(clippy::cast_precision_loss)] // a step count
        let num_turns = self.agy_model_steps.len() as f64;
        self.emit(
            "thought",
            obj([
                (
                    "status",
                    Some(json!(if failed { "failed" } else { "completed" })),
                ),
                ("vendorSessionId", raw(result, "conversation_id")),
                (
                    "stats",
                    Some(obj([
                        ("inputTokens", Some(number(usage.input))),
                        ("outputTokens", Some(number(usage.output))),
                        ("totalTokens", Some(number(usage.input + usage.output))),
                        ("cacheRead", Some(number(usage.cache_read))),
                        ("usageAvailable", Some(json!(usage.available))),
                        ("usageIncomplete", Some(json!(!monotonic))),
                        ("numTurns", Some(number(num_turns))),
                        ("vendorConversationTurns", raw(result, "num_turns")),
                    ])),
                ),
            ]),
        );
        if failed {
            let detail = match str_of(result, "error") {
                Some(e) => redacted_command(e),
                None => match result.get("status") {
                    None | Some(Value::Null) => "unknown status".into(),
                    other => js_string(other),
                },
            };
            self.run_error(format!("{} failed: {detail}", self.agy_name));
        }
        str_of(result, "response").map(|r| ParsedText::replace(r.to_owned()))
    }

    fn report_agy_usage(&mut self, raw_usage: Option<&Value>, aggregate: bool) {
        let usage = agy_usage(raw_usage);
        if !usage.available {
            return;
        }
        self.agy_step_usage_available = true;
        let (input, output, cache_read) = if aggregate {
            (
                (usage.input - self.reported_input).max(0.0),
                (usage.output - self.reported_output).max(0.0),
                (usage.cache_read - self.reported_cache_read).max(0.0),
            )
        } else {
            (usage.input, usage.output, usage.cache_read)
        };
        self.reported_input += input;
        self.reported_output += output;
        self.reported_cache_read += cache_read;
        self.reported_tokens += input + output;
        if input + output > 0.0 {
            self.signal(CliSignal::TokenUsage(json!({
                "input": number(input), "output": number(output),
                "total": number(input + output), "cacheRead": number(cache_read),
            })));
        }
    }

    // ---- Claude Code / Grok Build ------------------------------------------

    fn parse_claude(&mut self, event: &Value, vendor: &str) -> Option<ParsedText> {
        match str_of(event, "type") {
            Some("system") => {
                self.parse_claude_system(event);
                None
            }
            Some("assistant") => self.parse_claude_assistant(event),
            Some("user") => {
                for block in content_blocks(event.get("message")) {
                    if str_of(block, "type") != Some("tool_result") {
                        continue;
                    }
                    let id = str_or_empty(block, "tool_use_id").to_owned();
                    let is_error = block.get("is_error") == Some(&Value::Bool(true));
                    if is_error {
                        self.open_background.retain(|(k, _)| *k != id);
                    }
                    let tool_name = self.tool_name_of(&id, "tool");
                    let output = claude_tool_result_text(block.get("content"));
                    self.emit(
                        "action",
                        obj([
                            ("type", Some(json!("cli_tool_result"))),
                            ("id", (!id.is_empty()).then(|| json!(id))),
                            ("toolName", Some(tool_name)),
                            ("output", Some(json!(js_prefix(&output, 2000)))),
                            ("isError", Some(json!(is_error))),
                        ]),
                    );
                }
                None
            }
            Some("result") => self.parse_claude_result(event, vendor),
            Some("rate_limit_event") => {
                if let Some(info) = event.get("rate_limit_info") {
                    if let Some(a) = claude_allowance(info) {
                        self.signal(CliSignal::Allowance(a));
                    }
                    let windows = claude_windows(info);
                    if !windows.is_empty() {
                        self.signal(CliSignal::PlanUsage(windows));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// `toolNamesById.get(id) || fallback`.
    fn tool_name_of(&self, id: &str, fallback: &str) -> Value {
        match self.tool_names_by_id.get(id) {
            Some(Some(name)) if !name.is_empty() => json!(name),
            _ => json!(fallback),
        }
    }

    fn parse_claude_system(&mut self, event: &Value) {
        let subtype = str_of(event, "subtype");
        if subtype == Some("init") {
            if let Some(model) = str_of(event, "model") {
                self.signal(CliSignal::Context(
                    json!({ "model": model, "source": "CLI initialization" }),
                ));
            }
            self.emit(
                "thought",
                obj([
                    ("status", Some(json!("running"))),
                    ("vendorSessionId", raw(event, "session_id")),
                ]),
            );
            self.signal(CliSignal::SessionInit);
        }
        if subtype == Some("task_started")
            && truthy(event.get("tool_use_id"))
            && truthy(event.get("task_id"))
        {
            self.background_task_ids.insert(
                js_string(event.get("task_id")),
                js_string(event.get("tool_use_id")),
            );
        }
        if subtype == Some("task_notification") {
            let id = match event.get("tool_use_id") {
                None | Some(Value::Null) => self
                    .background_task_ids
                    .get(&js_string(event.get("task_id")))
                    .cloned(),
                other => Some(js_string(other)),
            };
            if let Some(id) = id.filter(|i| !i.is_empty()) {
                self.open_background.retain(|(k, _)| *k != id);
            }
        }
    }

    fn parse_claude_assistant(&mut self, event: &Value) -> Option<ParsedText> {
        self.signal(CliSignal::VendorReply);
        let message = event.get("message");
        if let Some(model) = message.and_then(|m| str_of(m, "model")) {
            self.signal(CliSignal::Context(
                json!({ "model": model, "source": "CLI request" }),
            ));
        }
        let content = content_blocks(message);
        let message_id = message.and_then(|m| str_of(m, "id")).map(str::to_owned);
        let public_text: String = content
            .iter()
            .filter(|b| str_of(b, "type") == Some("text"))
            .map(|b| join_part(b.get("text")))
            .collect();
        let commentary_id = message_id.clone().unwrap_or_else(|| {
            format!(
                "claude-{}-{public_text}",
                self.seen_claude_message_ids.len()
            )
        });
        self.remember_commentary(&commentary_id, &public_text);
        if content
            .iter()
            .any(|b| str_of(b, "type") == Some("tool_use"))
        {
            self.flush_commentary();
        }
        match message_id.as_deref().filter(|id| !id.is_empty()) {
            Some(id) if self.seen_claude_message_ids.contains(id) => {}
            Some(id) => {
                self.seen_claude_message_ids.insert(id.to_owned());
                self.signal(CliSignal::Turn);
            }
            None => self.signal(CliSignal::Turn),
        }
        for block in content {
            if str_of(block, "type") != Some("tool_use") {
                continue;
            }
            let id = str_or_empty(block, "id").to_owned();
            let tool_name = str_of(block, "name").map(str::to_owned);
            if !id.is_empty() && self.tool_names_by_id.contains_key(&id) {
                continue;
            }
            self.signal(CliSignal::ToolCall);
            if !id.is_empty() {
                self.tool_names_by_id.insert(id.clone(), tool_name.clone());
            }
            let empty = Value::Object(Map::new());
            let input = block
                .get("input")
                .filter(|i| truthy(Some(i)))
                .unwrap_or(&empty);
            let name = tool_name.as_deref().unwrap_or("");
            if !id.is_empty()
                && input.get("run_in_background") == Some(&Value::Bool(true))
                && CLAUDE_BACKGROUND_TOOLS.contains(&name)
            {
                let what = [input.get("description"), input.get("command")]
                    .into_iter()
                    .find(|v| truthy(*v))
                    .map_or_else(|| id.clone(), js_string);
                let description = format!("{name}: {}", js_prefix(&what, 120));
                match self.open_background.iter_mut().find(|(k, _)| *k == id) {
                    Some(entry) => entry.1 = description,
                    None => self.open_background.push((id.clone(), description)),
                }
            }
            self.emit(
                "action",
                obj([
                    ("type", Some(json!("cli_tool_use"))),
                    ("id", (!id.is_empty()).then(|| json!(id))),
                    ("toolName", tool_name.clone().map(Value::String)),
                    ("args", raw(block, "input")),
                ]),
            );
            let input = input.clone();
            self.emit_claude_file_changes(name, &input);
        }
        self.report_claude_usage(message.and_then(|m| m.get("usage")), message_id.as_deref());
        (!public_text.is_empty()).then(|| ParsedText::replace(public_text))
    }

    #[allow(clippy::too_many_lines)] // one event shape, as Node
    fn parse_claude_result(&mut self, event: &Value, vendor: &str) -> Option<ParsedText> {
        let result = str_or_empty(event, "result").to_owned();
        let vendor_errors = event
            .get("errors")
            .and_then(Value::as_array)
            .map(|errors| {
                errors
                    .iter()
                    .filter_map(Value::as_str)
                    .map(redacted_command)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let subtype = str_of(event, "subtype");
        let is_error = event.get("is_error") == Some(&Value::Bool(true))
            || subtype.is_some_and(|s| s.starts_with("error"));
        let num_turns = raw(event, "num_turns");
        let usage = event.get("usage").filter(|u| truthy(Some(u)));
        let model_usage = event.get("modelUsage");
        let single = match model_usage {
            Some(Value::Object(m)) if m.len() == 1 => m.values().next(),
            Some(Value::Array(a)) if a.len() == 1 => a.first(),
            _ => None,
        };
        if let Some(window) = single
            .and_then(|i| i.get("contextWindow"))
            .and_then(Value::as_f64)
            .filter(|w| w.is_finite() && *w > 0.0)
        {
            self.signal(CliSignal::Context(
                json!({ "contextWindow": number(window), "source": "CLI model window" }),
            ));
        }
        let field = |k| num(usage.and_then(|u| u.get(k)));
        let (input, output) = (field("input_tokens"), field("output_tokens"));
        let (cache_read, cache_creation) = (
            field("cache_read_input_tokens"),
            field("cache_creation_input_tokens"),
        );
        let total = input + output + cache_read + cache_creation;
        if let Some(n) = num_turns.as_ref().filter(|n| n.is_number()) {
            self.signal(CliSignal::TurnCount(n.clone()));
        }
        self.emit(
            "thought",
            obj([
                (
                    "status",
                    Some(json!(if is_error { "failed" } else { "completed" })),
                ),
                ("vendorSessionId", raw(event, "session_id")),
                (
                    "stats",
                    Some(obj([
                        ("totalTokens", Some(number(total))),
                        ("inputTokens", Some(number(input))),
                        ("outputTokens", Some(number(output))),
                        ("cacheRead", Some(number(cache_read))),
                        ("cacheCreation", Some(number(cache_creation))),
                        ("durationMs", raw(event, "duration_ms")),
                        ("numTurns", num_turns.clone()),
                        ("totalCostUsd", raw(event, "total_cost_usd")),
                    ])),
                ),
            ]),
        );
        // Final reconciliation: only what per-message usage did not report.
        let delta = (total - self.reported_tokens).max(0.0);
        if delta > 0.0 {
            self.reported_tokens += delta;
            let input_delta = (input + cache_read + cache_creation - self.reported_input).max(0.0);
            let output_delta = (output - self.reported_output).max(0.0);
            let read_delta = (cache_read - self.reported_cache_read).max(0.0);
            let creation_delta = (cache_creation - self.reported_cache_creation).max(0.0);
            self.reported_input += input_delta;
            self.reported_output += output_delta;
            self.reported_cache_read += read_delta;
            self.reported_cache_creation += creation_delta;
            self.signal(CliSignal::TokenUsage(json!({
                "input": number(input_delta), "output": number(output_delta), "total": number(delta),
                "cacheRead": number(read_delta), "cacheCreation": number(creation_delta),
            })));
        }
        if is_error {
            let reason = match subtype {
                Some("error_max_turns") => format!(
                    "{vendor} hit the max-turns limit{}",
                    match &num_turns {
                        None | Some(Value::Null) => String::new(),
                        n => format!(" ({} turns)", js_string(n.as_ref())),
                    }
                ),
                Some("error_during_execution") => format!("{vendor} failed during execution"),
                Some(s) if !s.is_empty() => format!("{vendor} reported an error ({s})"),
                _ => format!("{vendor} reported an error"),
            };
            let diagnostics = [result.as_str(), vendor_errors.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            self.run_error(if diagnostics.is_empty() {
                reason
            } else {
                format!(
                    "{reason}: {}",
                    js_prefix(&redacted_command(&diagnostics), 16_000)
                )
            });
        }
        (!result.is_empty()).then(|| ParsedText::replace(result))
    }

    fn emit_claude_file_changes(&mut self, tool_name: &str, input: &Value) {
        let file_path = ["file_path", "path", "notebook_path"]
            .into_iter()
            .map(|k| input.get(k))
            .find(|v| truthy(*v))
            .map(js_string);
        let diff_json = |before: &str, after: &str| {
            let d = compute_line_diff(before, after);
            json!({ "patch": d.patch, "added": d.added, "removed": d.removed })
        };
        let text = |k: &str| match input.get(k) {
            None | Some(Value::Null) => String::new(),
            other => js_string(other),
        };
        match (tool_name, file_path) {
            ("Write", Some(path)) => {
                let content = input.get("content").cloned();
                let diff = str_of(input, "content")
                    .filter(|c| !c.is_empty())
                    .map(|c| diff_json("", c));
                self.emit_file_change("write", &path, content, None, diff);
            }
            ("Edit", Some(path)) => {
                let (old, new) = (text("old_string"), text("new_string"));
                let diff = diff_json(&old, &new);
                self.emit_file_change(
                    "edit",
                    &path,
                    Some(json!(new)),
                    Some(json!(old)),
                    Some(diff),
                );
            }
            ("MultiEdit", Some(path)) => {
                let edits = input
                    .get("edits")
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice);
                let join = |k: &str| {
                    edits
                        .iter()
                        .map(|e| match e.get(k) {
                            None | Some(Value::Null) => String::new(),
                            other => js_string(other),
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                let (old, new) = (join("old_string"), join("new_string"));
                let diff = diff_json(&old, &new);
                self.emit_file_change(
                    "edit",
                    &path,
                    Some(json!(new)),
                    Some(json!(old)),
                    Some(diff),
                );
            }
            ("NotebookEdit", Some(path)) => {
                self.emit_file_change("edit", &path, input.get("new_source").cloned(), None, None);
            }
            ("Bash", _) => {
                if let Some((action, path)) = str_of(input, "command")
                    .filter(|c| !c.is_empty())
                    .and_then(detect_file_change_from_command)
                {
                    self.emit_file_change(action, &path, None, None, None);
                }
            }
            _ => {}
        }
    }

    /// Per-assistant-message usage deltas (a message can be re-emitted).
    fn report_claude_usage(&mut self, usage: Option<&Value>, message_id: Option<&str>) {
        let Some(usage) = usage.filter(|u| truthy(Some(u))) else {
            return;
        };
        let now = ClaudeMessageUsage {
            fresh_input: num(usage.get("input_tokens")),
            cache_read: num(usage.get("cache_read_input_tokens")),
            cache_creation: num(usage.get("cache_creation_input_tokens")),
            output: num(usage.get("output_tokens")),
        };
        let input = now.fresh_input + now.cache_read + now.cache_creation;
        if input.is_finite() && input > 0.0 {
            self.signal(CliSignal::Context(
                json!({ "usedTokens": number(input), "source": "CLI latest request input" }),
            ));
        }
        let message_id = message_id.filter(|id| !id.is_empty());
        let previous = message_id
            .and_then(|id| self.claude_usage_by_message.get(id))
            .copied()
            .unwrap_or_default();
        let fresh_delta = (now.fresh_input - previous.fresh_input).max(0.0);
        let read_delta = (now.cache_read - previous.cache_read).max(0.0);
        let creation_delta = (now.cache_creation - previous.cache_creation).max(0.0);
        let output_delta = (now.output - previous.output).max(0.0);
        if let Some(id) = message_id {
            self.claude_usage_by_message.insert(
                id.to_owned(),
                ClaudeMessageUsage {
                    fresh_input: now.fresh_input.max(previous.fresh_input),
                    cache_read: now.cache_read.max(previous.cache_read),
                    cache_creation: now.cache_creation.max(previous.cache_creation),
                    output: now.output.max(previous.output),
                },
            );
        }
        let input_delta = fresh_delta + read_delta + creation_delta;
        let total = input_delta + output_delta;
        if total <= 0.0 {
            return;
        }
        self.reported_tokens += total;
        self.reported_input += input_delta;
        self.reported_output += output_delta;
        self.reported_cache_read += read_delta;
        self.reported_cache_creation += creation_delta;
        self.signal(CliSignal::TokenUsage(json!({
            "input": number(input_delta), "output": number(output_delta), "total": number(total),
            "cacheRead": number(read_delta), "cacheCreation": number(creation_delta),
        })));
    }

    // ---- Codex CLI ----------------------------------------------------------

    fn parse_codex(&mut self, event: &Value) -> Option<ParsedText> {
        let kind = str_of(event, "type").unwrap_or("");
        let item = event.get("item").filter(|i| truthy(Some(i)));
        if item.is_some() && kind.starts_with("item.") {
            self.signal(CliSignal::VendorReply);
        }
        match kind {
            "thread.started" => {
                self.signal(CliSignal::VendorSession(raw(event, "thread_id")));
                self.emit(
                    "thought",
                    obj([
                        ("status", Some(json!("running"))),
                        ("vendorSessionId", raw(event, "thread_id")),
                    ]),
                );
                None
            }
            "turn.started" => {
                self.signal(CliSignal::Turn);
                None
            }
            // Reported by the app-server (`CodexApp`).
            "rate_limits.updated" => {
                let windows = event
                    .get("rate_limits")
                    .map_or_else(Vec::new, codex_windows);
                if !windows.is_empty() {
                    self.signal(CliSignal::PlanUsage(windows));
                }
                None
            }
            "item.started" => {
                if let Some(item) = item {
                    self.emit_codex_item_start(item);
                }
                None
            }
            "item.completed" => item.and_then(|item| self.codex_item_completed(item)),
            "turn.completed" => {
                if let Some(usage) = event.get("usage").filter(|u| truthy(Some(u))) {
                    // `cached_input_tokens` is a subset of `input_tokens` (foldCacheCounters).
                    let cached = count(usage.get("cached_input_tokens"));
                    let input = count(usage.get("input_tokens")).max(cached);
                    let output = num(usage.get("output_tokens"));
                    let total = input + output;
                    self.emit(
                        "thought",
                        json!({ "status": "completed", "stats": {
                            "totalTokens": number(total), "inputTokens": number(input),
                            "outputTokens": number(output), "cacheRead": number(cached) } }),
                    );
                    self.reported_tokens += total;
                    self.signal(CliSignal::TokenUsage(json!({
                        "input": number(input), "output": number(output),
                        "total": number(total), "cacheRead": number(cached),
                    })));
                }
                None
            }
            "turn.failed" => {
                let message = event
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .filter(|m| truthy(Some(m)))
                    .map_or_else(|| "codex turn failed".into(), |m| js_string(Some(m)));
                self.emit("error", json!({ "error": message }));
                self.emit("thought", json!({ "status": "failed", "error": message }));
                self.run_error(message);
                None
            }
            "error" => {
                self.codex_error(event.get("message"));
                None
            }
            _ => None,
        }
    }

    fn codex_error(&mut self, message: Option<&Value>) {
        let message = message
            .filter(|m| truthy(Some(m)))
            .map_or_else(|| "codex reported an error".into(), |m| js_string(Some(m)));
        if is_codex_hook_trust_warning(&message) {
            self.emit("observation", json!({ "warning": message }));
            return;
        }
        self.emit("error", json!({ "error": message }));
        self.run_error(message);
    }

    #[allow(clippy::too_many_lines)] // one arm per codex item type
    fn codex_item_completed(&mut self, item: &Value) -> Option<ParsedText> {
        let item_type = str_of(item, "type").unwrap_or("");
        let item_id = str_or_empty(item, "id").to_owned();
        let id = (!item_id.is_empty()).then(|| json!(item_id));
        match item_type {
            "agent_message" => {
                let text = str_or_empty(item, "text").to_owned();
                let key = if item_id.is_empty() {
                    format!("codex-{text}")
                } else {
                    item_id.clone()
                };
                self.remember_commentary(&key, &text);
                return (!text.is_empty()).then(|| ParsedText::replace(text));
            }
            "reasoning" => {
                let text = str_or_empty(item, "text");
                if !text.is_empty() {
                    self.emit("thought", json!({ "text": js_prefix(text, 2000) }));
                }
                return None;
            }
            _ => {}
        }
        if !self.started_item_ids.contains(&item_id) {
            self.emit_codex_item_start(item);
        }
        match item_type {
            "command_execution" => {
                let output = str_or_empty(item, "aggregated_output");
                let exit_code = raw(item, "exit_code");
                let is_error = exit_code
                    .as_ref()
                    .and_then(Value::as_f64)
                    .is_some_and(|c| c != 0.0);
                let tool_name = match self.tool_names_by_id.get(&item_id) {
                    Some(Some(n)) if !n.is_empty() => n.clone(),
                    _ => detect_tool_from_command(str_or_empty(item, "command")),
                };
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_result"))),
                        ("id", id),
                        ("toolName", Some(json!(tool_name))),
                        ("args", Some(obj([("command", raw(item, "command"))]))),
                        ("output", Some(json!(js_prefix(output, 2000)))),
                        ("exitCode", exit_code),
                        ("isError", Some(json!(is_error))),
                    ]),
                );
            }
            "file_change" => {
                self.counters.tool_id.clone_from(&item_id);
                let changes = item
                    .get("changes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for change in &changes {
                    let Some(path) = change.get("path").filter(|p| truthy(Some(p))) else {
                        continue;
                    };
                    let action = match str_of(change, "kind") {
                        Some("add") => "write",
                        Some("delete") => "delete",
                        _ => "edit",
                    };
                    if str_of(item, "status") == Some("completed") {
                        let path = resolve_path(&self.workspace_cwd, &js_string(Some(path)));
                        self.emit("action", json!({"type": "file_change", "action": action, "path": path, "fileChangeApplied": true}));
                    } else {
                        self.emit_file_change(action, &js_string(Some(path)), None, None, None);
                    }
                }
                let nullish = |v: Option<&Value>, d: &str| match v {
                    None | Some(Value::Null) => d.to_owned(),
                    other => js_string(other),
                };
                let output = changes
                    .iter()
                    .map(|c| {
                        format!(
                            "{} {}",
                            nullish(c.get("kind"), "edit"),
                            nullish(c.get("path"), "")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_result"))),
                        ("id", id),
                        ("toolName", Some(json!("apply_patch"))),
                        ("output", Some(json!(output))),
                        (
                            "isError",
                            Some(json!(str_of(item, "status") == Some("failed"))),
                        ),
                    ]),
                );
            }
            "mcp_tool_call" => {
                let failed = str_of(item, "status") == Some("failed");
                let output = match str_of(item, "result") {
                    Some(r) => js_prefix(r, 2000).to_owned(),
                    None if failed => "failed".into(),
                    None => "ok".into(),
                };
                let tool_name = match self.tool_names_by_id.get(&item_id) {
                    Some(Some(n)) if !n.is_empty() => n.clone(),
                    _ => codex_mcp_tool_name(item),
                };
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_result"))),
                        ("id", id),
                        ("toolName", Some(json!(tool_name))),
                        ("output", Some(json!(output))),
                        ("isError", Some(json!(failed))),
                    ]),
                );
            }
            "web_search" => self.emit(
                "action",
                obj([
                    ("type", Some(json!("cli_tool_result"))),
                    ("id", id),
                    ("toolName", Some(json!("web_search"))),
                    ("args", Some(obj([("query", raw(item, "query"))]))),
                    ("output", Some(json!(""))),
                    ("isError", Some(json!(false))),
                ]),
            ),
            // Codex also reports its own notes here, such as an unknown key in
            // config.toml; the run goes on.
            "error" if str_of(item, "severity") == Some("warning") => {
                self.emit("observation", json!({ "warning": item.get("message") }));
            }
            "error" => self.codex_error(item.get("message")),
            _ => {}
        }
        None
    }

    /// The `cli_tool_use` start row of a codex item (once per item id).
    fn emit_codex_item_start(&mut self, item: &Value) {
        let item_type = str_of(item, "type").unwrap_or("");
        if [
            "command_execution",
            "file_change",
            "mcp_tool_call",
            "web_search",
        ]
        .contains(&item_type)
        {
            self.flush_commentary();
        }
        let item_id = str_or_empty(item, "id").to_owned();
        if !item_id.is_empty() && self.started_item_ids.contains(&item_id) {
            return;
        }
        let id = (!item_id.is_empty()).then(|| json!(item_id));
        let start = |this: &mut Self, name: Option<&str>| {
            this.signal(CliSignal::ToolCall);
            if !item_id.is_empty() {
                this.started_item_ids.insert(item_id.clone());
                if let Some(name) = name {
                    this.tool_names_by_id
                        .insert(item_id.clone(), Some(name.to_owned()));
                }
            }
        };
        match item_type {
            "command_execution" => {
                let command = str_or_empty(item, "command");
                let tool_name = detect_tool_from_command(command);
                start(self, Some(&tool_name));
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_use"))),
                        ("id", id),
                        ("toolName", Some(json!(tool_name))),
                        ("commandExecution", Some(json!(true))),
                        ("title", Some(json!(title_from_command(command)))),
                        ("args", Some(json!({ "command": command }))),
                    ]),
                );
                if let Some((action, path)) = detect_file_change_from_command(command) {
                    self.emit_file_change(action, &path, None, None, None);
                }
            }
            "mcp_tool_call" => {
                let tool_name = codex_mcp_tool_name(item);
                start(self, Some(&tool_name));
                let args = item
                    .get("arguments")
                    .filter(|a| !a.is_null())
                    .map(|a| json!({ "arguments": a }));
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_use"))),
                        ("id", id),
                        ("toolName", Some(json!(tool_name))),
                        ("args", args),
                    ]),
                );
            }
            "file_change" => {
                start(self, None);
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_use"))),
                        ("id", id),
                        ("toolName", Some(json!("apply_patch"))),
                    ]),
                );
            }
            "web_search" => {
                start(self, None);
                let title = str_of(item, "query")
                    .map(|q| json!(format!("web_search {}", js_prefix(q, 50))));
                self.emit(
                    "action",
                    obj([
                        ("type", Some(json!("cli_tool_use"))),
                        ("id", id),
                        ("toolName", Some(json!("web_search"))),
                        ("title", title),
                        ("args", Some(obj([("query", raw(item, "query"))]))),
                    ]),
                );
            }
            _ => {}
        }
    }
}

/// A Claude `tool_result` block's content (string or text blocks) as text.
fn claude_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| {
                if str_of(b, "type") == Some("text") {
                    match b.get("text") {
                        None | Some(Value::Null) => String::new(),
                        other => js_string(other),
                    }
                } else {
                    String::new()
                }
            })
            .collect(),
        _ => String::new(),
    }
}

/// `server.tool` of a codex `mcp_tool_call` item.
fn codex_mcp_tool_name(item: &Value) -> String {
    let parts: Vec<&str> = [str_of(item, "server"), str_of(item, "tool")]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        "mcp_tool".into()
    } else {
        parts.join(".")
    }
}

/// `String(item.tool ?? 'tool')`.
fn muse_tool_name(item: &Value) -> String {
    match item.get("tool") {
        None | Some(Value::Null) => "tool".into(),
        t => js_string(t),
    }
}

/// `museUsage` of one MSP `session/tokenUsage`: `(input, cacheRead, output)`,
/// cached tokens being a subset of input (`foldCacheCounters`, `OpenAI` shape).
fn muse_usage(input: f64, cached: f64, output: f64) -> (f64, f64, f64) {
    let reported = if input.is_finite() && input >= 0.0 {
        input
    } else {
        0.0
    };
    let cache_read = if cached.is_finite() && cached > 0.0 {
        cached
    } else {
        0.0
    };
    (reported.max(cache_read), cache_read, output)
}

/// `JSON.stringify(new Date(ms))`: ISO with milliseconds, `null` when invalid.
fn js_date(ms: f64) -> Value {
    #[allow(clippy::cast_possible_truncation)] // TimeClip: |ms| <= 8.64e15
    let at = (ms.is_finite() && ms.abs() <= 8.64e15)
        .then(|| chrono::DateTime::from_timestamp_millis(ms.trunc() as i64))
        .flatten();
    at.map_or(Value::Null, |d| {
        json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
    })
}

/// JavaScript's `Number(v)` for the reset stamps an allowance carries.
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => octipus_models::js::string_to_number(s).unwrap_or(f64::NAN),
        Some(_) => f64::NAN,
    }
}

/// A spent subscription from Claude Code's `rate_limit_event`, as
/// `{ usedPercent, resetsAt? }`. `None` while requests still go through,
/// also on paid extra usage.
fn claude_allowance(info: &Value) -> Option<Value> {
    let status = |k: &str| str_of(info, k);
    if status("status") != Some("rejected")
        || status("overageStatus").is_some_and(|s| s.starts_with("allowed"))
    {
        return None;
    }
    // Unix seconds.
    let resets = info.get("resetsAt").and_then(Value::as_f64);
    Some(obj([
        ("usedPercent", Some(json!(100))),
        ("resetsAt", resets.map(|s| js_date(s * 1000.0))),
    ]))
}

/// The plan windows of a Claude Code `rate_limit_event`. The top-level
/// fields are about the window that limits now; `unifiedWindows` (marked
/// internal by Claude Code) holds every window, and wins for the same one.
/// `utilization` is a fraction. A window without a number is left out, so
/// that it does not replace an earlier one.
fn claude_windows(info: &Value) -> Vec<Value> {
    let current = claude_window(
        str_of(info, "rateLimitType").unwrap_or("plan"),
        info,
        // A rejection is a full window, unless extra usage carries it on.
        claude_allowance(info).map(|_| 1.0),
    );
    let every = info
        .get("unifiedWindows")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, window)| claude_window(key, window, None));
    current.into_iter().chain(every).collect()
}

fn claude_window(key: &str, window: &Value, full: Option<f64>) -> Option<Value> {
    let label = match key {
        "five_hour" => "5-hour limit",
        "seven_day" => "Weekly limit",
        "seven_day_opus" => "Weekly Opus limit",
        "seven_day_sonnet" => "Weekly Sonnet limit",
        "seven_day_overage_included" => "Weekly model limit",
        "overage" => "Extra usage",
        _ => "Plan limit",
    };
    let used = window.get("utilization").and_then(Value::as_f64).or(full)?;
    Some(obj([
        ("window", Some(json!(key))),
        ("label", Some(json!(label))),
        ("usedPercent", Some(number(used * 100.0))),
        (
            "resetsAt",
            // Unix seconds.
            window
                .get("resetsAt")
                .and_then(Value::as_f64)
                .map(|s| js_date(s * 1000.0)),
        ),
    ]))
}

/// The windows of Codex's `account/rateLimits/updated`. An update is sparse:
/// a window it does not carry is unchanged.
fn codex_windows(limits: &Value) -> Vec<Value> {
    let id = str_of(limits, "limitId").unwrap_or("codex");
    let quota_reached = id == "codex"
        && str_of(limits, "rateLimitReachedType") == Some("rate_limit_reached")
        && limits["credits"]["hasCredits"] != true
        && limits["credits"]["unlimited"] != true;
    // Another model's limit is named, so it does not pass for the plan's.
    let of = str_of(limits, "limitName")
        .filter(|_| id != "codex")
        .map_or_else(String::new, |name| format!(" ({name})"));
    ["primary", "secondary"]
        .iter()
        .filter_map(|slot| {
            let window = limits.get(*slot)?;
            let used = window.get("usedPercent").and_then(Value::as_f64)?;
            let label = match window.get("windowDurationMins").and_then(Value::as_i64) {
                Some(10_080) => "Weekly limit".to_owned(),
                Some(m) if m > 0 && m % 1440 == 0 => format!("{}-day limit", m / 1440),
                Some(m) if m > 0 && m % 60 == 0 => format!("{}-hour limit", m / 60),
                _ => format!("{}{} limit", slot[..1].to_uppercase(), &slot[1..]),
            };
            Some(obj([
                ("window", Some(json!(format!("{id}/{slot}")))),
                ("label", Some(json!(format!("{label}{of}")))),
                ("usedPercent", Some(number(used))),
                ("quotaReached", quota_reached.then_some(Value::Bool(true))),
                (
                    "resetsAt",
                    window
                        .get("resetsAt")
                        .and_then(Value::as_f64)
                        .map(|s| js_date(s * 1000.0)),
                ),
            ]))
        })
        .collect()
}

/// `museAllowance`: the fuller of the `window`/`weekly` periods (`snake_case`
/// from `muse exec`, camelCase from MSP) as `{ usedPercent, resetsAt? }`.
#[must_use]
pub fn muse_allowance(allowance: &Value) -> Option<Value> {
    if !allowance.is_object() {
        return None;
    }
    let pick = |p: Option<&Value>, a: &str, b: &str| -> Option<Value> {
        let p = p?;
        match p.get(a) {
            None | Some(Value::Null) => p.get(b).cloned(),
            v => v.cloned(),
        }
    };
    let periods: Vec<(f64, Option<Value>)> = ["window", "weekly"]
        .iter()
        .filter_map(|k| {
            let p = allowance.get(*k);
            let used = pick(p, "used_percent", "usedPercent")?.as_f64()?;
            Some((used, pick(p, "resets_at_ms", "resetsAtMs")))
        })
        .collect();
    let mut fullest = periods.first()?.clone();
    for b in periods.into_iter().skip(1) {
        // The fuller window blocks first; at a tie the later reset is when work resumes.
        let later = js_number(b.1.as_ref()) > js_number(fullest.1.as_ref());
        if b.0 > fullest.0 || (b.0.total_cmp(&fullest.0).is_eq() && later) {
            fullest = b;
        }
    }
    let resets = fullest.1.as_ref().and_then(Value::as_f64).map(js_date);
    Some(obj([
        ("usedPercent", Some(number(fullest.0))),
        ("resetsAt", resets),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_id_keeps_its_digits() {
        let id = json!([9_007_199_254_740_993_i64, 1.0]);
        assert_eq!(js_string(Some(&id)), "9007199254740993,1");
    }

    #[test]
    fn a_claude_rate_limit_event_gives_every_window_it_knows() {
        let windows = claude_windows(&json!({
            "status": "allowed_warning", "rateLimitType": "five_hour",
            "utilization": 0.8, "resetsAt": 1_800_000_000,
            "unifiedWindows": {
                "five_hour": { "utilization": 0.82, "resetsAt": 1_800_000_000 },
                "seven_day": { "utilization": 0.41 },
                "seven_day_overage_included": { "status": "allowed" },
            },
        }));
        let got: Vec<(&str, f64)> = windows
            .iter()
            .map(|w| {
                (
                    w["window"].as_str().unwrap(),
                    w["usedPercent"].as_f64().unwrap(),
                )
            })
            .collect();
        // In this order the map's number is the one kept.
        assert_eq!(
            got,
            [
                ("five_hour", 80.0),
                ("five_hour", 82.0),
                ("seven_day", 41.0)
            ]
        );
        assert_eq!(windows[1]["resetsAt"], "2027-01-15T08:00:00.000Z");
    }

    #[test]
    fn a_claude_event_without_a_number_reports_no_window() {
        assert!(
            claude_windows(&json!({ "status": "allowed", "rateLimitType": "five_hour" }))
                .is_empty()
        );
        // Refused is full, unless paid extra usage carries the requests on.
        let spent = json!({ "status": "rejected", "rateLimitType": "seven_day" });
        assert_eq!(claude_windows(&spent)[0]["usedPercent"], 100);
        let paid = json!({ "status": "rejected", "overageStatus": "allowed" });
        assert!(claude_windows(&paid).is_empty());
    }

    #[test]
    fn codex_windows_are_named_by_length_and_model() {
        let windows = codex_windows(&json!({
            "limitId": "codex",
            "primary": { "usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1_800_000_000 },
            "secondary": { "usedPercent": 90, "windowDurationMins": 10_080 },
        }));
        assert_eq!(windows[0]["window"], "codex/primary");
        assert_eq!(windows[0]["label"], "5-hour limit");
        assert_eq!(windows[1]["label"], "Weekly limit");
        assert_eq!(windows[1]["usedPercent"], 90);
        let other = codex_windows(&json!({
            "limitId": "codex_mini", "limitName": "Mini",
            "primary": { "usedPercent": 3 }, "secondary": null,
        }));
        assert_eq!(other[0]["window"], "codex_mini/primary");
        assert_eq!(other[0]["label"], "Primary limit (Mini)");
        // The update is sparse: nothing to say is no report.
        assert!(codex_windows(&json!({ "primary": null, "secondary": null })).is_empty());
    }

    #[test]
    fn codex_does_not_infer_an_exhausted_subscription_from_rounded_usage() {
        let mut limits = json!({
            "limitId": "codex",
            "primary": { "usedPercent": 100, "resetsAt": 1_800_000_000 },
        });
        let windows = codex_windows(&limits);
        assert_eq!(windows[0]["resetsAt"], "2027-01-15T08:00:00.000Z");
        assert!(windows[0].get("quotaReached").is_none());
        limits["rateLimitReachedType"] = json!("rate_limit_reached");
        assert_eq!(codex_windows(&limits)[0]["quotaReached"], true);
        limits["credits"] = json!({"hasCredits": true});
        assert!(codex_windows(&limits)[0].get("quotaReached").is_none());
        limits["credits"] = Value::Null;
        limits["limitId"] = json!("codex_other");
        assert!(codex_windows(&limits)[0].get("quotaReached").is_none());
    }

    #[test]
    fn claude_reports_a_spent_subscription() {
        let info = |status: &str, overage: Value| {
            claude_allowance(&json!({"status": status, "resetsAt": 1_798_040_700,
                "rateLimitType": "five_hour", "overageStatus": overage}))
        };
        assert_eq!(
            info("rejected", json!("rejected")),
            Some(json!({"usedPercent": 100, "resetsAt": "2026-12-23T15:45:00.000Z"}))
        );
        assert_eq!(info("rejected", json!("allowed")), None);
        assert_eq!(info("allowed_warning", Value::Null), None);
    }

    /// As Antigravity 1.6.3 reports a tool it shows in full.
    #[test]
    fn antigravity_names_a_bridged_tool_like_the_other_clis() {
        let mut parser = CliOutputParser::new("/w");
        let call = json!({ "event": "step_update", "step_update": { "conversation_id": "c", "step_index": 2,
            "state": "ACTIVE", "step_type": "tool", "tool_name": "mcp_octipus_create_note",
            "tool_info": { "name": "mcp_octipus_create_note", "parameters": { "text": "a" } } } });
        parser.parse(&call, "Antigravity");
        let used = parser.drain_signals().into_iter().find_map(|s| match s {
            CliSignal::Emit { data, .. } if data["type"] == "cli_tool_use" => Some(data),
            _ => None,
        });
        let used = used.unwrap();
        assert_eq!(used["toolName"], "octipus.create_note");
        assert_eq!(used["args"], json!({ "text": "a" }));
    }

    #[test]
    fn hook_trust_warning_matches_both_spellings() {
        assert!(is_codex_hook_trust_warning(
            "WARNING: --dangerously-bypass-hook-trust is enabled. Enabled hooks may run without review for this invocation."
        ));
        assert!(is_codex_hook_trust_warning(
            "`--dangerously-bypass-hook-trust` is enabled. Enabled hooks may run without review for this invocation. "
        ));
        assert!(!is_codex_hook_trust_warning("hooks are enabled"));
    }

    #[test]
    fn paths_resolve_like_node() {
        assert_eq!(resolve_path(Path::new("/w/a"), "../b//c/./d"), "/w/b/c/d");
        assert_eq!(resolve_path(Path::new("/w"), "/abs/x"), "/abs/x");
    }

    /// A refused or failed edit is no changed file.
    #[test]
    fn a_failed_edit_is_not_a_changed_file() {
        for (failed, files) in [(false, 1), (true, 0)] {
            let mut claude = CliOutputParser::new("/w");
            let call = |id: &str, name: &str, input: Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
            claude.parse(
                &json!({"type": "assistant", "message": {"id": "m", "content": [
                    call("e", "Edit", json!({"file_path": "a", "old_string": "x", "new_string": "y"})),
                    call("r", "Read", json!({"file_path": "b"})),
                ]}}),
                "Claude Code",
            );
            for (id, is_error) in [("r", true), ("e", failed)] {
                claude.parse(
                    &json!({"type": "user", "message": {"content": [
                        {"type": "tool_result", "tool_use_id": id, "is_error": is_error, "content": "x"}]}}),
                    "Claude Code",
                );
            }
            assert_eq!(
                claude.side_effect_counters().unwrap()["filesChanged"],
                files
            );

            let mut codex = CliOutputParser::new("/w");
            let item = |kind: &str, item: Value| json!({"type": kind, "item": item});
            let status = if failed { "failed" } else { "completed" };
            let patch = json!({"id": "p", "type": "file_change", "status": status,
                "changes": [{"path": "a.txt", "kind": "update"}]});
            let command = json!({"id": "c", "type": "command_execution", "command": "ls"});
            for event in [
                item("item.started", patch.clone()),
                item("item.started", command),
                item("item.completed", patch),
            ] {
                codex.parse(&event, "Codex CLI");
            }
            assert_eq!(codex.side_effect_counters().unwrap()["filesChanged"], files);
        }
    }

    #[test]
    fn only_a_completed_codex_patch_is_confirmed_for_storage() {
        let mut parser = CliOutputParser::new("/w");
        for (status, confirmed) in [("failed", false), ("completed", true)] {
            parser.parse(
                &json!({"type": "item.completed", "item": {
                    "id": status, "type": "file_change", "status": status,
                    "changes": [{"path": "a.txt", "kind": "update"}],
                }}),
                "Codex CLI",
            );
            let signals = parser.drain_signals();
            let change = signals.iter().find(|signal| matches!(signal, CliSignal::Emit { data, .. } if data["type"] == "file_change")).unwrap();
            assert!(
                matches!(change, CliSignal::Emit { data, .. } if (data["fileChangeApplied"] == true) == confirmed)
            );
            assert_eq!(
                change.to_trace()["data"],
                json!({"type": "file_change", "path": "/w/a.txt", "action": "edit"})
            );
        }
    }

    /// As Codex 0.180.0 writes it for an old key in config.toml.
    #[test]
    fn a_codex_warning_does_not_fail_the_run() {
        let note = "Codex is ignoring 1 unrecognized configuration setting. Check for typos or deprecated settings.";
        let item = |severity: Value| {
            json!({"type": "item.completed", "item": {
                "id": "item_0", "type": "error", "message": note, "severity": severity}})
        };
        let run = |event: Value| {
            let mut p = CliOutputParser::new("/w");
            p.parse(&event, "Codex CLI");
            p.drain_signals()
        };
        let failed = |s: &[CliSignal]| s.iter().any(|s| matches!(s, CliSignal::RunError(_)));
        let warned = run(item(json!("warning")));
        assert!(!failed(&warned), "{warned:?}");
        assert!(
            warned.iter().any(
                |s| matches!(s, CliSignal::Emit { kind: "observation", data } if data["warning"] == note)
            ),
            "{warned:?}"
        );
        assert!(failed(&run(item(json!("error")))));
        assert!(failed(&run(item(Value::Null))));
    }

    #[test]
    fn unrecognized_streams_report_no_counters() {
        let mut p = CliOutputParser::new("/w");
        assert!(p.parse(&json!({ "type": "x" }), "Mistral Vibe").is_none());
        assert!(p.side_effect_counters().is_none());
        p.parse(&json!({ "type": "turn.started" }), "Codex CLI");
        assert_eq!(p.side_effect_counters().unwrap()["toolCalls"], json!(0));
        assert_eq!(p.drain_signals(), vec![CliSignal::Turn]);
    }
}
