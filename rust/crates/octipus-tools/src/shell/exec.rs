//! `LocalShellOperations` (src/tools/shell/local-operations.ts): spawn a
//! command, safe by default (tokenised, no shell; `useShell` runs `sh -c`),
//! in the approved working directory, with a scrubbed environment, inside
//! the process sandbox when one is configured, with a managed scratch
//! directory, under one deadline and an optional cancellation flag.
//!
//! The command leads its own process group so the deadline and a
//! cancellation can kill the whole tree; groups still running when this
//! process exits are killed then (`atexit`). Background commands are not:
//! outliving the server is what they are for.
//!
//! Not here: the shell egress proxy (the caller hands an install with an
//! active egress policy to Node) and the SSH transport.

use std::collections::HashSet;
use std::io::{Read, Write as _};
use std::os::fd::AsFd;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use octipus_models::js;
use rustix::event::{PollFd, PollFlags};

use super::sandbox::{self, CliRuntime, SandboxMode, WrapOptions};
use super::temp::ManagedTemp;
use crate::ToolError;
use crate::environment::{Env, host_child_env, os_env, runtime_path, set_all};
use crate::git::{child_env, is_sensitive_env_name};
use crate::workspace_fs::WorkspaceFs;

/// `MAX_OUTPUT_SIZE`: 1 MB (UTF-16 units) per stream.
pub const MAX_OUTPUT_SIZE: usize = 1024 * 1024;
/// A UTF-16 unit takes at most three UTF-8 bytes.
const MAX_OUTPUT_BYTES: usize = MAX_OUTPUT_SIZE * 3;
/// How long a killed group's pipes may stay open before the call returns.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// Which stream a chunk came from (`onData`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

pub type OnData = Arc<dyn Fn(Stream, &[u8]) + Send + Sync>;

/// `ShellOperations.exec` options (`ShellEnvOptions` included). `None`
/// fields are absent in Node.
#[derive(Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // Node's option flags
pub struct ExecOptions {
    pub timeout: Option<Duration>,
    /// Laid over the inherited environment.
    pub env: Env,
    pub on_data: Option<OnData>,
    /// The run's cancellation (`AbortSignal`).
    pub abort: Option<Arc<AtomicBool>>,
    /// `useShell`: `sh -c`, audited.
    pub unsafe_shell: bool,
    pub allow_network: bool,
    /// The run's sandbox mode (an environment's), else `security.shellSandbox`.
    pub sandbox_mode: SandboxMode,
    pub inherit_host_identity: bool,
    /// Trusted transport input written to stdin.
    pub input: Option<String>,
    pub allow_host_usb: bool,
    /// Approved directories for cwd, including a normalised leading `cd`.
    pub allowed_cwd_roots: Option<Vec<String>>,
    /// `Some(true)`: the host agent may be forwarded.
    pub allow_host_ssh_agent: Option<bool>,
    /// `security.shellSshAgent`.
    pub ssh_agent_enabled: bool,
    pub unset_env: Vec<String>,
    pub extra_read_write: Vec<String>,
    pub extra_read_only: Vec<String>,
    /// `approvedCliRuntimes()` (mounted into the sandbox).
    pub cli_runtimes: Vec<CliRuntime>,
    /// Run before the command inside the sandbox: the egress bridge
    /// launcher (`bridgedArgv`, [`super::bridge::bridged_prefix`]).
    pub argv_prefix: Vec<String>,
}

/// `ShellExecResult`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)] // Node's result flags
pub struct ShellExecResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// Killed by us, for either reason below.
    pub killed: bool,
    pub timed_out: bool,
    pub aborted: bool,
    /// `SIGKILL` etc. when the process died from a signal.
    pub signal: Option<&'static str>,
    /// `markToolNotExecuted`: cancelled before anything was spawned.
    pub not_executed: bool,
}

fn not_executed(msg: impl Into<String>) -> ToolError {
    ToolError::NotExecuted(msg.into())
}

/// Node's fs error text: `ENOENT: no such file or directory, stat '<path>'`.
#[must_use]
pub fn node_fs_error(e: &std::io::Error, syscall: &str, path: &str) -> String {
    let (code, text) = errno_name(e);
    format!("{code}: {text}, {syscall} '{path}'")
}

fn errno_name(e: &std::io::Error) -> (&'static str, &'static str) {
    match e.raw_os_error() {
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        Some(libc::ENAMETOOLONG) => ("ENAMETOOLONG", "name too long"),
        Some(libc::ENOEXEC) => ("ENOEXEC", "exec format error"),
        Some(libc::E2BIG) => ("E2BIG", "argument list too long"),
        Some(libc::EPERM) => ("EPERM", "operation not permitted"),
        _ => ("EIO", "i/o error"),
    }
}

