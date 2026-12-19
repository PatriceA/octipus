//! The CLI tool bridge (src/core/cli-tool-bridge.ts, `startCliToolBridge`):
//! a loopback HTTP capability server that hands one CLI agent run the tools
//! its parent issued. The vendor CLI reaches it through the Octipus MCP
//! bridge (`octipus-mcp` with `OCTIPUS_AGENT_URL` / `OCTIPUS_AGENT_KEY`) or
//! the `agent-bridge-client` shell fallback.
//!
//! - `GET /tools` lists the tools (the optional `clientRequestId` retry key
//!   added to the schemas of tools that change something), plus
//!   `call_discovered_tool` when only core tools are advertised.
//! - `POST /call` runs `{ name, arguments }` (1 MiB limit) through the run's
//!   executor. Calls are serialised per worker; read-only context tools skip
//!   the queue. A call has one clock per phase: the queue wait (`timeoutMs`)
//!   once the call ahead settles or expires, then execution (`timeoutMs` plus
//!   the tool's own `timeout`). Delegation waits have no execution clock, and
//!   approval waits pause it.
//! - A retried call with the same `clientRequestId` gets the first call's
//!   result, or joins it while it runs; the key reused for other arguments
//!   is refused.
//!
//! Refusals answer 400 `{ error, code?, executed? }`, unexpected faults a
//! flat 500, a wrong capability or any `Origin` 401, a finished run 410.

use std::collections::HashSet;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use http_body_util::BodyExt as _;
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderValue, ORIGIN};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use octipus_models::js;
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::sync::CancellationToken;

/// The retry key a CLI agent may add to a call that changes something
/// (docs/plans/orchestration-gaps-2026-11.md §2). Kept for the life of the run.
const RETRY_KEY: &str = "clientRequestId";
const RETRY_KEYS_KEPT: usize = 500;
const REPLAY_NOTE: &str =
    "Result of the earlier call with this clientRequestId; the tool was not run again.";
const BODY_LIMIT: usize = 1024 * 1024;
/// Context reads that never wait behind the worker's queue.
const ALWAYS_UNQUEUED: [&str; 4] = [
    "get_pipeline_status",
    "monitor__list",
    "monitor__create",
    "answer_pipeline_approval",
];

/// `executionTimeoutMs` as a function of the call's arguments.
pub type TimeoutFn = Arc<dyn Fn(&Map<String, Value>) -> Option<f64> + Send + Sync>;
/// The run's executor: `{ content, isError? }`, or an unexpected fault (its
/// message goes to the log only).
pub type ExecuteFn = Arc<
    dyn Fn(String, Map<String, Value>) -> BoxFuture<'static, Result<Value, String>> + Send + Sync,
>;
pub type ToolsFn = Arc<dyn Fn() -> Vec<BridgeTool> + Send + Sync>;
pub type NameFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type NameHook = Arc<dyn Fn(&str) + Send + Sync>;

/// The parts of a `ToolHandler` the bridge reads.
#[derive(Clone)]
pub struct BridgeTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// `replaySafety === 'read_only'`.
    pub read_only: bool,
    /// `permissionAction`, when it is a string.
    pub permission_action: Option<String>,
    /// `executionTimeoutMs`: transport metadata that extends the deadline.
    pub execution_timeout_ms: Option<TimeoutFn>,
}

impl BridgeTool {
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
            read_only: false,
            permission_action: None,
            execution_timeout_ms: None,
        }
    }

    /// A call may change something, so a retry of it needs a key.
    fn retryable(&self) -> bool {
        !self.read_only
            && !self
                .permission_action
                .as_deref()
                .is_some_and(|a| ["read", "list", "search", "inspect"].contains(&a))
    }

    /// The schema with the optional retry key, for a tool that changes something.
    fn advertised_schema(&self) -> Value {
        let Value::Object(schema) = &self.parameters else {
            return self.parameters.clone();
        };
        if !self.retryable()
            || schema.get("type") != Some(&Value::from("object"))
            || crate::truthy(schema.get("properties").and_then(|p| p.get(RETRY_KEY)))
        {
            return self.parameters.clone();
        }
        let mut schema = schema.clone();
        let mut properties = match schema.get("properties") {
            Some(Value::Object(p)) => p.clone(),
            _ => Map::new(),
        };
        properties.insert(
            RETRY_KEY.into(),
            json!({ "type": "string", "description": "Optional retry key. Retrying this same call after a lost response? Pass the same value to get the original result instead of running it again." }),
        );
        schema.insert("properties".into(), Value::Object(properties));
        Value::Object(schema)
    }
}

