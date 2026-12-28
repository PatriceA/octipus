//! The process side of `CLIAgentWorker.executeCLI` (src/core/cli-agent-worker.ts):
//! spawn the vendor CLI, feed its prompt, parse its JSONL stdout, answer its
//! permission requests over stdin, and classify how the run ended.
//!
//! The worker layer (session store and resume retries, steering and live
//! guidance, turn and token budgets, usage accounting, prompt dumps, the
//! scratch directory) is [`super::worker`]; it drives a run through
//! [`RunHooks`] and a [`Control`] channel. [`RunSpec::mask`] is the run's
//! runtime-credential masking. The worker maps [`RunResult::Stopped`] to its
//! abort path.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use octipus_models::js::utf16_len;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use super::acp::AcpClient;
use super::args::{BuiltCommand, agy_isolation_error};
use super::codex_app::{CodexApp, NativeApproval, Step};
use super::command::js_prefix;
use super::parser::{CliOutputParser, CliSignal, is_codex_hook_trust_warning};
use super::vendors::{grok_tool_isolation_error, muse_protocol_step, vibe_answer};
use crate::credential_redaction::redact_credential_data;

/// Characters of stderr kept for the failure diagnostic.
const STDERR_TAIL: usize = 8192;
/// SIGTERM grace before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Bound the wait for Codex to finish an interrupted turn before stopping it.
const CODEX_INTERRUPT_GRACE: Duration = Duration::from_secs(2);
/// Node's `hardTimeout` poll interval.
const ACTIVE_CHECK: Duration = Duration::from_millis(250);
/// [`RunHooks::poll`]'s interval (`contextTimer`).
const POLL: Duration = Duration::from_secs(5);

/// Answers one Claude `control_request` (the stdio permission tool) with the
/// `control_response` line to write back.
pub type PermissionFn =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

/// The run's active time so far.
pub type ActiveClock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// One CLI invocation.
pub struct RunSpec {
    /// The adapter key (`Claude Code`, `Codex CLI`, `Antigravity`).
    pub adapter: String,
    /// The tool's display name (`CLIToolConfig.name`).
    pub display_name: String,
    pub built: BuiltCommand,
    /// The run's environment before the adapter's additions (`cliEnvFor`).
    pub base_env: Vec<(String, String)>,
    /// The agent's working directory (the default process cwd).
    pub workspace_cwd: PathBuf,
    /// The vendor must prove scoped tool isolation (`octipusToolsOnly`).
    pub octipus_tools_only: bool,
    /// Antigravity resume: the conversation init must report.
    pub expected_conversation: Option<String>,
    /// `config.timeout`; `None` is unlimited.
    pub timeout: Option<Duration>,
    /// The run's active time (`elapsed()`, approval and delegation pauses
    /// excluded), checked against `timeout` every 250 ms as Node's
    /// `hardTimeout` does; `None` measures this invocation's wall clock.
    pub active: Option<ActiveClock>,
    /// Runtime credential values (`environmentCredentialOptions().mask`):
    /// masked in every event, the non-JSON sample, the trailing text and stderr.
    pub mask: Vec<String>,
    /// `bufferOutput`: the CLI prints its whole result at exit (Mistral Vibe),
    /// parsed once the process closes.
    pub buffer_output: bool,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunResult {
    /// The answer, or `(no response)`.
    Completed(String),
    /// The CLI reported a failure or exited unsuccessfully.
    Failed(String),
    /// The runner stopped the CLI (isolation breach, timeout, permission
    /// protocol failure); `text` is what was captured before.
    Stopped { reason: String, text: String },
}

/// A finished run.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub result: RunResult,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub stderr: String,
    /// `getSideEffectCounters()`.
    pub counters: Option<Value>,
    /// The answer text captured, before any `(no response)` default.
    pub text: String,
    /// The first failure the CLI (or the runner: isolation, permission
    /// protocol) reported, whether or not the run was stopped.
    pub run_error: Option<String>,
}

/// What a [`RunHooks`] callback asks the runner to do, applied in order.
#[derive(Debug)]
enum IoCmd {
    Write(String),
    EndStdin,
    Steer(String, String),
    Stop(String),
    Timer(Option<Duration>),
}

/// The runner's side of a hook callback: stdin, stop and one timer.
#[derive(Debug, Default)]
pub struct RunIo {
    cmds: Vec<IoCmd>,
    stdin_open: bool,
    stopped: bool,
}

impl RunIo {
    /// Queues `data` on the CLI's stdin.
    pub fn write(&mut self, data: String) {
        if self.stdin_open {
            self.cmds.push(IoCmd::Write(data));
        }
    }