/// `accessSync(path, X_OK)`.
#[must_use]
pub fn executable(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

/// `posixShellArgv(command)` off Windows.
#[must_use]
pub fn posix_shell_argv(command: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), command.to_owned()]
}

fn signal_name(n: i32) -> Option<&'static str> {
    Some(match n {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        _ => return None,
    })
}

// ─── Reaping ────────────────────────────────────────────────────────────────

/// Process groups `exec` started and has not reaped yet.
fn live_groups() -> &'static Mutex<HashSet<i32>> {
    static GROUPS: OnceLock<Mutex<HashSet<i32>>> = OnceLock::new();
    GROUPS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Kill every group a foreground command still holds (Node's `exit`
/// handler). The server calls it when the shutdown signal arrives and again
/// once it has stopped; a stopped backend
/// must not leave `npm test` running with its pipes on a dead parent.
pub fn reap_live_groups() {
    let groups = std::mem::take(&mut *live_groups().lock().unwrap_or_else(PoisonError::into_inner));
    for gid in groups {
        kill_group(gid);
    }
}

/// `killProcessTree(pid)`: SIGKILL the whole group (errors ignored: gone).
fn kill_group(pid: i32) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid) {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
}

struct Tracked(i32);

impl Tracked {
    fn new(pid: i32) -> Self {
        live_groups()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pid);
        Self(pid)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        live_groups()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

// ─── The child's environment and working directory ─────────────────────────

/// `childEnv(options)`: the scrubbed (or host-identity) environment without
/// `unsetEnv`, `npm_config_store_dir` defaulted, `env` laid over it, and no
/// SSH agent unless allowed.
#[must_use]
pub fn build_child_env(options: &ExecOptions) -> Env {
    let mut env = if options.inherit_host_identity {
        host_child_env()
    } else {
        os_env(child_env())
    };
    if !env.iter().any(|(k, _)| k == "npm_config_store_dir") {
        env.push(("npm_config_store_dir".into(), package_store_path().into()));
    }
    env.retain(|(k, _)| !options.unset_env.contains(k));
    set_all(&mut env, options.env.iter().cloned());
    if options.allow_host_ssh_agent == Some(false)
        || options.unset_env.iter().any(|k| k == "SSH_AUTH_SOCK")
    {
        env.retain(|(k, _)| k != "SSH_AUTH_SOCK" && k != "SSH_AGENT_PID");
    }
    env
}

/// `packageStorePath()`: inside the sandbox's private /tmp.
#[must_use]
pub fn package_store_path() -> &'static str {
    "/tmp/octipus-pnpm-store"
}

/// `approvedCwd`: a leading `cd` must not make an unapproved host path the
/// sandbox's writable root.
fn approved_cwd(cwd: &str, options: &ExecOptions) -> Result<String, ToolError> {
    let Some(roots) = &options.allowed_cwd_roots else {
        return Ok(cwd.to_owned());
    };
    if let Some((root, extras)) = roots.split_first()
        && let Ok(resolved) = WorkspaceFs::with_root(root, extras).resolve(cwd)
    {
        return Ok(resolved);
    }
    Err(not_executed(
        "Working directory is outside approved workspace directories",
    ))
}

/// `assertCwd`: diagnose a missing cwd before spawn can misattribute ENOENT.
fn assert_cwd(cwd: &str) -> Result<(), ToolError> {
    match std::fs::metadata(cwd) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(not_executed(format!("cwd is not a directory: {cwd}"))),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            Err(not_executed(format!("cwd not found: {cwd}")))
        }
        Err(e) => Err(not_executed(format!(
            "cwd unavailable: {cwd}: {}",
            node_fs_error(&e, "stat", cwd)
        ))),
    }
}

/// `sshAgentFor(options)`.
fn ssh_agent_for(options: &ExecOptions) -> Result<Option<sandbox::SshAgent>, ToolError> {
    sandbox::shell_ssh_agent(
        options.allow_host_ssh_agent != Some(true)
            || options.unset_env.iter().any(|k| k == "SSH_AUTH_SOCK"),
        options.ssh_agent_enabled,
    )
    .map_err(not_executed)
}

/// What spawning needs, prepared before anything runs.
struct Launch {
    argv: Vec<String>,
    cwd: String,
    env: Env,
    _wrap: sandbox::Wrapped,
    scratch: Option<ManagedTemp>,
}