/// `startCliToolBridge`'s options.
#[derive(Clone)]
pub struct BridgeOptions {
    pub tools: ToolsFn,
    pub registered: Option<NameFn>,
    /// Tools the executor blocked after repeated failures, named in the refusal.
    pub blocked: Option<NameFn>,
    pub advertised_tools: Option<ToolsFn>,
    pub execute: ExecuteFn,
    pub active: Arc<dyn Fn() -> bool + Send + Sync>,
    /// A live call lost its caller: cancel approval waits, never replay it.
    pub abandoned: Option<NameHook>,
    /// Read-only tools that bypass the per-worker queue.
    pub unqueued: HashSet<String>,
    /// Queue wait, and execution on top of the tool's own `timeout` (30 s).
    pub timeout_ms: f64,
    /// Delegation waits: no bridge clock once running.
    pub long_wait: HashSet<String>,
    /// Minimum the tool applies to its own `timeout` (pipeline shell floor).
    pub tool_timeout_floor_ms: f64,
    /// The caller dropped the connection before this tool's result was sent.
    pub undelivered: Option<NameHook>,
    /// After a response is handed over, including a terminal refusal.
    pub delivered: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl BridgeOptions {
    #[must_use]
    pub fn new(
        tools: ToolsFn,
        execute: ExecuteFn,
        active: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            tools,
            registered: None,
            blocked: None,
            advertised_tools: None,
            execute,
            active,
            abandoned: None,
            unqueued: HashSet::new(),
            timeout_ms: 30_000.0,
            long_wait: HashSet::new(),
            tool_timeout_floor_ms: 0.0,
            undelivered: None,
            delivered: None,
        }
    }
}

/// Why a call did not produce a result.
#[derive(Clone, Debug)]
enum Fault {
    /// 400: a refusal the agent reads (`BridgeError`, or the schema complaint).
    Refusal {
        message: String,
        code: Option<&'static str>,
    },
    /// 500: an unexpected fault; the detail goes to the log only.
    Internal(String),
}

fn refusal(message: impl Into<String>) -> Fault {
    Fault::Refusal {
        message: message.into(),
        code: None,
    }
}

fn coded(message: impl Into<String>, code: &'static str) -> Fault {
    Fault::Refusal {
        message: message.into(),
        code: Some(code),
    }
}

type Op = Shared<BoxFuture<'static, Result<Value, Fault>>>;

