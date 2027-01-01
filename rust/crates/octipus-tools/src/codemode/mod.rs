//! `codemode` (src/tools/codemode.ts): the model writes one JavaScript
//! script that calls its tools, instead of one tool call per round trip.
//!
//! Decision D2: the script stays JavaScript and runs in `QuickJS` embedded
//! through `rquickjs` (Node ran `pi-codemode`'s QuickJS-in-WebAssembly). The
//! model-facing contract is unchanged: the description, the script globals
//! (the vendored `pi-codemode` prelude), the limits, and every message. The
//! VM has no network, filesystem, timers or modules; its only capability is
//! calling the tools the host hands it, each through the host's full tool
//! pipeline ([`CodemodeHost::call`]).

mod declarations;
pub(crate) mod source;
mod vm;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use octipus_agent::wrap_untrusted;
use octipus_models::ToolCall;
use octipus_models::js::{stringify, trim, utf16_len, utf16_to_byte};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::sync::CancellationToken;

pub use declarations::schema_to_type;
pub use source::{SourceError, parse as parse_source, to_identifier};

use crate::ToolError;
use crate::format::strip_work_stream_meta;
use crate::tool_media::{TOOL_MEDIA_KEY, TOOL_TEXT_KEY};
use vm::{Event, Launch, Output, Reply};

pub const CODEMODE_TOOL_NAME: &str = "codemode";
/// `TOOL_DISCOVERY_TOOL_ID` (src/core/agent/tool-split.ts).
pub const TOOL_DISCOVERY_TOOL_ID: &str = "tool_discovery";
/// `QuickJS` heap cap.
const MEMORY_LIMIT_BYTES: usize = 256 * 1024 * 1024;
/// A script runs at most this long; `timeout_ms` may only shorten it.
const MAX_TIMEOUT_MS: u64 = 300_000;
const CHARS_PER_TOKEN: u64 = 4;
const SEARCH_LIMIT: usize = 8;
pub const DEFAULT_OUTPUT_TOKENS: u64 = 2_000;
pub const MAX_OUTPUT_TOKENS: u64 = 32_000;
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
/// `TOOL_TEXT_KEY` (src/core/media/tool-media.ts).
const MEDIA_TOKEN_KEY: &str = "__codemodeMedia";
/// `AbortSignal.abort()`'s reason, which the sandbox reports.
const ABORTED: &str = "This operation was aborted";

/// The tool description, static so it stays inside the cacheable prefix.
pub const DESCRIPTION: &str = concat!(
    "Run a JavaScript script that calls your tools. Tool definitions are loaded on demand: use searchTools and describeTool inside a script to find a tool and learn its arguments, then call it through tools. Use this for single calls too. Only what the script outputs comes back to you; chain calls, run independent calls in parallel (Promise.all), or filter large results before returning them.\n",
    "\n",
    "`code` is raw JavaScript (no markdown fence), run as the body of an async function in a sandbox with no network, filesystem, timers or modules — only these:\n",
    "- `await tools.<name>(args)` calls a registered tool, including tools whose schemas are omitted from the initial list, e.g. `tools.filesystem__read_file({ path })`. Resolves to the tool result; rejects with its error.\n",
    "- `ALL_TOOLS` lists script-callable tools only. Read-only status tools can run in scripts. Direct-only coordination tools (for example spawn_child or resume_pipeline) must be called outside codemode. The CLI bridge wrapper call_discovered_tool is not a script tool: call the discovered tools.<name>(args) directly inside scripts.\n",
    "- `ALL_TOOLS` is an array of objects `{name: string, description: string}`, NOT strings. Example: `ALL_TOOLS.filter(t => t.name.includes(\"calendar\")).map(t => t.name)`. `await searchTools(query)` returns the same shape; `await describeTool(name)` returns its TypeScript signature or undefined. Describe tools before guessing argument names.\n",
    "- `text(value)`, `console.log(...)` and `return value` produce the output.\n",
    "- `await showToolImage(toolResult)` shows the images from a tool result, e.g. `await showToolImage(await tools.vision__view_image({path}))`. Images are not shown unless selected this way; text output does not select images.\n",
    "- `store(key, value)` / `load(key)` keep small JSON values across codemode calls in this run.\n",
    "Optional first line: `// @options: {\"timeout_ms\": 60000, \"max_output_tokens\": 2000}`.\n",
    "Source limit: 256 KiB UTF-8. Text output defaults to 2000 estimated tokens (characters / 4), with an explicit maximum of 32000 before the worker's own result ceiling. Larger output is visibly truncated, including errors. `max_output_tokens: 0` suppresses successful text; errors retain a bounded diagnostic and selected images use the media channel. Time limit is at most 5 minutes; there are no timers, fetch, filesystem or imports in scripts.\n",
    "Await every tool call. For parallel filtering, await Promise.all(items.map(async item => ...)) and filter the resolved values; Array.filter(async ...) does not wait. Promise.allSettled error reasons need `.message` to print usefully. A completed script does not prove domain success: inspect tool results for reported errors.\n",
    "Tool calls are real and pass the normal permission checks; a failed script keeps the effects of the calls it already made.",
);