    /// Hands a message to a CLI that takes them while it works (Codex over
    /// its app-server); `id` comes back in its read receipt.
    pub fn steer(&mut self, id: String, text: String) {
        if self.stdin_open {
            self.cmds.push(IoCmd::Steer(id, text));
        }
    }

    /// `stdin.end()`: queued writes still go out, then stdin closes.
    pub fn end_stdin(&mut self) {
        self.stdin_open = false;
        self.cmds.push(IoCmd::EndStdin);
    }

    /// `stop()`; the first reason wins.
    pub fn stop(&mut self, reason: String) {
        self.stopped = true;
        self.cmds.push(IoCmd::Stop(reason));
    }

    /// Arms (or with `None` clears) the hooks' one timer.
    pub fn set_timer(&mut self, after: Option<Duration>) {
        self.cmds.push(IoCmd::Timer(after));
    }

    /// `stdin.writable && !stdin.writableEnded`.
    #[must_use]
    pub const fn stdin_open(&self) -> bool {
        self.stdin_open
    }

    /// The run is being stopped.
    #[must_use]
    pub const fn stopped(&self) -> bool {
        self.stopped
    }
}

/// What the runner does with an event after [`RunHooks::before_parse`].
pub enum Before {
    /// Parse the event as it is.
    Parse,
    /// Parse this replacement instead.
    Replace(Value),
    /// Drop it (`continue` in executeCLI's handler).
    Skip,
}

/// The worker's view into a running CLI. Every callback runs on the run's
/// event loop, so state shared with [`Control`] senders is the hook's own.
pub trait RunHooks {
    /// The process started; stdin holds the prompt.
    fn spawned(&mut self, _io: &mut RunIo) {}
    /// A masked, isolation-checked stdout event, before it is parsed.
    fn before_parse(&mut self, _event: &Value, _io: &mut RunIo) -> Before {
        Before::Parse
    }
    /// The same event after the parser saw it.
    fn after_parse(&mut self, _event: &Value, _io: &mut RunIo) {}
    /// A parser emission or callback, or a runner warning.
    fn signal(&mut self, signal: CliSignal, io: &mut RunIo);
    /// After each handled stdout line, a control message or the timer.
    fn settle(&mut self, _io: &mut RunIo) {}
    /// A permission request was answered on stdin.
    fn answered(&mut self, _io: &mut RunIo) {}
    /// The timer set through [`RunIo::set_timer`] fired.
    fn timer(&mut self, _io: &mut RunIo) {}
    /// Every 5 s while the CLI runs (Codex's live context reading).
    fn poll(&mut self, _io: &mut RunIo) {}
    /// Whether the hooks close stdin at the end of a turn themselves; the
    /// runner otherwise ends it on a stream-json `result`.
    fn owns_stdin(&self) -> bool {
        false
    }
}

/// A message to a running CLI from outside its event loop.
#[derive(Debug, Clone)]
pub enum Control {
    /// Re-run [`RunHooks::settle`] (new steering was queued).
    Wake,
    /// `stop()` with this reason.
    Stop(String),
}

/// [`run_cli`]'s hooks: forward every signal.
struct FnHooks<F: FnMut(CliSignal)>(F);

impl<F: FnMut(CliSignal)> RunHooks for FnHooks<F> {
    fn signal(&mut self, signal: CliSignal, _io: &mut RunIo) {
        (self.0)(signal);
    }
}

fn signal_name(n: i32) -> String {
    match n {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        3 => "SIGQUIT".into(),
        5 => "SIGTRAP".into(),
        6 => "SIGABRT".into(),
        9 => "SIGKILL".into(),
        11 => "SIGSEGV".into(),
        13 => "SIGPIPE".into(),
        15 => "SIGTERM".into(),
        n => format!("SIG{n}"),
    }
}

/// The client of an agent that is spoken to over JSON-RPC. It turns the
/// agent's messages into events of the format the parser knows.
enum Client {
    Codex(CodexApp),
    Acp(AcpClient),
}

impl Client {
    fn of(built: &BuiltCommand) -> Option<Self> {
        let codex = built.codex_app.clone().map(CodexApp::new).map(Self::Codex);
        codex.or_else(|| built.acp.clone().map(AcpClient::new).map(Self::Acp))
    }

    fn open(&self) -> String {
        match self {
            Self::Codex(_) => CodexApp::open(),
            Self::Acp(_) => AcpClient::open(),
        }
    }

    fn step(&mut self, message: &Value) -> Step {
        match self {
            Self::Codex(c) => c.step(message),
            Self::Acp(c) => c.step(message),
        }
    }

    fn take_approval(
        &mut self,
        message: &Value,
    ) -> Option<(NativeApproval, futures_util::future::AbortRegistration)> {
        match self {
            Self::Codex(app) => app.take_approval(message),
            Self::Acp(_) => None,
        }
    }