/// Runs eagerly, as a promise does, and can be awaited by several callers.
fn spawn_op(fut: impl Future<Output = Result<Value, Fault>> + Send + 'static) -> Op {
    let handle = tokio::spawn(fut);
    async move {
        handle
            .await
            .unwrap_or_else(|e| Err(Fault::Internal(e.to_string())))
    }
    .boxed()
    .shared()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `setTimeout`'s delay: outside 1..=2^31-1 ms it fires after 1 ms.
fn delay(ms: f64) -> Duration {
    if (1.0..=2_147_483_647.0).contains(&ms) {
        Duration::from_secs_f64(ms / 1000.0)
    } else {
        Duration::from_millis(1)
    }
}

/// The request's flags, as Node's closure variables.
#[allow(clippy::struct_excessive_bools)]
#[derive(Default)]
struct CallState {
    expired: bool,
    started: bool,
    joined: bool,
    settled: bool,
    waiting: bool,
    /// Bumped by every arm/clear, so a timer that lost a race does nothing.
    generation: u64,
    timer: Option<AbortHandle>,
}

/// One `POST /call` request.
struct Call {
    /// Weak: `Inner.keyed` keeps finished calls, so a strong ref would cycle.
    inner: Weak<Inner>,
    name: String,
    unqueued: bool,
    long_wait: bool,
    budget: f64,
    /// The connection closed before the reply was handed over (`res.destroyed`).
    gone: Arc<AtomicBool>,
    state: Mutex<CallState>,
    /// Settles when this call settles or passes its own deadline.
    bounded: watch::Sender<bool>,
    timed_out: watch::Sender<Option<Fault>>,
}

impl Call {
    fn started(&self) -> bool {
        lock(&self.state).started
    }

    fn bound(&self) {
        self.bounded.send_replace(true);
    }

    fn abandoned(&self) {
        if let Some(inner) = self.inner.upgrade() {
            inner.abandoned(&self.name);
        }
    }

    fn expire(&self, fault: Fault) {
        self.timed_out.send_if_modified(|slot| {
            let first = slot.is_none();
            if first {
                *slot = Some(fault);
            }
            first
        });
    }

    fn clear(state: &mut CallState) {
        state.generation += 1;
        if let Some(timer) = state.timer.take() {
            timer.abort();
        }
    }

    fn clear_deadline(&self) {
        Self::clear(&mut lock(&self.state));
    }

    fn arm(self: &Arc<Self>, ms: f64) {
        let mut state = lock(&self.state);
        Self::clear(&mut state);
        let generation = state.generation;
        let call = self.clone();
        state.timer = Some(
            tokio::spawn(async move {
                tokio::time::sleep(delay(ms)).await;
                call.fire(generation, ms);
            })
            .abort_handle(),
        );
    }

    fn fire(&self, generation: u64, ms: f64) {
        let (started, joined, settled) = {
            let mut state = lock(&self.state);
            if state.generation != generation {
                return;
            }
            state.timer = None;
            state.expired = true;
            (state.started, state.joined, state.settled)
        };
        self.bound();
        if started && !settled && !self.unqueued {
            self.abandoned();
        }
        // A retry that joined an earlier keyed call never starts itself, but
        // the earlier call may well have run: only an unjoined, unstarted
        // call is known not to have executed.
        let outcome = if started || joined {
            "Execution may have started; inspect its outcome before retrying."
        } else {
            "The queued call was not executed."
        };
        self.expire(refusal(format!(
            "Tool {} timed out after {}ms. {outcome}",
            self.name,
            js::number_to_string(ms)
        )));
    }

    /// `approval.change`: the worker owns the human decision deadline.
    fn change(self: &Arc<Self>, waiting: bool) {
        let rearm = {
            let mut state = lock(&self.state);
            state.waiting = waiting;
            Self::clear(&mut state);
            !waiting && !state.expired && !state.settled && !self.long_wait
        };
        if rearm {
            self.arm(self.budget);
        }
    }

    /// `approval.end`: true for the one expiry that ends a waiting call
    /// (checked and ended under one lock, so racing expiries count once).
    fn end(&self, reason: &str) -> bool {
        {
            let mut state = lock(&self.state);
            if !state.waiting || state.expired {
                return false;
            }
            state.waiting = false;
            state.expired = true;
            Self::clear(&mut state);
        }
        self.bound();
        self.expire(coded(reason, "approval_timeout"));
        true
    }
}

struct Keyed {
    id: u64,
    op: Op,
    fingerprint: String,
    /// The request that runs the work (its `started`).
    call: Arc<Call>,
}

struct Inner {
    options: BridgeOptions,
    key: String,
    closed: AtomicBool,
    /// The tail of the per-worker queue.
    queue: Mutex<Shared<BoxFuture<'static, ()>>>,
    /// The `bounded` of the last queued call.
    queue_bounded: Mutex<watch::Receiver<bool>>,
    /// Calls made with a retry key, by tool and key, oldest first.
    keyed: Mutex<Vec<(String, Keyed)>>,
    next_id: AtomicU64,
    /// Only the serialised executor can wait on permissions.
    approval_call: Mutex<Option<Arc<Call>>>,
}

impl Inner {
    fn is_unqueued(&self, name: &str) -> bool {
        self.options.unqueued.contains(name) || ALWAYS_UNQUEUED.contains(&name)
    }

    fn active(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && (self.options.active)()
    }

    fn abandoned(&self, name: &str) {
        if let Some(hook) = &self.options.abandoned {
            hook(name);
        }
    }

    fn delivered(&self) {
        if let Some(hook) = &self.options.delivered {
            hook();
        }
    }

    fn list_tools(&self) -> Vec<Value> {
        let source = self
            .options
            .advertised_tools
            .as_ref()
            .unwrap_or(&self.options.tools);
        let mut tools: Vec<Value> = source()
            .iter()
            .map(|t| {
                let schema = if self.is_unqueued(&t.name) {
                    t.parameters.clone()
                } else {
                    t.advertised_schema()
                };
                json!({ "name": t.name, "description": t.description, "inputSchema": schema })
            })
            .collect();
        if self.options.advertised_tools.is_some() && !(self.options.tools)().is_empty() {
            tools.push(json!({ "name": "call_discovered_tool",
                "description": "Call an Octipus tool discovered through list_tools/describe_tool using its exact name and arguments.",
                "inputSchema": { "type": "object", "properties": { "name": { "type": "string" }, "arguments": { "type": "object" } }, "required": ["name"] } }));
        }
        tools
    }

    fn release_approval(&self, call: &Arc<Call>) {
        let mut slot = lock(&self.approval_call);
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, call)) {
            *slot = None;
        }
    }

    /// Queue behind the call ahead; returns that call's `bounded`, which starts
    /// our wait clock. Swapped under the queue lock so concurrent callers each
    /// get their real predecessor.
    fn enqueue(
        self: &Arc<Self>,
        call: &Arc<Call>,
        args: Map<String, Value>,
    ) -> (Op, watch::Receiver<bool>) {
        let mut tail = lock(&self.queue);
        let bounded = std::mem::replace(&mut *lock(&self.queue_bounded), call.bounded.subscribe());
        let ahead = tail.clone();
        let (inner, call) = (self.clone(), call.clone());
        let op = spawn_op(async move {
            ahead.await;
            run(&inner, &call, args).await
        });
        *tail = op.clone().map(|_| ()).boxed().shared();
        (op, bounded)
    }

    /// Records a keyed call; the caller holds `keyed` from lookup to here so
    /// simultaneous retries of one key cannot both miss and both run.
    fn remember(
        self: &Arc<Self>,
        keyed: &mut Vec<(String, Keyed)>,
        request_key: &str,
        op: Op,
        fingerprint: String,
        call: &Arc<Call>,
    ) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        {
            let entry = Keyed {
                id,
                op: op.clone(),
                fingerprint,
                call: call.clone(),
            };
            // Map.set keeps an existing key's position.
            match keyed.iter_mut().find(|(k, _)| k == request_key) {
                Some(slot) => slot.1 = entry,
                None => keyed.push((request_key.to_owned(), entry)),
            }
            let excess = keyed.len().saturating_sub(RETRY_KEYS_KEPT);
            keyed.drain(..excess);
        }
        // A call that did not run, or failed, may be retried for real.
        let (inner, request_key) = (self.clone(), request_key.to_owned());
        tokio::spawn(async move {
            let failed = op.await.map_or(true, |r| crate::truthy(r.get("isError")));
            if failed {
                lock(&inner.keyed).retain(|(k, e)| !(k == &request_key && e.id == id));
            }
        });
    }
}

