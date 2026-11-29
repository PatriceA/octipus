//! The process side of `CLIAgentWorker.executeCLI` (src/core/cli-agent-worker.ts):
//! spawn the vendor CLI, feed its prompt, parse its JSONL stdout, answer its
//! permission requests over stdin, and classify how the run ended.
//!
//! Not here (the worker/gateway items own them): session store and resume
//! retries, steering and live guidance, turn and token budgets, usage
//! accounting, prompt dumps, runtime-credential masking and the scratch
//! directory. The worker maps [`RunResult::Stopped`] to its abort path.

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

use super::args::{BuiltCommand, agy_isolation_error};
use super::command::js_prefix;
use super::parser::{CliOutputParser, CliSignal, is_codex_hook_trust_warning};

/// Characters of stderr kept for the failure diagnostic.
const STDERR_TAIL: usize = 8192;
/// SIGTERM grace before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);

/// Answers one Claude `control_request` (the stdio permission tool) with the
/// `control_response` line to write back.
pub type PermissionFn =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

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

/// Run state shared by the event handlers.
struct State<'p, F: FnMut(CliSignal)> {
    parser: &'p mut CliOutputParser,
    on_signal: F,
    text: String,
    run_error: Option<String>,
    stopped: Option<String>,
    isolation_verified: bool,
    agy_result_received: bool,
    consecutive_non_json: u32,
    non_json_warned: bool,
}

impl<F: FnMut(CliSignal)> State<'_, F> {
    fn drain(&mut self) {
        for s in self.parser.drain_signals() {
            if let CliSignal::RunError(reason) = &s
                && self.run_error.is_none()
            {
                self.run_error = Some(reason.clone());
            }
            (self.on_signal)(s);
        }
    }

    fn emit(&mut self, kind: &'static str, data: Value) {
        (self.on_signal)(CliSignal::Emit { kind, data });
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

    /// `this.stop()`: the first reason wins.
    fn stop(&mut self, reason: String) {
        self.stopped.get_or_insert(reason);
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
#[allow(clippy::too_many_lines)] // one event loop, as executeCLI's handlers
pub async fn run_cli(
    spec: &RunSpec,
    parser: &mut CliOutputParser,
    permission: Option<PermissionFn>,
    on_signal: impl FnMut(CliSignal),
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
    let mut stdin = StdinWriter::new(child.stdin.take());
    if let Some(prompt) = &built.stdin_prompt {
        stdin.send(prompt.clone());
    }
    if !built.keep_stdin_open {
        stdin.finish();
    }
    let mut stdout = BufReader::new(child.stdout.take().ok_or("CLI stdout unavailable")?);
    let mut stderr_pipe = child.stderr.take().ok_or("CLI stderr unavailable")?;

    let mut st = State {
        parser,
        on_signal,
        text: String::new(),
        run_error: None,
        stopped: None,
        isolation_verified: !spec.octipus_tools_only,
        agy_result_received: false,
        consecutive_non_json: 0,
        non_json_warned: false,
    };
    let mut pending: FuturesUnordered<BoxFuture<'static, Result<Value, String>>> =
        FuturesUnordered::new();
    let deadline = spec.timeout.map(|t| Instant::now() + t);
    let mut kill_at: Option<Instant> = None;
    let (mut stdout_done, mut stderr_done, mut terminated) = (false, false, false);
    let mut status = None;
    let mut line = Vec::new();
    let mut tail_line = String::new();
    let mut stderr = String::new();
    let mut ebuf = [0u8; 4096];

    loop {
        if st.stopped.is_some() && kill_at.is_none() && !terminated {
            // `stop()`: close stdin, SIGTERM, SIGKILL after the grace period.
            terminated = true;
            stdin.close();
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
                let event = match parsed {
                    Ok(Value::Null) | Err(_) => {
                        st.consecutive_non_json += 1;
                        if st.consecutive_non_json >= 5 && !st.non_json_warned {
                            st.non_json_warned = true;
                            st.emit("observation", json!({ "type": "warning",
                                "message": format!("CLI {} is emitting non-JSON output; results may be incomplete", spec.display_name),
                                "sample": js_prefix(text, 200) }));
                        }
                        continue;
                    }
                    Ok(v) => v,
                };
                if !st.verify_isolation(spec, &cwd, &event) {
                    continue;
                }
                let kind = event.get("type").and_then(Value::as_str);
                if built.keep_stdin_open && kind == Some("control_request") {
                    let answer = permission.clone();
                    let request = event.clone();
                    pending.push(Box::pin(async move {
                        match answer {
                            Some(f) => f(request).await,
                            None => Err("no permission handler".into()),
                        }
                    }));
                    continue;
                }
                st.consecutive_non_json = 0;
                st.parse(&event, &spec.adapter);
                if built.keep_stdin_open && kind == Some("result") {
                    // No live guidance queued here: the turn is over.
                    stdin.finish();
                }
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
                if stopped_now { continue; }
                match answer {
                    Ok(response) => stdin.send(serde_json::to_string(&response).unwrap_or_default() + "\n"),
                    Err(e) => {
                        let reason = format!("CLI permission protocol failed: {e}");
                        st.run_error.get_or_insert(reason.clone());
                        st.stop(reason);
                    }
                }
            }
            () = async { if let Some(d) = deadline { sleep_until(d).await } else { std::future::pending().await } }, if !stopped_now => {
                let ms = spec.timeout.unwrap_or_default().as_millis();
                st.stop(format!("CLI agent {} timed out after {ms}ms of active work", spec.display_name));
            }
            () = async { if let Some(k) = kill_at { sleep_until(k).await } else { std::future::pending().await } } => {
                kill_at = None;
                if let Some(pid) = pid { let _ = kill_process_group(pid, Signal::KILL); }
            }
        }
    }
    drop(stdin);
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

    if !tail_line.trim().is_empty() {
        match serde_json::from_str::<Value>(&tail_line) {
            Ok(event) if !event.is_null() => {
                if st.verify_isolation(spec, &cwd, &event) {
                    st.parse(&event, &spec.adapter);
                }
            }
            _ => {
                if st.text.is_empty() {
                    st.text = octipus_models::js::trim(&tail_line).to_owned();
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
        && !st.agy_result_received
        && st.run_error.is_none()
        && st.stopped.is_none()
        && exit_code == Some(0)
    {
        st.run_error =
            Some("Antigravity exited without a terminal result; completion is unverified.".into());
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
        let diagnostic: Vec<&str> = stderr
            .split('\n')
            .filter(|l| !is_codex_hook_trust_warning(l))
            .collect();
        let diagnostic = octipus_models::js::trim(&diagnostic.join("\n")).to_owned();
        let len = utf16_len(&diagnostic);
        let diagnostic =
            &diagnostic[octipus_models::js::utf16_to_byte(&diagnostic, len.saturating_sub(1000))..];
        let reason = match (&signal, exit_code) {
            (Some(s), _) => format!("signal {s}"),
            (None, Some(c)) => format!("code {c}"),
            (None, None) => "code unknown".into(),
        };
        let diagnostic = if diagnostic.is_empty() {
            "no failure diagnostic reported"
        } else {
            diagnostic
        };
        RunResult::Failed(format!(
            "CLI {} exited with {reason}: {diagnostic}",
            built.binary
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
    })
}