/// Steps shared by `exec` and `spawnBackground` after the argv is known.
fn prepare_launch(
    base_argv: Vec<String>,
    cwd: &str,
    options: &ExecOptions,
    env_path: Option<String>,
    scratch_error: &str,
) -> Result<Launch, ToolError> {
    let cwd = approved_cwd(cwd, options)?;
    assert_cwd(&cwd)?;
    let ssh_agent = ssh_agent_for(options)?;
    let base_argv = options
        .argv_prefix
        .iter()
        .cloned()
        .chain(base_argv)
        .collect();
    let wrap = sandbox::wrap_command(
        base_argv,
        &WrapOptions {
            mode: options.sandbox_mode,
            ssh_agent: ssh_agent.clone(),
            workspace_root: cwd.clone(),
            allow_network: options.allow_network,
            allow_host_usb: options.allow_host_usb,
            extra_read_only: options.extra_read_only.clone(),
            extra_read_write: options.extra_read_write.clone(),
            path: env_path,
            cli_runtimes: options.cli_runtimes.clone(),
        },
    )
    .map_err(not_executed)?;
    let scratch = if wrap.wrapped() {
        None
    } else {
        Some(ManagedTemp::create().map_err(|_| not_executed(scratch_error))?)
    };
    if let Some(runner) = wrap.runner {
        tracing::debug!(runner = runner.as_str(), head = ?&wrap.argv[..wrap.argv.len().min(4)], "shell.exec: wrapped in process sandbox");
    }
    let mut env = build_child_env(options);
    if let Some(s) = &scratch {
        set_all(&mut env, s.env());
    }
    if let Some(agent) = ssh_agent {
        set_all(&mut env, [("SSH_AUTH_SOCK".to_owned(), agent.socket)]);
    }
    Ok(Launch {
        argv: wrap.argv.clone(),
        cwd,
        env,
        _wrap: wrap,
        scratch,
    })
}

fn command_for(launch: &Launch) -> Result<Command, ToolError> {
    let Some((program, rest)) = launch.argv.split_first() else {
        return Err(not_executed("spawn  ENOENT"));
    };
    let mut cmd = Command::new(program);
    cmd.args(rest)
        .current_dir(&launch.cwd)
        .env_clear()
        .envs(launch.env.iter().map(|(k, v)| (k, v)))
        // Its own process group, so a deadline can kill the whole tree.
        .process_group(0);
    Ok(cmd)
}

fn spawn_error(program: &str, e: &std::io::Error) -> ToolError {
    not_executed(format!("spawn {program} {}", errno_name(e).0))
}

fn audit_unsafe(what: &str, command: &str, cwd: &str) {
    let preview: String = command.chars().take(120).collect();
    tracing::warn!(cmd_preview = %preview, cwd, "{what}: unsafe shell -c invocation — caller opted in");
}

/// `LocalShellOperations.exec(command, cwd, options)`.
///
/// # Errors
/// The pre-execution refusals (metacharacters, cwd, sandbox, scratch, SSH
/// agent, spawn failure), all `NotExecuted`.
pub fn exec(command: &str, cwd: &str, options: &ExecOptions) -> Result<ShellExecResult, ToolError> {
    let mut options = options.clone();
    let path = runtime_path(
        &options
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default(),
    );
    set_all(&mut options.env, [("PATH".to_owned(), path.clone())]);
    let prepared = super::prepare_command(command, cwd, options.unsafe_shell)?;
    if options.unsafe_shell {
        audit_unsafe("shell.exec", &prepared.command, &prepared.cwd);
    }
    let base = prepared
        .argv
        .unwrap_or_else(|| posix_shell_argv(&prepared.command));
    let mut launch = prepare_launch(
        base,
        &prepared.cwd,
        &options,
        Some(path),
        "Could not create command temporary directory",
    )?;
    let aborted = || {
        options
            .abort
            .as_ref()
            .is_some_and(|a| a.load(Ordering::SeqCst))
    };
    if aborted() {
        return Ok(ShellExecResult {
            killed: true,
            aborted: true,
            not_executed: true,
            ..ShellExecResult::default()
        });
    }
    let mut cmd = command_for(&launch)?;
    let (mark, server) = super::left_over::mine();
    cmd.env(mark, server)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| spawn_error(&launch.argv[0], &e))?;
    let pid = i32::try_from(child.id()).unwrap_or(0);
    if let Some(s) = launch.scratch.as_mut() {
        s.attach(child.id(), true);
    }
    let _tracked = Tracked::new(pid);
    // Node keeps stdin open (a pipe nobody writes) unless there is input.
    let mut stdin = child.stdin.take();
    if let Some(input) = options.input.as_ref()
        && let Some(mut pipe) = stdin.take()
    {
        let bytes = input.clone().into_bytes();
        std::thread::spawn(move || {
            if let Err(e) = pipe.write_all(&bytes) {
                tracing::debug!(error = %e, "Runtime stdin closed before all input was consumed");
            }
        });
    }
    let out = Drain::spawn(child.stdout.take(), Stream::Stdout, options.on_data.clone());
    let err = Drain::spawn(child.stderr.take(), Stream::Stderr, options.on_data.clone());
    let w = wait_closed(&mut child, pid, &out, &err, options.timeout, &aborted);
    drop(stdin);
    // `close`: the wrapper's scratch and the command's are released now.
    drop(launch);
    Ok(ShellExecResult {
        exit_code: w.status.and_then(|s| s.code()),
        stdout: out.text(),
        stderr: err.text(),
        killed: w.killed,
        timed_out: w.timed_out,
        aborted: w.aborted,
        signal: w.status.and_then(|s| s.signal()).and_then(signal_name),
        not_executed: false,
    })
}