/// The run's side of a tool call, in queue order.
async fn run(
    inner: &Arc<Inner>,
    call: &Arc<Call>,
    args: Map<String, Value>,
) -> Result<Value, Fault> {
    if lock(&call.state).expired || call.gone.load(Ordering::SeqCst) {
        return Err(refusal(
            "Tool caller disconnected or timed out before execution",
        ));
    }
    if !inner.active() {
        return Err(refusal("Agent run is no longer active"));
    }
    let name = call.name.as_str();
    // Exact membership check before ToolExecutor's fuzzy name recovery.
    if !(inner.options.tools)().iter().any(|t| t.name == name) {
        // A CLI agent never sees the executor's system message, so say why here.
        if inner.options.blocked.as_ref().is_some_and(|f| f(name)) {
            return Err(coded(
                format!(
                    "Tool {name} is blocked for this run after failing the same way repeatedly; use other tools and report the failure"
                ),
                "TOOL_BLOCKED",
            ));
        }
        if inner.options.registered.as_ref().is_some_and(|f| f(name)) {
            return Err(coded(
                "Tool is registered but unavailable under this run permission state",
                "TOOL_PERMISSION_DENIED",
            ));
        }
        return Err(coded(
            "Tool is not registered in this agent authorized tool set. Call list_tools; this does not establish whether the tool exists elsewhere in Octipus.",
            "TOOL_NOT_REGISTERED_FOR_AGENT",
        ));
    }
    lock(&call.state).started = true;
    if !call.unqueued {
        *lock(&inner.approval_call) = Some(call.clone());
    }
    if call.long_wait {
        call.clear_deadline();
    } else {
        call.arm(call.budget);
    }
    let result = (inner.options.execute)(call.name.clone(), args).await;
    lock(&call.state).settled = true;
    inner.release_approval(call);
    result.map_err(Fault::Internal)
}

/// A tool that takes its own `timeout` (`shell__run`) ends itself with a clean
/// result; never cut it off first.
fn own_timeout(name: &str, args: &Map<String, Value>, tools: &[BridgeTool], floor: f64) -> f64 {
    let tool = tools.iter().find(|t| t.name == name);
    let requested = match args.get("timeout") {
        None | Some(Value::Null) => {
            tool.and_then(|t| t.parameters.pointer("/properties/timeout/default"))
        }
        given => given,
    }
    .and_then(Value::as_f64);
    let configured = tool
        .and_then(|t| t.execution_timeout_ms.as_ref())
        .and_then(|f| f(args));
    let values: Vec<f64> = [requested, configured]
        .into_iter()
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.0)
        .collect();
    if values.is_empty() {
        0.0
    } else {
        values.into_iter().fold(floor, f64::max)
    }
}