/// One handler of the worker, with the fields codemode filters on.
#[derive(Debug, Clone, Default)]
pub struct HostTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// The tool group (`toolId`); `None` for coordination handlers.
    pub tool_id: Option<String>,
    /// `replaySafety === 'read_only'`.
    pub read_only: bool,
    /// `final`: the handler ends the run.
    pub is_final: bool,
    /// `discoverOnly`.
    pub discover_only: bool,
}

/// How a routed tool turns script arguments into its handler's arguments.
pub type Wrap = Arc<dyn Fn(Map<String, Value>) -> Map<String, Value> + Send + Sync>;

/// `RoutedScriptTool`: a script-only tool reached through a handler `via`.
#[derive(Clone)]
pub struct RoutedTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub via: String,
    pub wrap: Wrap,
}

impl std::fmt::Debug for RoutedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutedTool")
            .field("name", &self.name)
            .field("via", &self.via)
            .finish_non_exhaustive()
    }
}

/// `ToolResult` of a nested call, the fields codemode reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NestedResult {
    pub result: Value,
    pub error: Option<String>,
    /// The envelope label of outside content the call read.
    pub untrusted_source: Option<String>,
}

/// `ToolSummary`: what `ALL_TOOLS` and `searchTools` list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolSummary {
    pub name: String,
    pub description: String,
}

/// `CodemodeHost`: what codemode needs from the worker it runs in.
pub trait CodemodeHost: Send + Sync {
    /// The worker's callable handlers right now (blocked tools removed).
    fn tools(&self) -> Vec<HostTool>;
    /// Script-only tools; each is offered only while its `via` is a handler.
    fn routed_tools(&self) -> Vec<RoutedTool> {
        Vec::new()
    }
    /// One call through the worker's full tool pipeline. `Err` is a throw
    /// (a refused approval): it ends the script and propagates.
    fn call(&self, call: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>>;
    /// `rankToolsByQuery`: embedding ranking, `None` without an embedding
    /// model (keyword ranking is used then).
    fn rank_tools(
        &self,
        _tools: Vec<ToolSummary>,
        _query: String,
        _limit: usize,
    ) -> BoxFuture<'static, Option<Vec<ToolSummary>>> {
        Box::pin(async { None })
    }
    /// The worker's abort signal.
    fn cancelled(&self) -> Option<CancellationToken> {
        None
    }
}

/// `scriptableTools`: grouped tools and read-only helpers. Coordination,
/// discovery and final handlers stay model-issued.
#[must_use]
pub fn scriptable_tools(handlers: &[HostTool]) -> Vec<HostTool> {
    handlers
        .iter()
        .filter(|h| {
            h.name != CODEMODE_TOOL_NAME
                && (h.tool_id.is_some() || h.read_only)
                && h.tool_id.as_deref() != Some(TOOL_DISCOVERY_TOOL_ID)
                && !h.is_final
        })
        .cloned()
        .collect()
}

/// `compactCodemodeTools`: the handlers that stay visible next to codemode.
#[must_use]
pub fn compact_codemode_tools(handlers: &[HostTool], lazy: bool) -> Vec<HostTool> {
    let hidden: HashSet<String> = scriptable_tools(handlers)
        .into_iter()
        .map(|h| h.name)
        .collect();
    handlers
        .iter()
        .filter(|h| !(hidden.contains(&h.name) || lazy && h.discover_only))
        .cloned()
        .collect()
}

/// `scriptTimeoutMs`: how long a script may run, for a transport that bounds
/// each call.
#[must_use]
pub fn script_timeout_ms(code: &Value) -> u64 {
    code.as_str()
        .and_then(|c| source::parse(c).ok())
        .and_then(|s| s.options.timeout_ms)
        .map_or(MAX_TIMEOUT_MS, |t| t.min(MAX_TIMEOUT_MS))
}

/// The JSON Schema of the tool's one argument.
#[must_use]
pub fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": { "code": { "type": "string", "description": "JavaScript source, the body of an async function." } },
        "required": ["code"],
    })
}

/// JavaScript's `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    trim(s)
}

fn js_slice_units(text: &str, start: usize, end: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&units[start.min(units.len())..end.min(units.len())])
}

fn first_line(text: &str) -> String {
    let line = trim(text.split('\n').next().unwrap_or(""));
    if utf16_len(line) > 200 {
        format!("{}...", &line[..utf16_to_byte(line, 197)])
    } else {
        line.to_owned()
    }
}

/// `truncateMiddle` in UTF-16 units.
fn truncate_middle(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let len = utf16_len(text);
    if len <= max_chars {
        return text.to_owned();
    }
    let half = max_chars / 2;
    let omitted = len - 2 * half;
    format!(
        "{}\n…{omitted} chars truncated…\n{}",
        js_slice_units(text, 0, half),
        js_slice_units(text, len - half, len)
    )
}