    fn finish_approval(&mut self, response: &Value) -> bool {
        match self {
            Self::Codex(app) => app.finish_approval(response),
            Self::Acp(_) => false,
        }
    }

    fn steer(&mut self, id: &str, text: &str) -> Vec<String> {
        match self {
            Self::Codex(c) => c.steer(id, text),
            Self::Acp(c) => c.steer(id, text),
        }
    }

    const fn opened(&self) -> bool {
        match self {
            Self::Codex(c) => c.opened(),
            Self::Acp(c) => c.opened(),
        }
    }

    const fn finished(&self) -> bool {
        match self {
            Self::Codex(c) => c.finished(),
            Self::Acp(c) => c.finished(),
        }
    }

    const fn name(&self) -> &'static str {
        match self {
            Self::Codex(_) => "Codex",
            Self::Acp(c) => c.flavor().name,
        }
    }

    /// What may help when no session opens.
    fn open_hint(&self) -> String {
        match self {
            Self::Codex(_) => String::new(),
            Self::Acp(c) => format!(
                " Octipus needs {} {} or later.",
                c.flavor().name,
                c.flavor().since
            ),
        }
    }
}

/// Run state shared by the event handlers.
#[allow(clippy::struct_excessive_bools)] // executeCLI's handler flags
struct State<'p, H: RunHooks> {
    parser: &'p mut CliOutputParser,
    hooks: &'p mut H,
    stdin: StdinWriter,
    stdin_open: bool,
    timer: Option<Instant>,
    mask: Vec<String>,
    text: String,
    run_error: Option<String>,
    stopped: Option<String>,
    interrupt: Option<(String, Instant)>,
    isolation_verified: bool,
    agy_result_received: bool,
    client: Option<Client>,
    consecutive_non_json: u32,
    non_json_warned: bool,
}