fn js_type(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// `callSchema.parse` with zod 4's issue messages, in zod's order.
fn parse_call(value: &Value) -> Result<(String, Map<String, Value>), Fault> {
    let invalid = |issues: &[String]| refusal(format!("Invalid tool call: {}", issues.join("; ")));
    let Value::Object(o) = value else {
        return Err(invalid(&[format!(
            "Invalid input: expected object, received {}",
            js_type(value)
        )]));
    };
    let mut issues = Vec::new();
    match o.get("name") {
        Some(Value::String(s)) if s.is_empty() => {
            issues.push("Too small: expected string to have >=1 characters".to_owned());
        }
        Some(Value::String(_)) => {}
        None => issues.push("Invalid input: expected string, received undefined".to_owned()),
        Some(other) => issues.push(format!(
            "Invalid input: expected string, received {}",
            js_type(other)
        )),
    }
    match o.get("arguments") {
        None | Some(Value::Object(_)) => {}
        Some(other) => issues.push(format!(
            "Invalid input: expected record, received {}",
            js_type(other)
        )),
    }
    let unknown: Vec<String> = o
        .keys()
        .filter(|k| *k != "name" && *k != "arguments")
        .map(|k| Value::from(k.as_str()).to_string())
        .collect();
    match unknown.len() {
        0 => {}
        1 => issues.push(format!("Unrecognized key: {}", unknown[0])),
        _ => issues.push(format!("Unrecognized keys: {}", unknown.join(", "))),
    }
    if !issues.is_empty() {
        return Err(invalid(&issues));
    }
    let name = o
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let args = match o.get("arguments") {
        Some(Value::Object(a)) => a.clone(),
        _ => Map::new(),
    };
    Ok((name, args))
}

/// The response body; hands over `delivered` once hyper is done with it.
struct Reply {
    data: Option<Bytes>,
    len: u64,
    on_done: Option<Arc<Inner>>,
}

impl Body for Reply {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Poll::Ready(self.data.take().map(|d| Ok(Frame::data(d))))
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(if self.data.is_some() { self.len } else { 0 })
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(inner) = self.on_done.take() {
            inner.delivered();
        }
    }
}

type Answer = (StatusCode, Value);

/// The request's side of the connection: dropped before the reply is handed
/// over, the caller is gone (`res.on('close')`).
struct Watch {
    gone: Arc<AtomicBool>,
    call: Arc<Mutex<Option<Arc<Call>>>>,
    answered: bool,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        self.gone.store(true, Ordering::SeqCst);
        if let Some(call) = lock(&self.call).as_ref() {
            let state = lock(&call.state);
            if state.started && !state.settled && !call.unqueued {
                drop(state);
                call.abandoned();
            }
        }
    }
}

async fn serve(inner: Arc<Inner>, req: Request<Incoming>) -> Result<Response<Reply>, Infallible> {
    let gone = Arc::new(AtomicBool::new(false));
    let slot = Arc::new(Mutex::new(None));
    let mut watch = Watch {
        gone: gone.clone(),
        call: slot.clone(),
        answered: false,
    };
    let (tx, rx) = oneshot::channel::<Answer>();
    tokio::spawn(handle(inner.clone(), req, gone, slot, tx));
    // The handler always answers or is cut off by the connection closing.
    let (status, value) = rx.await.unwrap_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "Tool call failed" }),
    ));
    watch.answered = true;
    let data = Bytes::from(js::stringify(&value));
    let mut res = Response::new(Reply {
        len: data.len() as u64,
        data: Some(data),
        on_done: Some(inner),
    });
    *res.status_mut() = status;
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

/// Hands the answer to the connection. A closed one gets nothing and no
/// `delivered`: Node's end callback never fires on a destroyed response.
fn reply(tx: oneshot::Sender<Answer>, status: StatusCode, value: Value) {
    let _ = tx.send((status, value));
}

async fn handle(
    inner: Arc<Inner>,
    req: Request<Incoming>,
    gone: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<Arc<Call>>>>,
    tx: oneshot::Sender<Answer>,
) {
    match answer(&inner, req, gone.clone(), &slot).await {
        Ok(Some(answer)) => reply(tx, answer.0, answer.1),
        // The result was ready but its caller left: let the owner keep it.
        Ok(None) => {}
        Err(Fault::Refusal { message, code }) => {
            let mut body = json!({ "error": message });
            if let Some(code) = code {
                body["code"] = Value::from(code);
                body["executed"] = Value::from(false);
            }
            reply(tx, StatusCode::BAD_REQUEST, body);
        }
        Err(Fault::Internal(err)) => {
            tracing::error!(%err, "CLI tool bridge request failed");
            if !gone.load(Ordering::SeqCst) {
                reply(
                    tx,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": "Tool call failed" }),
                );
            }
        }
    }
}

/// Reads the body up to the limit; `None` past it.
async fn read_body(body: Incoming) -> Result<Option<Vec<u8>>, Fault> {
    let mut body = body;
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| Fault::Internal(e.to_string()))?;
        if let Ok(data) = frame.into_data() {
            bytes.extend_from_slice(&data);
            if bytes.len() > BODY_LIMIT {
                return Ok(None);
            }
        }
    }
    Ok(Some(bytes))
}