struct Waited {
    status: Option<ExitStatus>,
    killed: bool,
    timed_out: bool,
    aborted: bool,
}

/// Waits for Node's `close` (the child exited and both pipes closed),
/// killing the group at the deadline or on cancellation. A deadline after
/// the child itself exited (`sleep 2 & exit 0`) only releases the pipes and
/// reports nothing.
fn wait_closed(
    child: &mut Child,
    pid: i32,
    out: &Drain,
    err: &Drain,
    timeout: Option<Duration>,
    aborted: &dyn Fn() -> bool,
) -> Waited {
    let deadline = timeout.filter(|t| !t.is_zero()).map(|t| Instant::now() + t);
    let mut w = Waited {
        status: None,
        killed: false,
        timed_out: false,
        aborted: false,
    };
    let mut exited = false;
    let mut deadline_done = false;
    let mut killed_at: Option<Instant> = None;
    loop {
        if !exited {
            match child.try_wait() {
                Ok(Some(s)) => {
                    w.status = Some(s);
                    exited = true;
                }
                Ok(None) => {}
                Err(_) => exited = true,
            }
        }
        if exited && out.is_finished() && err.is_finished() {
            break;
        }
        let now = Instant::now();
        if !w.aborted && aborted() {
            w.killed = true;
            w.aborted = true;
            kill_group(pid);
            killed_at.get_or_insert(now);
        }
        if !deadline_done && deadline.is_some_and(|d| now >= d) {
            deadline_done = true;
            if !exited {
                w.killed = true;
                w.timed_out = true;
            }
            kill_group(pid);
            killed_at.get_or_insert(now);
        }
        // ponytail: a descendant that left the group (setsid) holds the pipe
        // forever; Node hangs there, this returns what was read after a grace.
        if killed_at.is_some_and(|at| now >= at + PIPE_GRACE) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if !exited {
        w.status = child.wait().ok();
    }
    w
}

/// A pipe read to its end on a thread, keeping at most [`MAX_OUTPUT_BYTES`]
/// (the rest is read and discarded so the writer never blocks). Dropping it
/// stops and joins the reader even while an escaped descendant still holds
/// the pipe open.
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// How often a reader blocked on an open, silent pipe checks its stop flag.
const DRAIN_POLL: rustix::event::Timespec = rustix::event::Timespec {
    tv_sec: 0,
    tv_nsec: 20_000_000,
};

impl Drain {
    fn spawn<R: Read + AsFd + Send + 'static>(
        pipe: Option<R>,
        stream: Stream,
        on_data: Option<OnData>,
    ) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped) = (Arc::clone(&buf), Arc::clone(&stop));
        let handle = std::thread::spawn(move || {
            let Some(mut p) = pipe else { return };
            let mut chunk = [0u8; 16 * 1024];
            while !stopped.load(Ordering::SeqCst) {
                let mut fds = [PollFd::new(&p, PollFlags::IN)];
                match rustix::event::poll(&mut fds, Some(&DRAIN_POLL)) {
                    Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                    Ok(_) => {}
                    Err(_) => return,
                }
                match p.read(&mut chunk) {
                    Ok(0) => return,
                    Ok(n) => {
                        {
                            let mut b = shared.lock().unwrap_or_else(PoisonError::into_inner);
                            let room = MAX_OUTPUT_BYTES.saturating_sub(b.len());
                            b.extend_from_slice(&chunk[..n.min(room)]);
                        }
                        if let Some(f) = &on_data {
                            f(stream, &chunk[..n]);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        Self {
            buf,
            stop,
            handle: Some(handle),
        }
    }

    fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// The text read, capped at [`MAX_OUTPUT_SIZE`] UTF-16 units.
    // ponytail: Node drops whole chunks past the cap (chunking-dependent); this cuts at the cap.
    fn text(&self) -> String {
        let b = self.buf.lock().unwrap_or_else(PoisonError::into_inner);
        let text = String::from_utf8_lossy(&b);
        let end = js::utf16_to_byte(&text, MAX_OUTPUT_SIZE);
        text[..end].to_owned()
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take()
            && h.join().is_err()
        {
            tracing::debug!("shell output reader panicked");
        }
    }
}

/// `LocalShellOperations.spawnBackground(command, cwd, options)`: detached,
/// never reaped by this process; `on_exit` runs once it has exited (and its
/// sandbox and scratch are released).
///
/// # Errors
/// As [`exec`]; the refusal names `useShell` as the way to shell features.
pub fn spawn_background(
    command: &str,
    cwd: &str,
    options: &ExecOptions,
    on_exit: Option<Box<dyn FnOnce() + Send>>,
) -> Result<Option<u32>, ToolError> {
    let prepared = super::prepare_background(command, cwd, options.unsafe_shell)?;
    if options.unsafe_shell {
        audit_unsafe("shell.spawnBackground", command, cwd);
    }
    let base = prepared.argv.unwrap_or_else(|| posix_shell_argv(command));
    let env_path = options
        .env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone());
    let done = |launch: Launch, on_exit: Option<Box<dyn FnOnce() + Send>>| {
        drop(launch);
        if let Some(f) = on_exit {
            f();
        }
    };
    let mut launch = prepare_launch(
        base,
        cwd,
        options,
        env_path,
        "Could not create background temporary directory",
    )?;
    let mut cmd = match command_for(&launch) {
        Ok(c) => c,
        Err(e) => {
            done(launch, on_exit);
            return Err(e);
        }
    };
    cmd.stdin(if options.input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        done(launch, on_exit);
        return Err(not_executed("Could not spawn background command"));
    };
    let pid = child.id();
    if let Some(s) = launch.scratch.as_mut() {
        s.attach(pid, true);
    }
    if let (Some(input), Some(mut pipe)) = (options.input.clone(), child.stdin.take()) {
        std::thread::spawn(move || {
            if let Err(e) = pipe.write_all(input.as_bytes()) {
                tracing::debug!(error = %e, "Background transport stdin closed");
            }
        });
    }
    std::thread::spawn(move || {
        let _ = child.wait();
        done(launch, on_exit);
    });
    Ok(Some(pid))
}

/// `LocalShellOperations.which(command)`: an in-process `PATH` walk.
#[must_use]
pub fn which(command: &str) -> Option<String> {
    let valid = !command.is_empty()
        && command
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/'));
    if !valid {
        return None;
    }
    if command.contains('/') {
        let candidate = crate::paths::resolve(&[command]);
        return executable(Path::new(&candidate)).then_some(candidate);
    }
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(|d| crate::paths::resolve(&[d, command]))
        .find(|c| executable(Path::new(c)))
}

/// `LocalShellOperations.getEnv(filter)`: the variables whose name contains
/// `filter` (case-insensitively), never a credential, never a bulk dump.
#[must_use]
pub fn get_env(filter: Option<&str>) -> Vec<(String, String)> {
    let Some(filter) = filter.filter(|f| !f.is_empty()) else {
        return Vec::new();
    };
    let upper = filter.to_uppercase();
    std::env::vars()
        .filter(|(k, _)| !is_sensitive_env_name(k) && k.to_uppercase().contains(&upper))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_names_and_errno_text() {
        assert_eq!(signal_name(libc::SIGKILL), Some("SIGKILL"));
        let e = std::io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(
            node_fs_error(&e, "stat", "/x"),
            "ENOENT: no such file or directory, stat '/x'"
        );
    }

    #[test]
    fn child_env_defaults_store_and_drops_agent_when_refused() {
        let o = ExecOptions {
            env: vec![("A".into(), "1".into())],
            allow_host_ssh_agent: Some(false),
            ..ExecOptions::default()
        };
        let env = build_child_env(&o);
        assert!(env.iter().any(|(k, v)| k == "A" && v == "1"));
        assert!(env.iter().any(|(k, _)| k == "npm_config_store_dir"));
        assert!(!env.iter().any(|(k, _)| k == "SSH_AUTH_SOCK"));
    }
}