/// `keywordRank`: count query words in name + description.
#[must_use]
pub fn keyword_rank(tools: &[ToolSummary], query: &str, limit: usize) -> Vec<ToolSummary> {
    let query = query.to_lowercase();
    // `split(/\W+/)`: JavaScript's `\W` is ASCII-only.
    let words: Vec<&str> = query
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| w.len() > 1)
        .collect();
    let mut scored: Vec<(usize, &ToolSummary)> = tools
        .iter()
        .map(|t| {
            let hay = format!("{} {}", t.name, t.description).to_lowercase();
            (words.iter().filter(|w| hay.contains(*w)).count(), t)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by_key(|s| std::cmp::Reverse(s.0));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, t)| t.clone())
        .collect()
}

/// `takeToolMedia`: the result without its media, and the media.
fn take_tool_media(result: Value) -> (Value, Vec<Value>) {
    let Value::Object(mut o) = result else {
        return (result, Vec::new());
    };
    let Some(media) = o.shift_remove(TOOL_MEDIA_KEY) else {
        return (Value::Object(o), Vec::new());
    };
    let refs = media
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    let mut m = m.as_object()?.clone();
                    m.get("path")?.as_str()?;
                    m.insert("source".into(), "tool".into());
                    Some(Value::Object(m))
                })
                .collect()
        })
        .unwrap_or_default();
    let rest = match o.get(TOOL_TEXT_KEY) {
        Some(Value::String(text)) if o.len() == 1 => Value::String(text.clone()),
        _ => Value::Object(o),
    };
    (rest, refs)
}

/// `typeof` of a JSON value, as the argument check names it.
fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Null | Value::Array(_) | Value::Object(_) => "object",
    }
}

/// A name a script can call.
struct Entry {
    name: String,
    js_name: String,
    description: String,
    parameters: Value,
    /// `Some(wrap)`: a routed tool, called through `via`.
    via: Option<(String, Wrap)>,
}

/// A decoded outcome: the return value's JSON text and the store writes, or
/// the failure kind and error object.
type Decoded = Result<(Option<String>, Vec<Value>), (&'static str, Value)>;

/// One tool call of the script.
struct Record {
    name: String,
    /// `cancelled` until it ends; `rejected`: its arguments never reached it.
    status: &'static str,
    /// What a completed read returned, for the report of a failed script.
    result: Option<String>,
}

/// The longest read result a failed script's report repeats.
const KEPT_RESULT_CHARS: usize = 4_000;

impl Record {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            status: "cancelled",
            result: None,
        }
    }

    fn is_read(&self) -> bool {
        matches!(
            self.name.as_str(),
            "filesystem__read_file" | "filesystem__list_directory" | "filesystem__search_files"
        )
    }

    fn keep(&mut self, payload: &str) {
        if self.is_read() {
            self.result = Some(truncate_middle(payload, KEPT_RESULT_CHARS));
        }
    }
}