#[allow(clippy::too_many_lines)]
async fn answer(
    inner: &Arc<Inner>,
    req: Request<Incoming>,
    gone: Arc<AtomicBool>,
    slot: &Mutex<Option<Arc<Call>>>,
) -> Result<Option<Answer>, Fault> {
    let headers = req.headers();
    let supplied = headers
        .get(AUTHORIZATION)
        .map_or(&[][..], HeaderValue::as_bytes);
    let expected = format!("Bearer {}", inner.key);
    let origin = headers.get(ORIGIN).is_some_and(|o| !o.is_empty());
    if origin
        || supplied.len() != expected.len()
        || !bool::from(supplied.ct_eq(expected.as_bytes()))
    {
        return Ok(Some((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid agent capability" }),
        )));
    }
    if !inner.active() {
        return Ok(Some((
            StatusCode::GONE,
            json!({ "error": "Agent run is no longer active" }),
        )));
    }
    let url = req.uri().to_string();
    if req.method() == Method::GET && url == "/tools" {
        return Ok(Some((
            StatusCode::OK,
            json!({ "tools": inner.list_tools() }),
        )));
    }
    if req.method() != Method::POST || url != "/call" {
        return Ok(Some((
            StatusCode::NOT_FOUND,
            json!({ "error": "Not found" }),
        )));
    }
    // ponytail: Node's `server.requestTimeout` (30 s for the whole request) is
    // approximated by a 30 s cap on the body read, answered 408.
    let Ok(body) = tokio::time::timeout(Duration::from_secs(30), read_body(req.into_body())).await
    else {
        return Ok(Some((
            StatusCode::REQUEST_TIMEOUT,
            json!({ "error": "Request timeout" }),
        )));
    };
    let Some(body) = body? else {
        return Ok(Some((
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "Tool arguments exceed 1 MiB" }),
        )));
    };
    let parsed: Value = serde_json::from_str(&String::from_utf8_lossy(&body))
        .map_err(|_| refusal("Invalid JSON tool call"))?;
    let (mut name, mut args) = parse_call(&parsed)?;
    if name == "call_discovered_tool" && inner.options.advertised_tools.is_some() {
        (name, args) = parse_call(&Value::Object(args))?;
    }

    let tools = (inner.options.tools)();
    let base = inner.options.timeout_ms;
    let budget = base + own_timeout(&name, &args, &tools, inner.options.tool_timeout_floor_ms);
    let unqueued = inner.is_unqueued(&name);
    let call = Arc::new(Call {
        inner: Arc::downgrade(inner),
        unqueued,
        long_wait: inner.options.long_wait.contains(&name),
        budget,
        gone: gone.clone(),
        state: Mutex::new(CallState::default()),
        bounded: watch::Sender::new(false),
        timed_out: watch::Sender::new(None),
        name,
    });
    *lock(slot) = Some(call.clone());
    let name = call.name.clone();

    let handler = tools.iter().find(|t| t.name == name);
    let raw_key = args.get(RETRY_KEY).cloned();
    let client_request_id = raw_key
        .as_ref()
        .and_then(Value::as_str)
        .map(js::trim)
        .unwrap_or_default()
        .to_owned();
    // The tool's own schema may take the key (create_pipeline keeps it across
    // turns); otherwise it is the bridge's alone.
    if raw_key.is_some()
        && handler.is_some_and(|h| {
            !crate::truthy(
                h.parameters
                    .get("properties")
                    .and_then(|p| p.get(RETRY_KEY)),
            )
        })
    {
        // JS delete preserves the remaining properties' insertion order.
        args.shift_remove(RETRY_KEY);
    }
    // An empty key is no key: distinct calls must not share one.
    let request_key =
        (!client_request_id.is_empty() && handler.is_some_and(BridgeTool::retryable) && !unqueued)
            .then(|| format!("{name}\u{0}{client_request_id}"));
    let fingerprint = request_key.as_ref().map_or_else(String::new, |_| {
        let mut rest = args.clone();
        rest.remove(RETRY_KEY);
        crate::recovery::canonical(&Value::Object(rest))
    });
    // A block: the `keyed` guard must not live across an await.
    let (op, ahead) = {
        // Lookup, conflict check and reservation under one `keyed` lock: two
        // simultaneous retries of a key must not both miss and both execute.
        let mut keyed = request_key.as_ref().map(|_| lock(&inner.keyed));
        let earlier = request_key
            .as_ref()
            .zip(keyed.as_deref())
            .and_then(|(k, keyed)| {
                keyed
                    .iter()
                    .find(|(key, _)| key == k)
                    .map(|(_, e)| (e.op.clone(), e.fingerprint.clone(), e.call.clone()))
            });
        if let Some((_, earlier_fingerprint, _)) = &earlier
            && *earlier_fingerprint != fingerprint
        {
            return Err(coded(
                format!(
                    "clientRequestId \"{client_request_id}\" was already used for a different {name} call in this run. Use a new clientRequestId for new work."
                ),
                "CLIENT_REQUEST_ID_REUSED",
            ));
        }

        // The queue wait clock starts when the call ahead is done or expired. A
        // joining retry has none: it is bounded by the execution clock below.
        if let Some((earlier_op, _, earlier_call)) = earlier {
            drop(keyed);
            lock(&call.state).joined = true;
            call.arm(budget);
            let (inner, call, request_key) = (
                inner.clone(),
                call.clone(),
                request_key.clone().unwrap_or_default(),
            );
            let op = spawn_op(async move {
                match earlier_op.await {
                    Ok(result) => with_replay_note(result),
                    // The first call was dropped before it ran (its caller left
                    // while it queued): nothing happened, so this request runs it
                    // itself rather than inheriting that cancellation.
                    Err(err) => {
                        if earlier_call.started()
                            || lock(&call.state).expired
                            || call.gone.load(Ordering::SeqCst)
                        {
                            return Err(err);
                        }
                        let (own, _) = inner.enqueue(&call, args);
                        inner.remember(
                            &mut lock(&inner.keyed),
                            &request_key,
                            own.clone(),
                            fingerprint,
                            &call,
                        );
                        own.await
                    }
                }
            });
            (op, None)
        } else {
            let (op, ahead) = if unqueued {
                let (inner, call) = (inner.clone(), call.clone());
                let op = spawn_op(async move { run(&inner, &call, args).await });
                (op, watch::Sender::new(true).subscribe())
            } else {
                inner.enqueue(&call, args)
            };
            if let (Some(k), Some(keyed)) = (&request_key, keyed.as_deref_mut()) {
                inner.remember(keyed, k, op.clone(), fingerprint, &call);
            }
            drop(keyed);
            (op, Some(ahead))
        }
    };
    if let Some(mut ahead) = ahead {
        let call = call.clone();
        tokio::spawn(async move {
            if ahead.wait_for(|done| *done).await.is_ok() {
                let idle = {
                    let state = lock(&call.state);
                    !state.started && !state.expired
                };
                if idle {
                    call.arm(base);
                }
            }
        });
    }
    {
        let (op, call) = (op.clone(), call.clone());
        tokio::spawn(async move {
            let _ = op.await;
            call.bound();
        });
    }
    let mut timed_out = call.timed_out.subscribe();
    let outcome = tokio::select! {
        result = op => result,
        fault = timed_out.wait_for(Option::is_some) => match fault {
            Ok(fault) => Err(Option::clone(&fault).unwrap_or_else(|| Fault::Internal("timeout lost".into()))),
            Err(e) => Err(Fault::Internal(e.to_string())),
        },
    };
    call.clear_deadline();
    inner.release_approval(&call);
    let result = outcome?;
    // The caller gave up (transport timeout, cancel) while the tool ran; a
    // write now goes nowhere, so let the owner keep what it would lose.
    if gone.load(Ordering::SeqCst) {
        if let Some(hook) = &inner.options.undelivered {
            hook(&name);
        }
        inner.delivered();
        return Ok(None);
    }
    Ok(Some((StatusCode::OK, result)))
}