impl<H: RunHooks> State<'_, H> {
    fn io(&self) -> RunIo {
        RunIo {
            cmds: Vec::new(),
            stdin_open: self.stdin_open && self.stopped.is_none(),
            stopped: self.stopped.is_some(),
        }
    }

    /// Applies what a hook callback asked for, in order.
    fn apply(&mut self, io: RunIo) {
        for cmd in io.cmds {
            match cmd {
                IoCmd::Write(data) => {
                    if self.stdin_open && self.stopped.is_none() {
                        self.stdin.send(data);
                    }
                }
                IoCmd::Steer(id, text) => {
                    if let Some(client) = &mut self.client
                        && self.stdin_open
                        && self.stopped.is_none()
                    {
                        for line in client.steer(&id, &text) {
                            self.stdin.send(line);
                        }
                    }
                }
                IoCmd::EndStdin => {
                    self.stdin_open = false;
                    self.stdin.finish();
                }
                IoCmd::Stop(reason) => self.stop(reason),
                IoCmd::Timer(after) => self.timer = after.map(|d| Instant::now() + d),
            }
        }
    }

    fn with_hooks(&mut self, f: impl FnOnce(&mut H, &mut RunIo)) {
        let mut io = self.io();
        f(self.hooks, &mut io);
        self.apply(io);
    }

    fn mask_value(&self, value: Value) -> Value {
        if self.mask.is_empty() {
            value
        } else {
            redact_credential_data(&value, &self.mask)
        }
    }

    fn mask_text(&self, text: &str) -> String {
        match self.mask_value(Value::String(text.to_owned())) {
            Value::String(s) => s,
            _ => text.to_owned(),
        }
    }

    fn drain(&mut self) {
        for s in self.parser.drain_signals() {
            if let CliSignal::RunError(reason) = &s
                && self.run_error.is_none()
            {
                self.run_error = Some(reason.clone());
            }
            self.with_hooks(|h, io| h.signal(s, io));
        }
    }

    fn emit(&mut self, kind: &'static str, data: Value) {
        self.with_hooks(|h, io| h.signal(CliSignal::Emit { kind, data }, io));
    }

    fn parse(&mut self, event: &Value, adapter: &str) {
        let result = self.parser.parse(event, adapter);
        self.drain();
        if let Some(r) = result {
            if r.replace {
                self.text = r.text;
            } else {
                self.text.push_str(&r.text);
            }
        }
    }

    /// One event of a [`Client`]: the hooks and the parser, as for a line of
    /// the CLI's own output.
    fn client_event(&mut self, event: &Value, spec: &RunSpec, cwd: &std::path::Path) {
        if let Some(Client::Acp(acp)) = &self.client
            && event["event"] == "step_update"
            && let Some(reason) = agy_isolation_error(event, cwd, None)
        {
            let reason = reason.replacen("Antigravity", acp.flavor().name, 1);
            self.run_error.get_or_insert(reason.clone());
            self.stop(reason);
            return;
        }
        let mut before = Before::Parse;
        self.with_hooks(|h, io| before = h.before_parse(event, io));
        if !matches!(before, Before::Skip) {
            self.parse(event, &spec.adapter);
            let over = self.client.as_ref().is_some_and(Client::finished);
            if over && !self.hooks.owns_stdin() {
                self.stdin_open = false;
                self.stdin.finish();
            }
            self.with_hooks(|h, io| h.after_parse(event, io));
        }
        self.with_hooks(H::settle);
    }

    /// `this.stop()`: the first reason wins.
    fn stop(&mut self, reason: String) {
        let reason = self.interrupt.take().map_or(reason, |(reason, _)| reason);
        self.stopped.get_or_insert(reason);
    }

    /// Ask an active Codex turn to stop. All other runs use process shutdown.
    fn user_stop(&mut self, reason: String) {
        if self.stopped.is_some() || self.interrupt.is_some() {
            return;
        }
        if self.stdin_open
            && let Some(Client::Codex(client)) = &mut self.client
            && let Some(request) = client.interrupt()
        {
            self.stdin.send(request);
            self.interrupt = Some((reason, Instant::now() + CODEX_INTERRUPT_GRACE));
        } else {
            self.stop(reason);
        }
    }

    fn finish_interrupt(&mut self) {
        if let Some((reason, _)) = self.interrupt.take() {
            self.stop(reason);
        }
    }

    /// `verifyIsolation`: `false` drops the event (and stops the run).
    fn verify_isolation(&mut self, spec: &RunSpec, cwd: &std::path::Path, event: &Value) -> bool {
        if !spec.octipus_tools_only {
            return true;
        }
        let agy = spec.adapter == "Antigravity";
        let event_kind = event.get("event").and_then(Value::as_str);
        // A startup failure can precede init: keep its diagnostics, never success.
        if !self.isolation_verified
            && agy
            && event_kind == Some("result")
            && event
                .get("result")
                .and_then(|r| r.get("status"))
                .is_some_and(|s| s != &json!("SUCCESS"))
        {
            self.parse(event, &spec.adapter);
            self.stop(
                self.run_error
                    .clone()
                    .unwrap_or_else(|| "CLI agent stopped".into()),
            );
            return false;
        }
        let init = if agy {
            event_kind == Some("init")
        } else {
            event.get("type") == Some(&json!("system"))
                && event.get("subtype") == Some(&json!("init"))
        };
        let reason = if !init && !self.isolation_verified {
            Some(format!(
                "{} did not provide verified scoped tool isolation before output.",
                spec.display_name
            ))
        } else if agy {
            agy_isolation_error(event, cwd, spec.expected_conversation.as_deref())
                .map(str::to_owned)
        } else if init {
            grok_tool_isolation_error(event).map(str::to_owned)
        } else {
            None
        };
        if let Some(reason) = reason {
            self.run_error.get_or_insert(reason.clone());
            self.stop(reason);
            return false;
        }
        if agy {
            if self.agy_result_received {
                let reason = "Antigravity emitted activity after its terminal result.".to_owned();
                self.run_error.get_or_insert(reason.clone());
                self.stop(reason);
                return false;
            }
            if event_kind == Some("result") {
                self.agy_result_received = true;
            }
        }
        if init {
            self.isolation_verified = true;
        }
        true
    }
}

/// Owns the CLI's stdin off the event loop, so a CLI that stops reading
/// (full pipe) cannot stall timeout, stop or output handling.
struct StdinWriter {
    tx: Option<mpsc::UnboundedSender<String>>,
    task: Option<JoinHandle<()>>,
}