/// What the calls of a failed script did, so the next one continues instead
/// of starting over. Results of reads come along when the script printed
/// nothing (`with_results`), within `budget` characters.
fn completed_calls(records: &[Record], with_results: bool, budget: usize) -> String {
    use std::fmt::Write as _;
    if records.is_empty() {
        return String::new();
    }
    let list = |want: &dyn Fn(&Record) -> bool| {
        records
            .iter()
            .enumerate()
            .filter(|(_, r)| want(r))
            .map(|(i, r)| format!("#{} {}", i + 1, r.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = String::new();
    let reads = list(&|r| r.status == "ok" && r.is_read());
    if !reads.is_empty() {
        let _ = write!(out, "\nCompleted reads: {reads}.");
    }
    let effects = list(&|r| r.status == "ok" && !r.is_read());
    if !effects.is_empty() {
        let _ = write!(
            out,
            "\nReturned without an error, so their effects stand: {effects}. A command among them may still have exited non-zero. Do not run them again; check the current state and continue from there."
        );
    }
    // A call that failed or was cut off may have done a part of its work.
    let unsure = list(&|r| matches!(r.status, "error" | "cancelled") && !r.is_read());
    if !unsure.is_empty() {
        let _ = write!(
            out,
            "\nFailed or cut off, possibly with a partial effect: {unsure}. Check before you repeat one."
        );
    }
    if with_results {
        let mut left = budget;
        for (i, r) in records.iter().enumerate() {
            let Some(result) = &r.result else { continue };
            let text = truncate_middle(result, left.min(KEPT_RESULT_CHARS));
            left = left.saturating_sub(utf16_len(&text));
            if !text.is_empty() {
                let _ = write!(out, "\nResult of #{} {}:\n{text}", i + 1, r.name);
            }
        }
    }
    out
}

/// How a script ended (`CodemodeResult`).
enum End {
    Done(Result<(Option<String>, String), String>),
    Failed { kind: &'static str, message: String },
}

/// Interrupts the VM when dropped (end of `execute` or of its future).
struct InterruptOnDrop(Arc<AtomicBool>);

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

enum Finished {
    Tool {
        id: i32,
        record: usize,
        outcome: Result<NestedResult, ToolError>,
    },
    Search {
        id: i32,
        found: Vec<ToolSummary>,
    },
}

/// The tool, per worker: a run's scripts share `store`, a new worker starts
/// empty.
pub struct Codemode {
    host: Arc<dyn CodemodeHost>,
    /// A failed script says what it completed, and what its reads returned.
    recovery: bool,
    /// key → JSON text.
    store: Mutex<Map<String, Value>>,
}

impl std::fmt::Debug for Codemode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Codemode").finish_non_exhaustive()
    }
}

impl Codemode {
    #[must_use]
    pub fn new(host: Arc<dyn CodemodeHost>) -> Self {
        Self {
            host,
            recovery: false,
            store: Mutex::new(Map::new()),
        }
    }

    /// Report the completed calls of a failed script (the `recovery`
    /// experiment).
    #[must_use]
    pub const fn with_recovery(mut self, on: bool) -> Self {
        self.recovery = on;
        self
    }

    /// The script's callable names (`namedEntries`): the worker's own
    /// handlers, then routed tools re-addressed through their handler.
    fn entries(&self) -> Vec<Entry> {
        let handlers = scriptable_tools(&self.host.tools());
        let handler_names: HashSet<&str> = handlers.iter().map(|h| h.name.as_str()).collect();
        let routed: Vec<RoutedTool> = self
            .host
            .routed_tools()
            .into_iter()
            .filter(|r| {
                handler_names.contains(r.via.as_str()) && !handler_names.contains(r.name.as_str())
            })
            .collect();
        let mut entries: Vec<Entry> = handlers
            .iter()
            .map(|h| Entry {
                name: h.name.clone(),
                js_name: String::new(),
                description: h.description.clone(),
                parameters: h.parameters.clone(),
                via: None,
            })
            .chain(routed.into_iter().map(|r| Entry {
                name: r.name,
                js_name: String::new(),
                description: r.description,
                parameters: r.parameters,
                via: Some((r.via, r.wrap)),
            }))
            .collect();
        let canonical: HashSet<String> = entries.iter().map(|e| e.name.clone()).collect();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for e in &entries {
            *counts.entry(to_identifier(&e.name)).or_default() += 1;
        }
        let mut used: HashSet<String> = HashSet::new();
        for e in &mut entries {
            let mut js = to_identifier(&e.name);
            if counts.get(&js).copied().unwrap_or(0) > 1 {
                let hash = hex(&Sha256::digest(e.name.as_bytes()));
                js.push('_');
                js.push_str(&hash[..12]);
            }
            while used.contains(&js) || (canonical.contains(&js) && js != e.name) {
                js.push('_');
            }
            used.insert(js.clone());
            e.js_name = js;
        }
        entries
    }

    /// `execute`: run one script. The `Ok` value is the tool result (text,
    /// or text with selected images).
    ///
    /// # Errors
    /// A rejected argument or a failed script (`Failed`), or the throw of a
    /// nested call (passed on as is).
    #[allow(clippy::too_many_lines)] // one pass, as Node's execute
    pub async fn execute(&self, args: &Map<String, Value>) -> Result<Value, ToolError> {
        let fail = |m: String| Err(ToolError::Failed(m));
        let extra: Vec<&str> = args
            .keys()
            .map(String::as_str)
            .filter(|k| *k != "code")
            .collect();
        if !extra.is_empty() {
            return fail(truncate_middle(
                &format!(
                    "codemode: unknown argument{} {}. Pass only code; put timeout_ms and max_output_tokens in the first // @options: line.",
                    if extra.len() == 1 { "" } else { "s" },
                    extra.join(", ")
                ),
                1000,
            ));
        }
        let code = match args.get("code") {
            Some(Value::String(c)) => c,
            other => {
                return fail(format!(
                    "codemode: 'code' must be a string, got {}.",
                    other.map_or("undefined", type_of)
                ));
            }
        };
        if code.len() > MAX_SOURCE_BYTES {
            return fail(format!(
                "codemode: source exceeds {MAX_SOURCE_BYTES} bytes (256 KiB UTF-8). Keep data in tools or files and return a summary."
            ));
        }
        let start = code.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if start.starts_with("```") {
            return fail("codemode: provide raw JavaScript without Markdown fences.".into());
        }
        if start.starts_with("// @exec:") {
            return fail("codemode: use a first line // @options: with timeout_ms and max_output_tokens; @exec is not supported.".into());
        }
        let source = source::parse(code)
            .map_err(|e| ToolError::Failed(truncate_middle(&format!("codemode: {}", e.0), 1000)))?;

        let entries = self.entries();
        let by_name: HashMap<&str, usize> = entries
            .iter()
            .enumerate()
            .flat_map(|(i, e)| [(e.name.as_str(), i), (e.js_name.as_str(), i)])
            .collect();
        let summaries: Vec<ToolSummary> = entries
            .iter()
            .map(|e| ToolSummary {
                name: e.js_name.clone(),
                description: first_line(&e.description),
            })
            .collect();
        let run_id: String = uuid::Uuid::new_v4().to_string().chars().take(8).collect();
        let timeout_ms = source
            .options
            .timeout_ms
            .unwrap_or(MAX_TIMEOUT_MS)
            .min(MAX_TIMEOUT_MS);

        let tools_json: Vec<Value> = entries
            .iter()
            .map(|e| json!({ "name": e.name, "jsName": e.js_name, "description": first_line(&e.description) }))
            .collect();
        let store_json = {
            let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
            stringify(&Value::Object(store.clone()))
        };
        let launch = Launch {
            code: source.code.clone(),
            tools_json: stringify(&Value::Array(tools_json)),
            globals_json: r#"[{"name":"showToolImage","spread":true},{"name":"searchTools","spread":true},{"name":"describeTool","spread":true}]"#.into(),
            store_json,
            memory_limit: MEMORY_LIMIT_BYTES,
        };

        let started = Instant::now();
        let (events_tx, mut events) = unbounded_channel();
        let (reply_tx, reply_rx) = std::sync::mpsc::channel::<Reply>();
        // Set on every exit, including a dropped future: a detached VM thread
        // in a CPU loop would otherwise spin forever.
        let interrupt = InterruptOnDrop(Arc::new(AtomicBool::new(false)));
        let vm_thread = {
            let interrupt = Arc::clone(&interrupt.0);
            std::thread::Builder::new()
                .name("codemode".into())
                .stack_size(vm::THREAD_STACK_SIZE)
                .spawn(move || vm::run(&launch, &interrupt, &events_tx, &reply_rx))
                .map_err(|e| ToolError::Failed(format!("codemode: {e}")))?
        };

        let cancel = self.host.cancelled().unwrap_or_default();
        let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(deadline);
        let mut pending: FuturesUnordered<BoxFuture<'static, Finished>> = FuturesUnordered::new();
        // Tool calls of the script, in order: name and status.
        let mut records: Vec<Record> = Vec::new();
        let mut in_flight: HashSet<i32> = HashSet::new();
        let mut output: Vec<Output> = Vec::new();
        let mut untrusted: Vec<String> = Vec::new();
        let mut fatal: Option<ToolError> = None;
        let mut available_media: HashMap<String, Vec<Value>> = HashMap::new();
        let mut shown_media: Vec<Value> = Vec::new();
        let mut seq = 0u64;
        let reply = move |id: i32, outcome: Result<Option<String>, String>| {
            let (ok, payload) = match outcome {
                Ok(v) => (true, v),
                Err(m) => (false, Some(m)),
            };
            let _ = reply_tx.send(Reply { id, ok, payload });
        };

        let end = loop {
            tokio::select! {
                event = events.recv() => match event {
                    None => break End::Failed { kind: "sandbox", message: "Sandbox host failed: the VM exited".into() },
                    Some(Event::Output(o)) => output.push(o),
                    Some(Event::Done(d)) => break End::Done(d),
                    Some(Event::Crash(m)) => break End::Failed { kind: "sandbox", message: m },
                    Some(Event::Call { id, tool: true, name, args }) => {
                        records.push(Record::new(&name));
                        let record = records.len() - 1;
                        let checked = check_tool_call(&entries, &by_name, &name, args.as_deref());
                        match checked {
                            Err(m) => { records[record].status = "rejected"; reply(id, Err(m)); }
                            Ok((entry, input)) => {
                                seq += 1;
                                let e = &entries[entry];
                                let (target, arguments) = match &e.via {
                                    None => (e.name.clone(), Value::Object(input)),
                                    Some((via, wrap)) => (via.clone(), Value::Object(wrap(input))),
                                };
                                let call = ToolCall { id: format!("codemode-{run_id}-{seq}"), name: target, arguments };
                                let fut = self.host.call(call);
                                in_flight.insert(id);
                                pending.push(Box::pin(async move { Finished::Tool { id, record, outcome: fut.await } }));
                            }
                        }
                    }
                    Some(Event::Call { id, tool: false, name, args }) => {
                        let call_args: Vec<Value> = args
                            .and_then(|a| serde_json::from_str::<Value>(&a).ok())
                            .and_then(|v| v.as_array().cloned())
                            .unwrap_or_default();
                        match name.as_str() {
                            "showToolImage" => {
                                let media = call_args
                                    .first()
                                    .and_then(|r| r.get(MEDIA_TOKEN_KEY))
                                    .and_then(Value::as_str)
                                    .and_then(|t| available_media.get(t));
                                match media {
                                    Some(m) => { shown_media.extend(m.iter().cloned()); reply(id, Ok(None)); }
                                    None => reply(id, Err("showToolImage expects an image-bearing tool result from this script.".into())),
                                }
                            }
                            "describeTool" => {
                                let found = call_args.first().and_then(Value::as_str).and_then(|n| by_name.get(n));
                                reply(id, Ok(found.map(|&i| {
                                    let e = &entries[i];
                                    stringify(&Value::String(declarations::render_tool(&e.js_name, &e.description, &e.parameters)))
                                })));
                            }
                            "searchTools" => {
                                let Some(query) = call_args.first().and_then(Value::as_str) else {
                                    reply(id, Err("searchTools(query): query must be a string".into()));
                                    continue;
                                };
                                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // saturating, as slice() clamps
                                let limit = match call_args.get(1).and_then(Value::as_f64) {
                                    Some(n) if n > 0.0 => n.floor() as usize,
                                    _ => SEARCH_LIMIT,
                                };
                                let ranked = self.host.rank_tools(summaries.clone(), query.to_owned(), limit);
                                let (all, query) = (summaries.clone(), query.to_owned());
                                pending.push(Box::pin(async move {
                                    let found = match ranked.await {
                                        Some(found) => found,
                                        None => keyword_rank(&all, &query, limit),
                                    };
                                    Finished::Search { id, found }
                                }));
                            }
                            other => reply(id, Err(format!("Unknown global \"{other}\""))),
                        }
                    }
                },
                Some(done) = pending.next(), if !pending.is_empty() => match done {
                    Finished::Search { id, found } => {
                        reply(id, Ok(Some(serde_json::to_string(&found).unwrap_or_else(|_| "[]".into()))));
                    }
                    Finished::Tool { id, record, outcome } => {
                        in_flight.remove(&id);
                        match settle_tool(outcome, &mut untrusted, &mut fatal, &mut available_media) {
                            Some(Ok(payload)) => {
                                records[record].status = "ok";
                                if self.recovery { records[record].keep(&payload); }
                                reply(id, Ok(Some(payload)));
                            }
                            Some(Err(m)) => { records[record].status = "error"; reply(id, Err(m)); }
                            // A throw: the script ends now, the error propagates.
                            None => { records[record].status = "error"; break End::Failed { kind: "aborted", message: ABORTED.into() }; }
                        }
                    }
                },
                () = &mut deadline => break End::Failed { kind: "timeout", message: format!("Execution timed out after {timeout_ms} ms") },
                () = cancel.cancelled() => break End::Failed { kind: "aborted", message: ABORTED.into() },
            }
        };

        // Stop the VM: an interrupt for a running script, a closed reply
        // channel for one that waits.
        interrupt.0.store(true, Ordering::Relaxed);
        drop(reply);
        let late_calls = in_flight.len();
        // Calls still running are not cancelled (an approval wait, a slow
        // tool): wait for them, so a failure is never reported while they go on.
        while let Some(done) = pending.next().await {
            if let Finished::Tool {
                outcome, record, ..
            } = done
            {
                let late = settle_tool(outcome, &mut untrusted, &mut fatal, &mut available_media);
                if self.recovery {
                    match late {
                        Some(Ok(payload)) => {
                            records[record].status = "ok";
                            records[record].keep(&payload);
                        }
                        _ => records[record].status = "error",
                    }
                }
            }
        }
        let _ = tokio::task::spawn_blocking(move || vm_thread.join()).await;
        if let Some(err) = fatal {
            return Err(err);
        }
        self.finish(
            &source,
            end,
            &output,
            &records,
            &untrusted,
            late_calls,
            &shown_media,
            started,
        )
    }

    /// Shape the outcome for the model (the end of Node's `execute`).
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // Node's tail of execute
    fn finish(
        &self,
        source: &source::Source,
        end: End,
        output: &[Output],
        records: &[Record],
        untrusted: &[String],
        late_calls: usize,
        shown_media: &[Value],
        started: Instant,
    ) -> Result<Value, ToolError> {
        let budget = source
            .options
            .max_output_tokens
            .unwrap_or(DEFAULT_OUTPUT_TOKENS)
            .min(MAX_OUTPUT_TOKENS)
            * CHARS_PER_TOKEN;
        let budget = usize::try_from(budget).unwrap_or(usize::MAX);
        // Decode the script's outcome (`handleDone`): a payload that does not
        // decode is a broken bridge.
        let outcome: Decoded = match end {
            End::Failed { kind, message } => Err((kind, json!({ "message": message }))),
            End::Done(Err(error)) => match serde_json::from_str::<Value>(&error) {
                Ok(e) if e.get("message").is_some_and(Value::is_string) => Err(("script", e)),
                _ => Err((
                    "sandbox",
                    json!({ "message": bridge_broken("script error is not valid JSON") }),
                )),
            },
            End::Done(Ok((value, writes))) => match serde_json::from_str::<Vec<Value>>(&writes) {
                Ok(w) if w.iter().all(valid_write) => Ok((value, w)),
                _ => Err((
                    "sandbox",
                    json!({ "message": bridge_broken("store writes are not an array") }),
                )),
            },
        };
        let mut parts: Vec<String> = Vec::new();
        if budget > 0 {
            for item in output {
                parts.push(match item {
                    Output::Text(t) => t.clone(),
                    Output::Image { mime_type } => {
                        format!("[image {mime_type} omitted — return a file path instead]")
                    }
                });
            }
            if let Ok((Some(value), _)) = &outcome {
                parts.push(match serde_json::from_str::<Value>(value) {
                    Ok(Value::String(s)) => s,
                    _ => value.clone(),
                });
            }
        }
        let text = truncate_middle(&parts.join("\n"), budget);
        let calls = records.len();
        let plural = if calls == 1 { "" } else { "s" };
        let ms = started.elapsed().as_millis();
        let wrapped = |t: &str| {
            if untrusted.is_empty() {
                t.to_owned()
            } else {
                wrap_untrusted(&format!("codemode script ({})", untrusted.join(", ")), t)
            }
        };
        tracing::info!(
            ok = outcome.is_ok(),
            calls,
            failed_calls = records
                .iter()
                .filter(|r| matches!(r.status, "error" | "rejected"))
                .count(),
            ms,
            output_chars = utf16_len(&text),
            "codemode script finished"
        );

        let writes = match outcome {
            Ok((_, writes)) => writes,
            Err((kind, error)) => {
                let stack = error.get("stack").and_then(Value::as_str);
                let name = error.get("name").and_then(Value::as_str).unwrap_or("Error");
                let message = error.get("message").and_then(Value::as_str).unwrap_or("");
                let mut error = stack
                    .map_or_else(|| format!("{name}: {message}"), str::to_owned)
                    .replacen(
                        "ALL_TOOLS lists every tool",
                        "ALL_TOOLS lists script-callable tools",
                        1,
                    );
                match missing_tool(&error) {
                    Some("call_discovered_tool") => error.push_str("\ncall_discovered_tool is an outer CLI bridge wrapper, not a script tool. Use searchTools/describeTool, then call the discovered tools.<name>(args) directly inside codemode."),
                    Some(missing) if self.host.tools().iter().any(|t| t.name == missing) => {
                        let note = format!("\n{missing} is a direct-only coordination tool. Call it outside codemode using its advertised tool interface.");
                        error.push_str(&note);
                    }
                    _ => {}
                }
                // No timing here: the executor blocks a tool after the same
                // error three times running.
                // With recovery the report names how each of them ended.
                let late = if late_calls > 0 && !self.recovery {
                    format!(
                        "\n{late_calls} tool call{} still running when the script stopped and finished afterwards: their effects stand.",
                        if late_calls == 1 { " was" } else { "s were" }
                    )
                } else {
                    String::new()
                };
                let before = if text.is_empty() {
                    String::new()
                } else {
                    format!("\nOutput before the failure:\n{text}")
                };
                let detail = truncate_middle(&format!("{error}{before}"), budget.max(1000));
                let completed = if self.recovery {
                    completed_calls(records, text.is_empty(), budget)
                } else {
                    String::new()
                };
                let detail = format!("{detail}{completed}");
                let detail = if untrusted.is_empty() {
                    detail
                } else {
                    format!("\n{}", wrapped(&detail))
                };
                return Err(ToolError::Failed(format!(
                    "Script failed ({kind}, {calls} tool call{plural}): {detail}{late}"
                )));
            }
        };
        {
            let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
            // Deletions first, then the values set (`Object.assign`).
            for w in writes
                .iter()
                .filter(|w| w.as_array().is_some_and(|a| a.len() == 1))
            {
                if let Some(key) = w[0].as_str() {
                    store.shift_remove(key);
                }
            }
            for w in &writes {
                if let (Some(key), Some(json)) = (w[0].as_str(), w.get(1).and_then(Value::as_str)) {
                    store.insert(key.to_owned(), Value::String(json.to_owned()));
                }
            }
        }
        let message = format!(
            "Script completed ({ms}ms, {calls} tool call{plural}).\n{}",
            wrapped(&text)
        );
        if shown_media.is_empty() {
            Ok(Value::String(message))
        } else {
            Ok(json!({ TOOL_TEXT_KEY: message, TOOL_MEDIA_KEY: shown_media }))
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn bridge_broken(what: &str) -> String {
    format!(
        "Sandbox bridge broken: {what}. The script may have modified built-ins such as a prototype's toJSON."
    )
}

/// A store write entry: `[key]` (delete) or `[key, jsonText]`.
fn valid_write(w: &Value) -> bool {
    matches!(
        w.as_array().map(Vec::as_slice),
        Some([Value::String(_)] | [Value::String(_), Value::String(_)])
    )
}

/// `tools\.([A-Za-z0-9_]+) does not exist` in a script error.
fn missing_tool(error: &str) -> Option<&str> {
    error.match_indices("tools.").find_map(|(i, _)| {
        let rest = &error[i + "tools.".len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(rest.len());
        (end > 0 && rest[end..].starts_with(" does not exist")).then(|| &rest[..end])
    })
}

/// The checks a tool call passes before it reaches the host: one argument
/// object with every required key.
fn check_tool_call(
    entries: &[Entry],
    by_name: &HashMap<&str, usize>,
    name: &str,
    args: Option<&str>,
) -> Result<(usize, Map<String, Value>), String> {
    let &index = by_name
        .get(name)
        .ok_or_else(|| format!("Unknown tool \"{name}\""))?;
    let e = &entries[index];
    // ponytail: serde_json's default nesting limit (128) bounds argument depth; Node had none.
    let input = match args {
        None => Map::new(),
        Some(text) => match serde_json::from_str::<Value>(text).map_err(|err| err.to_string())? {
            Value::Object(o) => o,
            other => {
                let what = match other {
                    Value::Null => "null",
                    Value::Array(_) => "an array",
                    v => type_of(&v),
                };
                return Err(format!(
                    "{} expects one argument object, not {what}. Use describeTool(\"{}\") for its signature.",
                    e.name, e.name
                ));
            }
        },
    };
    let missing: Vec<&str> = e
        .parameters
        .get("required")
        .and_then(Value::as_array)
        .map(|r| {
            r.iter()
                .filter_map(Value::as_str)
                .filter(|k| !input.contains_key(*k))
                .collect()
        })
        .unwrap_or_default();
    if !missing.is_empty() {
        return Err(format!(
            "{} is missing required argument{}: {}. Use describeTool(\"{}\") for its signature.",
            e.name,
            if missing.len() == 1 { "" } else { "s" },
            missing.join(", "),
            e.name
        ));
    }
    Ok((index, input))
}

/// What a finished nested call gives the script: `Some(Ok(json))`, a
/// rejection `Some(Err(message))`, or `None` when the call threw (kept in
/// `fatal`, it ends the script).
fn settle_tool(
    outcome: Result<NestedResult, ToolError>,
    untrusted: &mut Vec<String>,
    fatal: &mut Option<ToolError>,
    media: &mut HashMap<String, Vec<Value>>,
) -> Option<Result<String, String>> {
    let result = match outcome {
        Ok(r) => r,
        Err(e) => {
            fatal.get_or_insert(e);
            return None;
        }
    };
    if let Some(source) = result.untrusted_source
        && !untrusted.contains(&source)
    {
        untrusted.push(source);
    }
    if let Some(error) = result.error {
        return Some(Err(error));
    }
    let (value, taken) = take_tool_media(result.result);
    let value = strip_work_stream_meta(value);
    if taken.is_empty() {
        return Some(Ok(stringify(&value)));
    }
    let media_token = uuid::Uuid::new_v4().to_string();
    media.insert(media_token.clone(), taken);
    // `{ ...(object ? value : { value }), __codemodeMedia: token }`
    let mut object = match value {
        Value::Object(o) => o,
        Value::Array(items) => items
            .into_iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        v => Map::from_iter([("value".to_owned(), v)]),
    };
    object.insert(MEDIA_TOKEN_KEY.into(), Value::String(media_token));
    Some(Ok(stringify(&Value::Object(object))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_match_node() {
        assert_eq!(truncate_middle("abcdef", 4), "ab\n…2 chars truncated…\nef");
        assert_eq!(truncate_middle("abc", 0), "");
        assert_eq!(
            missing_tool("TypeError: tools.not_a_tool does not exist."),
            Some("not_a_tool")
        );
        assert_eq!(missing_tool("tools. x"), None);
        let tools = vec![
            ToolSummary {
                name: "a__read".into(),
                description: "Read a file".into(),
            },
            ToolSummary {
                name: "b__write".into(),
                description: "Write a file".into(),
            },
        ];
        assert_eq!(keyword_rank(&tools, "write FILE", 8)[0].name, "b__write");
        assert_eq!(first_line(&"x".repeat(250)).len(), 200);
        let (rest, media) = take_tool_media(
            json!({ "__toolText": "t", "__showModel": [{ "path": "/p" }, { "x": 1 }] }),
        );
        assert_eq!(rest, json!("t"));
        assert_eq!(media, vec![json!({ "path": "/p", "source": "tool" })]);
    }

    #[test]
    fn scriptable_and_compact() {
        let h = |name: &str, tool_id: Option<&str>, read_only: bool| HostTool {
            name: name.into(),
            tool_id: tool_id.map(Into::into),
            read_only,
            ..HostTool::default()
        };
        let all = vec![
            h("codemode", Some("x"), false),
            h("fs__read", Some("fs"), false),
            h("status", None, true),
            h("spawn_child", None, false),
            h("discover", Some(TOOL_DISCOVERY_TOOL_ID), false),
        ];
        let names = |v: Vec<HostTool>| v.into_iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(names(scriptable_tools(&all)), ["fs__read", "status"]);
        assert_eq!(
            names(compact_codemode_tools(&all, false)),
            ["codemode", "spawn_child", "discover"]
        );
        assert_eq!(
            script_timeout_ms(&json!("// @options: {\"timeout_ms\":10}\nx")),
            10
        );
        assert_eq!(script_timeout_ms(&json!(1)), MAX_TIMEOUT_MS);
    }
}