/// `{ ...result, content: [note, ...result.content] }`.
fn with_replay_note(mut result: Value) -> Result<Value, Fault> {
    let Some(Value::Array(content)) = result.get("content") else {
        return Err(Fault::Internal("result.content is not iterable".into()));
    };
    let mut joined = vec![json!({ "type": "text", "text": REPLAY_NOTE })];
    joined.extend(content.iter().cloned());
    result["content"] = Value::Array(joined);
    Ok(result)
}

/// A running bridge. A run-local capability, never an API/admin credential.
pub struct CliToolBridge {
    pub url: String,
    pub key: String,
    inner: Arc<Inner>,
    shutdown: CancellationToken,
    server: Shared<BoxFuture<'static, ()>>,
}

impl CliToolBridge {
    /// The names `GET /tools` lists right now.
    #[must_use]
    pub fn tool_names(&self) -> Vec<String> {
        self.inner
            .list_tools()
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    /// The serialised call is waiting for (or done waiting for) a permission
    /// decision: its execution clock pauses, then restarts in full.
    pub fn set_approval_waiting(&self, waiting: bool) {
        let call = lock(&self.inner.approval_call).clone();
        if let Some(call) = call {
            call.change(waiting);
        }
    }

    /// Ends a pending approval wait with an explicit refusal; false when no
    /// call is waiting.
    #[must_use]
    pub fn end_approval_wait(&self, reason: &str) -> bool {
        let call = lock(&self.inner.approval_call).clone();
        call.is_some_and(|call| call.end(reason))
    }

    /// Cuts every connection and stops listening; idempotent.
    pub async fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.shutdown.cancel();
        self.server.clone().await;
    }
}