impl StdinWriter {
    fn new(stdin: Option<ChildStdin>) -> Self {
        let Some(mut stdin) = stdin else {
            return Self {
                tx: None,
                task: None,
            };
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let task = tokio::spawn(async move {
            while let Some(data) = rx.recv().await {
                // EPIPE: the CLI exited before reading; its exit status tells the story.
                if stdin.write_all(data.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    return;
                }
            }
        });
        Self {
            tx: Some(tx),
            task: Some(task),
        }
    }

    fn send(&self, data: String) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(data);
        }
    }

    /// End of input: queued writes still go out, then stdin closes.
    fn finish(&mut self) {
        self.tx = None;
    }

    /// `stop()`: close stdin now, dropping writes still blocked on the pipe.
    fn close(&mut self) {
        self.tx = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for StdinWriter {
    fn drop(&mut self) {
        self.close();
    }
}

/// Removes the adapter's runtime paths however the run ends.
struct Cleanup<'a>(&'a [PathBuf]);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        for path in self.0 {
            // ponytail: best effort, as Node's scratch cleanup; a leftover temp home is swept with its directory.
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Runs one CLI invocation to completion.
///
/// `on_signal` sees every parser emission and callback, and the runner's own
/// `observation` warnings, in order. `permission` answers Claude's stdio
/// permission requests; without it they are refused.
///
/// # Errors
/// The process could not be started.
pub async fn run_cli(
    spec: &RunSpec,
    parser: &mut CliOutputParser,
    permission: Option<PermissionFn>,
    on_signal: impl FnMut(CliSignal),
) -> Result<RunOutcome, String> {
    run_cli_hooked(spec, parser, permission, &mut FnHooks(on_signal), None).await
}

/// `CLI <binary> exited with <reason>: <diagnostic>` — the failure of a run
/// that reported none itself, from its stderr tail.
#[must_use]
pub fn exit_failure(
    binary: &str,
    exit_code: Option<i32>,
    signal: Option<&str>,
    stderr: &str,
) -> String {
    let diagnostic: Vec<&str> = stderr
        .split('\n')
        .filter(|l| !is_codex_hook_trust_warning(l))
        .collect();
    let diagnostic = octipus_models::js::trim(&diagnostic.join("\n")).to_owned();
    let len = utf16_len(&diagnostic);
    let diagnostic =
        &diagnostic[octipus_models::js::utf16_to_byte(&diagnostic, len.saturating_sub(1000))..];
    let reason = match (signal, exit_code) {
        (Some(s), _) => format!("signal {s}"),
        (None, Some(c)) => format!("code {c}"),
        (None, None) => "code unknown".into(),
    };
    let diagnostic = if diagnostic.is_empty() {
        "no failure diagnostic reported"
    } else {
        diagnostic
    };
    format!("CLI {binary} exited with {reason}: {diagnostic}")
}

/// [`run_cli`] driven by the worker layer: `hooks` see every event and
/// signal and may write stdin, stop the run or arm a timer; `control` reaches
/// the run from outside its loop.
///
/// # Errors
/// The process could not be started.
#[allow(clippy::too_many_lines)] // one event loop, as executeCLI's handlers
pub async fn run_cli_hooked<H: RunHooks>(
    spec: &RunSpec,
    parser: &mut CliOutputParser,
    permission: Option<PermissionFn>,
    hooks: &mut H,
    mut control: Option<mpsc::UnboundedReceiver<Control>>,
) -> Result<RunOutcome, String> {
    let built = &spec.built;
    let _cleanup = Cleanup(&built.cleanup_paths);
    let cwd = built
        .cwd
        .clone()
        .unwrap_or_else(|| spec.workspace_cwd.clone());
    let mut child = Command::new(&built.binary)
        .args(&built.args)
        .env_clear()
        .envs(spec.base_env.iter().chain(&built.env).map(|(k, v)| (k, v)))
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // A private group lets cleanup reach native descendants.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Cannot start {}: {e}", built.binary))?;
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    let _noted = pid.map(|pid| crate::shell::left_over::Note::new(pid.as_raw_nonzero().get()));
    let mut stdout = BufReader::new(child.stdout.take().ok_or("CLI stdout unavailable")?);
    let mut stderr_pipe = child.stderr.take().ok_or("CLI stderr unavailable")?;

    let mut st = State {
        parser,
        hooks,
        stdin: StdinWriter::new(child.stdin.take()),
        stdin_open: true,
        timer: None,
        mask: spec.mask.clone(),
        text: String::new(),
        run_error: None,
        stopped: None,
        interrupt: None,
        // Muse's isolation is its per-run config, which muse enforces; it
        // reports none in-stream (`prepareMuseHome`). An ACP agent names no
        // tools either: the client refuses every foreign call that asks, and
        // the first one it sees ends the run (`client_event`).
        isolation_verified: !spec.octipus_tools_only
            || spec.adapter == "Muse Code"
            || built.acp.is_some(),
        agy_result_received: false,
        client: Client::of(built),
        consecutive_non_json: 0,
        non_json_warned: false,
    };
    if let Some(prompt) = &built.stdin_prompt {
        st.stdin.send(prompt.clone());
    }
    if let Some(open) = st.client.as_ref().map(Client::open) {
        st.stdin.send(open);
    }
    // muse serve: input stays open until the turn ends (`museProtocolStep`).
    if !built.keep_stdin_open && built.muse_turn.is_none() && st.client.is_none() {
        st.stdin_open = false;
        st.stdin.finish();
    }
    if spec.buffer_output {
        st.emit("thought", json!({ "status": "running", "message": format!(
            "{} is running. Live progress and iteration counts are unavailable; output arrives when it finishes.",
            spec.display_name) }));
    }
    st.with_hooks(H::spawned);
    let mut pending: FuturesUnordered<BoxFuture<'static, Result<Value, String>>> =
        FuturesUnordered::new();
    let deadline = spec
        .timeout
        .filter(|_| spec.active.is_none())
        .map(|t| Instant::now() + t);
    let codex_limit = built.codex_app.as_ref().and_then(|c| c.open_limit);
    let open_limit = codex_limit.or_else(|| built.acp.as_ref().and_then(|a| a.open_limit));
    let open_by = open_limit.map(|t| Instant::now() + t);
    let mut active_check = tokio::time::interval(ACTIVE_CHECK);
    let mut poll = tokio::time::interval_at(Instant::now() + POLL, POLL);
    let mut kill_at: Option<Instant> = None;
    let (mut stdout_done, mut stderr_done, mut terminated) = (false, false, false);
    let mut status = None;
    let mut line = Vec::new();
    let mut tail_line = String::new();
    // Buffer-at-end tools: the whole stdout, parsed at close.
    let mut raw_stdout = String::new();
    let mut stderr = String::new();
    let mut ebuf = [0u8; 4096];

    loop {
        if st.interrupt.is_some()
            && (stdout_done || st.client.as_ref().is_some_and(Client::finished))
        {
            st.finish_interrupt();
        }
        if st.stopped.is_some() && kill_at.is_none() && !terminated {
            // `stop()`: close stdin, SIGTERM, SIGKILL after the grace period.
            terminated = true;
            st.stdin_open = false;
            st.stdin.close();
            st.timer = None;
            if let Some(pid) = pid {
                // ponytail: ESRCH means it already exited.
                let _ = kill_process_group(pid, Signal::TERM);
            }
            kill_at = Some(Instant::now() + KILL_GRACE);
        }
        // Pipe EOF does not imply process exit: keep timeout/escalation live
        // when a CLI closes its streams before hanging.
        if stdout_done && stderr_done && status.is_some() {
            break;
        }
        let stopped_now = st.stopped.is_some();
        let timer = st.timer;
        let interrupt_by = st.interrupt.as_ref().map(|(_, deadline)| *deadline);
        tokio::select! {
            result = child.wait(), if status.is_none() => {
                status = Some(result.map_err(|e| format!("CLI wait failed: {e}"))?);
            }
            read = stdout.read_until(b'\n', &mut line), if !stdout_done => {
                // A read cut short by another branch keeps its bytes in `line`,
                // so EOF can return 0 with a partial line still buffered.
                if read.unwrap_or(0) == 0 {
                    stdout_done = true;
                    if line.is_empty() {
                        continue;
                    }
                }
                let complete = line.last() == Some(&b'\n');
                let text = String::from_utf8_lossy(&line).into_owned();
                line.clear();
                if spec.buffer_output {
                    if !stopped_now { raw_stdout.push_str(&text); }
                    continue;
                }
                if !complete {
                    // EOF without a newline: the close handler's lineBuffer.
                    if !stopped_now { tail_line.push_str(&text); }
                    continue;
                }
                if stopped_now || octipus_models::js::trim(&text).is_empty() {
                    continue;
                }
                let text = text.trim_end_matches('\n');
                let parsed = serde_json::from_str::<Value>(text);
                if matches!(parsed, Ok(Value::Null)) && !spec.octipus_tools_only && !built.keep_stdin_open {
                    // Node resets the count, then `null.type` throws in the parser.
                    st.consecutive_non_json = 0;
                }
                let (event, redacted_approval) = match parsed {
                    Ok(Value::Null) | Err(_) => {
                        st.consecutive_non_json += 1;
                        if st.consecutive_non_json >= 5 && !st.non_json_warned {
                            st.non_json_warned = true;
                            let sample = js_prefix(&st.mask_text(text), 200).to_owned();
                            st.emit("observation", json!({ "type": "warning",
                                "message": format!("CLI {} is emitting non-JSON output; results may be incomplete", spec.display_name),
                                "sample": sample }));
                        }
                        continue;
                    }
                    Ok(v) if matches!(v["method"].as_str(), Some("item/commandExecution/requestApproval" | "item/fileChange/requestApproval")) => {
                        let masked = st.mask_value(v.clone());
                        let redacted = masked != v;
                        (masked, redacted)
                    }
                    Ok(v) => (st.mask_value(v), false),
                };
                if let Some(client) = &mut st.client {
                    st.consecutive_non_json = 0;
                    if !redacted_approval && let Some((approval, registration)) = client.take_approval(&event) {
                        let permit = permission.clone();
                        pending.push(Box::pin(async move {
                            let response = futures_util::future::Abortable::new(async move {
                                let answer = match permit {
                                    Some(f) => f(approval.request()).await.ok(),
                                    None => None,
                                };
                                approval.reply(answer)
                            }, registration).await;
                            Ok(response.unwrap_or_default())
                        }));
                        continue;
                    }
                    let step = client.step(&event);
                    for line in step.write {
                        st.stdin.send(line);
                    }
                    for event in step.events {
                        st.client_event(&event, spec, &cwd);
                    }
                    continue;
                }
                if !st.verify_isolation(spec, &cwd, &event) {
                    continue;
                }
                if let Some(turn) = &built.muse_turn {
                    let step = muse_protocol_step(&event, turn);
                    if let Some(write) = step.write.filter(|_| st.stdin_open) {
                        st.stdin.send(write);
                    }
                    if step.end {
                        st.stdin_open = false;
                        st.stdin.finish();
                    }
                }
                let mut before = Before::Parse;
                st.with_hooks(|h, io| before = h.before_parse(&event, io));
                let kind = event.get("type").and_then(Value::as_str).map(str::to_owned);
                let kind = kind.as_deref();
                let event = match before {
                    Before::Skip => { st.with_hooks(H::settle); continue; }
                    Before::Replace(v) if kind != Some("control_request") => v,
                    _ => event,
                };
                if built.keep_stdin_open && kind == Some("control_request") {
                    let answer = permission.clone();
                    let request = event.clone();
                    pending.push(Box::pin(async move {
                        match answer {
                            Some(f) => f(request).await,
                            None => Err("no permission handler".into()),
                        }
                    }));
                    st.with_hooks(H::settle);
                    continue;
                }
                st.consecutive_non_json = 0;
                st.parse(&event, &spec.adapter);
                if built.keep_stdin_open && kind == Some("result") && !st.hooks.owns_stdin() {
                    // No live guidance queued here: the turn is over.
                    st.stdin_open = false;
                    st.stdin.finish();
                }
                st.with_hooks(|h, io| { h.after_parse(&event, io); h.settle(io); });
            }
            read = stderr_pipe.read(&mut ebuf), if !stderr_done => {
                match read {
                    Ok(n) if n > 0 => {
                        stderr.push_str(&String::from_utf8_lossy(&ebuf[..n]));
                        let len = utf16_len(&stderr);
                        if len > STDERR_TAIL {
                            let cut = octipus_models::js::utf16_to_byte(&stderr, len - STDERR_TAIL);
                            stderr.drain(..cut);
                        }
                    }
                    _ => stderr_done = true,
                }
            }
            Some(answer) = pending.next(), if !pending.is_empty() => {
                if stopped_now || st.interrupt.is_some() { continue; }
                match answer {
                    Ok(response) if response.is_null() => {}
                    Ok(response) => {
                        // JSON-RPC replies whose request was cancelled or whose
                        // turn ended while the owner was deciding are discarded.
                        if response.get("id").is_some()
                            && !st.client.as_mut().is_some_and(|client| client.finish_approval(&response))
                        {
                            continue;
                        }
                        if st.stdin_open {
                            st.stdin.send(serde_json::to_string(&response).unwrap_or_default() + "\n");
                        }
                        st.with_hooks(|h, io| { h.answered(io); h.settle(io); });
                    }
                    Err(e) => {
                        let reason = format!("CLI permission protocol failed: {e}");
                        st.run_error.get_or_insert(reason.clone());
                        st.stop(reason);
                    }
                }
            }
            message = async { match control.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => {
                match message {
                    Some(Control::Wake) => if !stopped_now { st.with_hooks(H::settle); },
                    Some(Control::Stop(reason)) => st.user_stop(reason),
                    // Every sender is gone: nothing can reach this run any more.
                    None => control = None,
                }
            }
            () = async { if let Some(t) = timer { sleep_until(t).await } else { std::future::pending().await } }, if !stopped_now => {
                st.timer = None;
                st.with_hooks(|h, io| { h.timer(io); h.settle(io); });
            }
            () = async { if let Some(t) = interrupt_by { sleep_until(t).await } else { std::future::pending().await } } => {
                st.finish_interrupt();
            }
            () = async { if let Some(d) = deadline { sleep_until(d).await } else { std::future::pending().await } }, if !stopped_now => {
                let ms = spec.timeout.unwrap_or_default().as_millis();
                st.stop(format!("CLI agent {} timed out after {ms}ms of active work", spec.display_name));
            }
            () = async { if let Some(t) = open_by { sleep_until(t).await } else { std::future::pending().await } }, if !stopped_now && st.client.as_ref().is_some_and(|c| !c.opened()) => {
                let (name, hint) = st.client.as_ref().map_or_else(Default::default, |c| (c.name(), c.open_hint()));
                let reason = format!("{name} did not open a session within {} seconds.{hint}", open_limit.unwrap_or_default().as_secs());
                st.run_error.get_or_insert(reason.clone());
                st.stop(reason);
            }
            _ = poll.tick(), if !stopped_now => {
                st.with_hooks(|h, io| { h.poll(io); h.settle(io); });
            }
            _ = active_check.tick(), if !stopped_now && spec.active.is_some() && spec.timeout.is_some() => {
                if let (Some(active), Some(limit)) = (&spec.active, spec.timeout)
                    && active() >= limit
                {
                    st.stop(format!("CLI agent {} timed out after {}ms of active work", spec.display_name, limit.as_millis()));
                }
            }
            () = async { if let Some(k) = kill_at { sleep_until(k).await } else { std::future::pending().await } } => {
                kill_at = None;
                if let Some(pid) = pid { let _ = kill_process_group(pid, Signal::KILL); }
            }
        }
    }
    st.stdin.close();
    if let (Some(kill_at), Some(pid)) = (kill_at, pid) {
        // The leader exited and the pipes closed inside the grace period, but
        // SIGTERM-resistant descendants may still hold the group: escalate.
        while test_kill_process_group(pid).is_ok() {
            if Instant::now() >= kill_at {
                let _ = kill_process_group(pid, Signal::KILL);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let status = status.ok_or("CLI exit status unavailable")?;
    let exit_code = status.code();
    let signal = std::os::unix::process::ExitStatusExt::signal(&status).map(signal_name);
    let mut stderr = st.mask_text(&stderr);

    if spec.buffer_output {
        // ponytail: Mistral Vibe is the only buffered agent CLI, so its parseOutput is the one applied.
        st.text = vibe_answer(&raw_stdout);
        st.parser
            .post_parse_buffered_events(&spec.display_name, &raw_stdout);
        st.drain();
    } else if !tail_line.trim().is_empty() && st.client.is_none() {
        match serde_json::from_str::<Value>(&tail_line) {
            Ok(event) if !event.is_null() => {
                let event = st.mask_value(event);
                if st.verify_isolation(spec, &cwd, &event) {
                    st.parse(&event, &spec.adapter);
                }
            }
            _ => {
                if st.text.is_empty() {
                    st.text = st.mask_text(octipus_models::js::trim(&tail_line));
                }
            }
        }
    }
    if !st.isolation_verified && st.run_error.is_none() {
        st.run_error = Some(format!(
            "{} did not provide verified scoped tool isolation before completion.",
            spec.display_name
        ));
    }
    if spec.adapter == "Antigravity"
        && st.client.is_none()
        && !st.agy_result_received
        && st.run_error.is_none()
        && st.stopped.is_none()
        && exit_code == Some(0)
    {
        st.run_error =
            Some("Antigravity exited without a terminal result; completion is unverified.".into());
    }
    if let Some(client) = st.client.as_ref().filter(|c| !c.finished())
        && st.run_error.is_none()
        && st.stopped.is_none()
    {
        if exit_code == Some(0) {
            let name = client.name();
            st.run_error = Some(format!(
                "{name} exited before its turn ended; completion is unverified."
            ));
        } else if !client.opened() {
            // An old version does not know the command it was started with.
            stderr.push_str(&client.open_hint());
        }
    }
    let lost = st.parser.open_background_tasks();
    if !lost.is_empty() {
        let note = format!(
            "CLI exited with {} background task(s) still running: {} — their work was lost",
            lost.len(),
            lost.join("; ")
        );
        st.emit("observation", json!({ "type": "warning", "message": note }));
        let sep = if st.text.is_empty() { "" } else { "\n\n" };
        st.text = format!("{}{sep}⚠ {note}", st.text);
    }
    let result = if let Some(reason) = st.stopped.clone() {
        RunResult::Stopped {
            reason,
            text: st.text.clone(),
        }
    } else if let Some(error) = st.run_error.clone() {
        RunResult::Failed(error)
    } else if exit_code != Some(0) || signal.is_some() {
        RunResult::Failed(exit_failure(
            &built.binary,
            exit_code,
            signal.as_deref(),
            &stderr,
        ))
    } else if st.text.is_empty() {
        RunResult::Completed("(no response)".into())
    } else {
        RunResult::Completed(st.text.clone())
    };
    Ok(RunOutcome {
        result,
        exit_code,
        signal,
        stderr,
        counters: st.parser.side_effect_counters(),
        text: st.text,
        run_error: st.run_error,
    })
}