/// `startCliToolBridge`: listens on an ephemeral loopback port with a fresh
/// 256-bit capability key.
///
/// # Errors
/// The listener could not be bound or the system RNG failed.
pub async fn start(options: BridgeOptions) -> std::io::Result<CliToolBridge> {
    let mut raw = [0u8; 32];
    getrandom(&mut raw)?;
    let key = raw.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let (_, idle) = watch::channel(true);
    let inner = Arc::new(Inner {
        options,
        key: key.clone(),
        closed: AtomicBool::new(false),
        queue: Mutex::new(async {}.boxed().shared()),
        queue_bounded: Mutex::new(idle),
        keyed: Mutex::new(Vec::new()),
        next_id: AtomicU64::new(0),
        approval_call: Mutex::new(None),
    });
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(accept(listener, inner.clone(), shutdown.clone()));
    Ok(CliToolBridge {
        url,
        key,
        inner,
        shutdown,
        server: async move {
            let _ = server.await;
        }
        .boxed()
        .shared(),
    })
}

/// 32 random bytes from the OS (`randomBytes(32)`).
fn getrandom(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read as _;
    std::fs::File::open("/dev/urandom")?.read_exact(buf)
}

async fn accept(listener: TcpListener, inner: Arc<Inner>, shutdown: CancellationToken) {
    let mut connections = JoinSet::new();
    loop {
        let socket = tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => socket,
                Err(_) => continue,
            },
        };
        let (inner, shutdown) = (inner.clone(), shutdown.clone());
        connections.spawn(async move {
            let service = service_fn(move |req| serve(inner.clone(), req));
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10));
            let conn = builder.serve_connection(TokioIo::new(socket), service);
            // Dropping the connection drops its pending requests (`closeAllConnections`).
            tokio::select! {
                () = shutdown.cancelled() => {}
                result = conn => if let Err(err) = result {
                    tracing::debug!(%err, "CLI tool bridge connection ended with an error");
                },
            }
        });
        while connections.try_join_next().is_some() {}
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_call_matches_zod_messages() {
        let msg = |v: Value| match parse_call(&v) {
            Err(Fault::Refusal { message, .. }) => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            msg(json!([])),
            "Invalid tool call: Invalid input: expected object, received array"
        );
        assert_eq!(
            msg(json!({ "x": 1, "name": 2, "arguments": 3 })),
            "Invalid tool call: Invalid input: expected string, received number; Invalid input: expected record, received number; Unrecognized key: \"x\""
        );
        assert_eq!(
            msg(json!({ "name": "", "a": 1, "b": 2 })),
            "Invalid tool call: Too small: expected string to have >=1 characters; Unrecognized keys: \"a\", \"b\""
        );
        assert!(parse_call(&json!({ "name": "t" })).is_ok_and(|(n, a)| n == "t" && a.is_empty()));
    }

    #[test]
    fn own_timeout_takes_the_largest_of_request_default_and_metadata() {
        let mut tool = BridgeTool::new(
            "shell__run",
            "",
            json!({ "type": "object", "properties": { "timeout": { "default": 60 } } }),
        );
        let args = |v: Value| v.as_object().cloned().unwrap_or_default();
        assert!(
            (own_timeout(
                "shell__run",
                &args(json!({})),
                std::slice::from_ref(&tool),
                0.0
            ) - 60.0)
                .abs()
                < f64::EPSILON
        );
        assert!(
            (own_timeout(
                "shell__run",
                &args(json!({ "timeout": 10 })),
                std::slice::from_ref(&tool),
                100.0
            ) - 100.0)
                .abs()
                < f64::EPSILON
        );
        // A non-number request does not fall back to the default (`??`).
        assert!(
            own_timeout(
                "shell__run",
                &args(json!({ "timeout": "9" })),
                std::slice::from_ref(&tool),
                0.0
            )
            .abs()
                < f64::EPSILON
        );
        tool.execution_timeout_ms = Some(Arc::new(|_| Some(200.0)));
        assert!(
            (own_timeout("shell__run", &args(json!({})), &[tool], 0.0) - 200.0).abs()
                < f64::EPSILON
        );
        assert!(own_timeout("other", &args(json!({})), &[], 50.0).abs() < f64::EPSILON);
    }
}
