//! MCP transports (src/mcp/transports/): a stdio child, Streamable HTTP and
//! the legacy SSE pair. Each reports what Node's handlers receive as an
//! [`Event`] on one channel.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use std::time::Duration;

use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, WWW_AUTHENTICATE,
};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::config::Server;

/// What a transport's `onMessage`/`onError`/`onClose` handlers would get.
#[derive(Debug)]
pub enum Event {
    Message(String),
    /// The connection itself is in doubt: nothing in flight gets an answer.
    Error(String),
    /// The server's program wrote this on its error output: the calls in
    /// flight fail, but the words are for an administrator.
    Reported(Said),
    /// Only the request with this id got no answer.
    Failed {
        id: u64,
        error: String,
    },
    Close,
}

/// What a program wrote on its error output: the end of it all, and the part
/// that was not reported before.
#[derive(Debug, Clone, Default)]
pub struct Said {
    pub text: String,
    pub new: String,
}

/// The largest message a server may send, unless its config says less
/// (`maxMessageBytes`): one line of a program, one body or event of an address.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn max_message(server: &Server) -> usize {
    let own = server.get("maxMessageBytes").and_then(Value::as_u64);
    own.and_then(|n| usize::try_from(n).ok())
        .map_or(MAX_MESSAGE_BYTES, |n| n.min(MAX_MESSAGE_BYTES))
}

fn too_large(max: usize) -> String {
    format!("The MCP server sent more than {max} bytes in one message")
}

/// How much of a program's error output is kept: its last lines say why it gave
/// up.
const MAX_TAIL_BYTES: usize = 4 * 1024;

/// The end of what a program wrote, from the start of a line.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    /// The beginning was dropped.
    cut: bool,
    /// How much of `bytes` was reported.
    told: usize,
    /// Some of what was dropped was not.
    missed: bool,
}

impl Tail {
    fn push(&mut self, more: &[u8]) {
        self.bytes.extend_from_slice(more);
        if let Some(over) = self.bytes.len().checked_sub(MAX_TAIL_BYTES + 1) {
            // Past the end of a line, else of a word: half a login would not
            // be known as one.
            let end = |stop: fn(&u8) -> bool| self.bytes[over..].iter().position(stop);
            let end = end(|b| *b == b'\n').or_else(|| end(u8::is_ascii_whitespace));
            let gone = end.map_or(self.bytes.len(), |at| over + at + 1);
            self.bytes.drain(..gone);
            self.missed |= gone > self.told;
            self.told = self.told.saturating_sub(gone);
            self.cut = true;
        }
    }

    /// All of it.
    fn all(&mut self) -> Said {
        self.report(self.bytes.len())
    }

    /// All but a line that is still being written.
    fn lines(&mut self) -> Said {
        let end = self.bytes.iter().rposition(|b| *b == b'\n');
        self.report(end.map_or(0, |at| at + 1))
    }

    fn report(&mut self, end: usize) -> Said {
        let part = |cut: bool, from: usize| {
            let start = if cut { "[cut]\n" } else { "" };
            format!("{start}{}", String::from_utf8_lossy(&self.bytes[from..end]))
        };
        let said = Said {
            text: part(self.cut, 0),
            new: part(self.missed, self.told.min(end)),
        };
        (self.told, self.missed) = (end, false);
        said
    }
}

/// What an error says of an address: its scheme and host. The rest can hold a
/// login, and errors are logged.
#[must_use]
pub fn place(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => format!("{}://{}", u.scheme(), u.host_str().unwrap_or_default()),
        Err(_) => "an invalid address".to_owned(),
    }
}

/// A message that could not be delivered: that is about its request only. One
/// that is no request leaves the connection in doubt.
#[must_use]
pub fn undelivered(message: &str, error: String) -> Event {
    let message = serde_json::from_str::<Value>(message).unwrap_or_default();
    match message["id"].as_u64() {
        Some(id) => Event::Failed { id, error },
        None => Event::Error(error),
    }
}

pub type Events = mpsc::UnboundedSender<Event>;

/// `MINIMAL_ENV_NAMES` (src/security/child-env.ts).
const MINIMAL_ENV: [&str; 17] = [
    "PATH",
    "HOME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SystemRoot",
    "ComSpec",
    "PATHEXT",
    "WINDIR",
    "USERPROFILE",
    "LOCALAPPDATA",
    "APPDATA",
    "ALLUSERSPROFILE",
    "ProgramData",
];

/// A session opened inside the host's credential or package runtime boundary.
/// Implementations deliver already-redacted events and revalidate the session's
/// binding and the caller's access without returning credential material.
pub trait BoundSession: Send + Sync {
    /// Revalidate all credential and binding policies for this caller.
    fn check_access<'a>(
        &'a self,
        context: &'a crate::ToolContext,
    ) -> BoxFuture<'a, Result<(), String>>;
    /// Send a JSON-RPC message through the bound session.
    ///
    /// # Errors
    /// The session can no longer accept messages.
    fn send(&self, message: String) -> Result<(), String>;
    /// Stop the client, release its runtime resources and send `Event::Close`.
    fn close(&self, grace: Duration) -> BoxFuture<'_, ()>;
}

/// The access token of a remote server that Octipus signed in to with OAuth.
pub trait Bearer: Send + Sync {
    /// The token for the next request. `rejected` is the one the server just
    /// refused, so another one is needed.
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> BoxFuture<'a, Result<String, String>>;
    /// The server wants more permissions than the token has. `challenge` is its
    /// `WWW-Authenticate` header; the answer is what to tell the user.
    fn insufficient<'a>(&'a self, challenge: &'a str) -> BoxFuture<'a, Option<String>>;
}

/// Opens a session using operator bindings or a verified package manifest.
/// The bridge passes configuration and receives an opaque session only.
pub trait TrustedConnector: Send + Sync {
    /// Establish a session without disclosing any authentication material.
    /// On cancellation, tear down any partial launch before returning.
    fn open<'a>(
        &'a self,
        server: &'a Server,
        events: Events,
        cancellation: CancellationToken,
    ) -> BoxFuture<'a, Result<Arc<dyn BoundSession>, String>>;

    /// The OAuth sign-in of a remote server, if it has one.
    fn bearer<'a>(&'a self, _server: &'a Server) -> BoxFuture<'a, Option<Arc<dyn Bearer>>> {
        Box::pin(async { None })
    }
}

pub enum Transport {
    Bound(Arc<dyn BoundSession>),
    Stdio(Stdio),
    Http(Http),
    Sse(Sse),
}

fn str_of<'a>(s: &'a Server, k: &str) -> Option<&'a str> {
    s.get(k).and_then(Value::as_str)
}

fn string_map(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

/// undici's message for a request that never got a response.
const FETCH_FAILED: &str = "fetch failed";

fn header_map(
    extra: &[(String, String)],
    base: &[(HeaderName, &'static str)],
) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (k, v) in base {
        map.insert(k.clone(), HeaderValue::from_static(v));
    }
    for (k, v) in extra {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| format!("Headers.append: \"{k}\" is an invalid header name."))?;
        let value = HeaderValue::from_str(v)
            .map_err(|_| format!("The value of the header \"{k}\" is invalid."))?;
        map.insert(name, value);
    }
    Ok(map)
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

/// Send what `request` builds with the configured headers. A server with an
/// OAuth sign-in gets its token instead of a configured `Authorization`; a
/// refused token is renewed once. The server ran nothing it answered 401 to,
/// so sending the message again does not repeat an action.
async fn send_with(
    bearer: Option<&Arc<dyn Bearer>>,
    extra: &[(String, String)],
    base: &[(HeaderName, &'static str)],
    request: impl Fn() -> RequestBuilder,
) -> Result<Response, String> {
    let mut map = header_map(extra, base)?;
    let Some(bearer) = bearer else {
        let sent = request().headers(map).send().await;
        return sent.map_err(|_| FETCH_FAILED.to_owned());
    };
    let mut rejected: Option<String> = None;
    loop {
        let token = bearer.token(rejected.as_deref()).await?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "The access token of this server is not usable.".to_owned())?;
        value.set_sensitive(true);
        map.insert(AUTHORIZATION, value);
        let response = request()
            .headers(map.clone())
            .send()
            .await
            .map_err(|_| FETCH_FAILED.to_owned())?;
        match response.status() {
            StatusCode::UNAUTHORIZED if rejected.is_none() => rejected = Some(token),
            StatusCode::FORBIDDEN => {
                let challenge = response
                    .headers()
                    .get(WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                return match bearer.insufficient(challenge).await {
                    Some(message) => Err(message),
                    None => Ok(response),
                };
            }
            _ => return Ok(response),
        }
    }
}

/// Calls `line` for every `\n`-terminated line of a streamed body; the rest
/// after the last one is the answer.
async fn lines(
    mut response: reqwest::Response,
    max: usize,
    mut line: impl FnMut(&str),
) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(broken)? {
        let mut parts = chunk.split(|b| *b == b'\n').peekable();
        while let Some(part) = parts.next() {
            if buf.len() + part.len() > max {
                return Err(too_large(max));
            }
            buf.extend_from_slice(part);
            if parts.peek().is_some() {
                line(String::from_utf8_lossy(&buf).as_ref());
                buf.clear();
            }
        }
    }
    Ok(buf)
}

/// reqwest names the whole address in its errors.
#[allow(clippy::needless_pass_by_value)] // a `map_err` argument
fn broken(err: reqwest::Error) -> String {
    err.without_url().to_string()
}

impl Transport {
    /// `createTransport` + `connect`.
    ///
    /// # Errors
    /// A child that cannot start or a config this port refuses.
    pub fn start(
        server: &Server,
        events: Events,
        bearer: Option<Arc<dyn Bearer>>,
    ) -> Result<Self, String> {
        if server.contains_key("credentialConnection")
            || server.get("plugin").is_some_and(octipus_models::js::truthy)
            || server.get("sandbox").is_some_and(|s| !s.is_null())
        {
            return Err("MCP server requires a trusted connector".into());
        }
        let headers = string_map(server.get("headers"));
        match (
            str_of(server, "transport"),
            str_of(server, "sseUrl"),
            str_of(server, "postUrl"),
        ) {
            (Some("sse"), Some(sse), Some(post)) if !sse.is_empty() && !post.is_empty() => {
                let max = max_message(server);
                Ok(Self::Sse(Sse::start(
                    sse, post, headers, bearer, max, events,
                )?))
            }
            (Some("streamable-http"), Some(url), _) if !url.is_empty() => Ok(Self::Http(Http {
                url: url.to_owned(),
                headers,
                bearer,
                max: max_message(server),
                client: client()?,
                cancel: CancellationToken::new(),
                events,
                session: Arc::default(),
            })),
            _ => Ok(Self::Stdio(Stdio::start(server, events)?)),
        }
    }

    /// `send`.
    ///
    /// # Errors
    /// `Transport not connected` once a stdio child was closed.
    pub fn send(&self, message: String) -> Result<(), String> {
        match self {
            Self::Bound(t) => t.send(message),
            Self::Stdio(t) => t.send(message),
            Self::Http(t) => {
                t.send(message);
                Ok(())
            }
            Self::Sse(t) => {
                t.send(message);
                Ok(())
            }
        }
    }

    /// `closeAndWait` where the transport runs a process, else `close`.
    pub async fn close_and_wait(&self, grace: Duration) {
        match self {
            Self::Bound(t) => t.close(grace).await,
            Self::Stdio(t) => t.close_and_wait(grace).await,
            Self::Http(t) => t.close(),
            Self::Sse(t) => {
                // Node fires no close here; the connection is unregistered by now, so it only ends the pump.
                t.cancel.cancel();
                let _ = t.events.send(Event::Close);
            }
        }
    }
}

// ── stdio ────────────────────────────────────────────────────────────────

/// How long the children of a program that has exited have to end.
const GROUP_GRACE: Duration = Duration::from_secs(1);

pub struct Stdio {
    writer: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pid: Option<u32>,
    /// `close` was called: what the program does then is no failure.
    closed: Arc<AtomicBool>,
    exited: watch::Receiver<bool>,
    command: String,
}

fn spawn_error(command: &str, err: &std::io::Error) -> String {
    let code = match err.kind() {
        std::io::ErrorKind::NotFound => "ENOENT".to_owned(),
        std::io::ErrorKind::PermissionDenied => "EACCES".to_owned(),
        _ => return err.to_string(),
    };
    format!("spawn {command} {code}")
}

/// The process group of a server's program: its id is the program's.
fn group_of(pid: Option<u32>) -> Option<rustix::process::Pid> {
    pid.and_then(|p| i32::try_from(p).ok())
        .and_then(rustix::process::Pid::from_raw)
}

/// Ends what a program that has exited left running in its group. The group's
/// id stays taken as long as one of them lives.
async fn end_group(pid: Option<u32>) {
    use rustix::process::{Signal, kill_process_group, test_kill_process_group};
    let Some(group) = group_of(pid) else { return };
    if kill_process_group(group, Signal::TERM).is_err() {
        return;
    }
    let until = tokio::time::Instant::now() + GROUP_GRACE;
    while tokio::time::Instant::now() < until {
        if test_kill_process_group(group).is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = kill_process_group(group, Signal::KILL);
}

/// The environment a server is started with.
fn environment(server: &Server) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let extra = string_map(server.get("env"));
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> =
        if server.get("isolatedEnv").and_then(Value::as_bool) == Some(true) {
            MINIMAL_ENV
                .iter()
                .filter_map(|k| std::env::var_os(k).map(|v| ((*k).into(), v)))
                .collect()
        } else {
            crate::git::child_env()
        };
    env.retain(|(k, _)| !extra.iter().any(|(e, _)| k == e.as_str()));
    env.extend(extra.into_iter().map(|(k, v)| (k.into(), v.into())));
    env
}

impl Stdio {
    fn start(server: &Server, events: Events) -> Result<Self, String> {
        if server.get("sandbox").is_some_and(|s| !s.is_null()) {
            // ponytail: the shell sandbox wrapper of plugin package servers is the plugin owner's; refuse rather than run unwrapped.
            return Err("Sandboxed MCP servers are started by plugin packages, not from an MCP server config".into());
        }
        let command = str_of(server, "command").unwrap_or_default().to_owned();
        let mut cmd = Command::new(&command);
        let args: Vec<&str> = server
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        cmd.args(args)
            .env_clear()
            .envs(environment(server))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // `npx` and `sh -c` start the server as a child of their own.
            .process_group(0);
        if let Some(cwd) = str_of(server, "cwd") {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn().map_err(|e| spawn_error(&command, &e))?;
        let pid = child.id();
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("MCP server stdio unavailable".into());
        };
        let (wtx, mut wrx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = wrx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let out_events = events.clone();
        let max = max_message(server);
        let out = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let mut line = (&mut reader).take(max as u64 + 1);
                match line.read_until(b'\n', &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) if buf.last() == Some(&b'\n') => {
                        let line = String::from_utf8_lossy(&buf[..buf.len() - 1]).into_owned();
                        if !line.trim().is_empty() {
                            let _ = out_events.send(Event::Message(line));
                        }
                    }
                    Ok(_) if buf.len() > max => {
                        // The rest of the line is not read: the program ends
                        // on its closed output, or with the connection.
                        let _ = out_events.send(Event::Error(too_large(max)));
                        break;
                    }
                    // A last line without its newline stays in Node's buffer.
                    Ok(_) => break,
                }
            }
        });
        // A server logs to stderr as it likes: only one configured so reports
        // its errors there.
        let stderr_as_error = server.get("stderrAsError") == Some(&Value::Bool(true));
        let closed = Arc::new(AtomicBool::new(false));
        let (err_events, stopping) = (events.clone(), Arc::clone(&closed));
        let err = tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            let mut tail = Tail::default();
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                tail.push(&buf[..n]);
                if stderr_as_error && !stopping.load(Ordering::SeqCst) {
                    let _ = err_events.send(Event::Reported(tail.lines()));
                }
            }
            tail.all()
        });
        let (etx, erx) = watch::channel(false);
        let ended = Arc::clone(&closed);
        tokio::spawn(async move {
            // `exit` of the program and its children (what closeAndWait waits
            // for), then `close` once the pipes end.
            let failed = child.wait().await.is_ok_and(|status| !status.success());
            end_group(pid).await;
            let _ = etx.send(true);
            let _ = out.await;
            let last = err.await.unwrap_or_default();
            // A server that gave up said why last. One that was told to stop
            // did not give up.
            if failed && !ended.load(Ordering::SeqCst) && !last.text.is_empty() {
                let _ = events.send(Event::Reported(last));
            }
            let _ = events.send(Event::Close);
        });
        Ok(Self {
            writer: Mutex::new(Some(wtx)),
            pid,
            closed,
            exited: erx,
            command,
        })
    }

    fn send(&self, message: String) -> Result<(), String> {
        let writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = writer.as_ref().ok_or("Transport not connected")?;
        let _ = tx.send(message + "\n");
        Ok(())
    }

    fn signal(&self, sig: rustix::process::Signal) {
        if *self.exited.borrow() {
            return;
        }
        if let Some(group) = group_of(self.pid) {
            let _ = rustix::process::kill_process_group(group, sig);
        }
    }

    /// `close`: SIGTERM, once.
    fn close(&self) {
        if self
            .writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .is_some()
        {
            self.closed.store(true, Ordering::SeqCst);
            self.signal(rustix::process::Signal::TERM);
        }
    }

    /// `closeAndWait`: SIGKILL after `grace`, then give up waiting after 2 s.
    async fn close_and_wait(&self, grace: Duration) {
        self.close();
        let mut exited = self.exited.clone();
        if tokio::time::timeout(grace, exited.wait_for(|e| *e))
            .await
            .is_ok()
        {
            return;
        }
        self.signal(rustix::process::Signal::KILL);
        if tokio::time::timeout(Duration::from_secs(2), exited.wait_for(|e| *e))
            .await
            .is_err()
        {
            tracing::warn!(pid = ?self.pid, command = self.command, "MCP server process did not exit after SIGKILL");
        }
    }
}

// ── Streamable HTTP ──────────────────────────────────────────────────────

const SESSION_ID: &str = "mcp-session-id";

/// Session headers negotiated with one streamable HTTP MCP endpoint.
#[derive(Default)]
pub struct StreamableSession {
    id: Mutex<Option<String>>,
}

impl StreamableSession {
    /// Add the negotiated session ID to a request. Discard operator-supplied
    /// session headers so they cannot override the endpoint's response.
    pub fn headers(&self, headers: &mut Vec<(String, String)>) {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case(SESSION_ID));
        if let Some(id) = self
            .id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            headers.push((SESSION_ID.into(), id.clone()));
        }
    }

    /// Observe only the initialization response. Subsequent tool results
    /// cannot change which session the client uses.
    pub fn initialize(&self, is_initialize: bool, response: &reqwest::Response) {
        if is_initialize && response.status().is_success() {
            let id = response
                .headers()
                .get(SESSION_ID)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            *self.id.lock().unwrap_or_else(PoisonError::into_inner) = id;
        }
    }
}

/// Whether a serialized JSON-RPC request initializes a transport session.
#[must_use]
pub fn initializes_session(message: &str) -> bool {
    serde_json::from_str::<Value>(message).is_ok_and(|value| value["method"] == "initialize")
}

pub struct Http {
    url: String,
    headers: Vec<(String, String)>,
    bearer: Option<Arc<dyn Bearer>>,
    max: usize,
    client: reqwest::Client,
    cancel: CancellationToken,
    events: Events,
    session: Arc<StreamableSession>,
}

impl Http {
    fn send(&self, message: String) {
        if self.cancel.is_cancelled() {
            return;
        }
        let (url, client, cancel, events) = (
            self.url.clone(),
            self.client.clone(),
            self.cancel.clone(),
            self.events.clone(),
        );
        let mut extra = self.headers.clone();
        self.session.headers(&mut extra);
        let session = Arc::clone(&self.session);
        let bearer = self.bearer.clone();
        let max = self.max;
        tokio::spawn(async move {
            let post = async {
                let base = [
                    (CONTENT_TYPE, "application/json"),
                    (ACCEPT, "application/json, text/event-stream"),
                ];
                let request = || client.post(&url).body(message.clone());
                let response = send_with(bearer.as_ref(), &extra, &base, request)
                    .await
                    .map_err(|e| format!("MCP POST to {} failed: {e}", place(&url)))?;
                session.initialize(initializes_session(&message), &response);
                deliver_post(&url, response, max, &events).await
            };
            tokio::select! {
                () = cancel.cancelled() => {}
                outcome = post => if let Err(e) = outcome { let _ = events.send(undelivered(&message, e)); },
            }
        });
    }

    fn close(&self) {
        self.cancel.cancel();
        let _ = self.events.send(Event::Close);
    }
}

/// A Streamable HTTP POST answer as `send` reports it: the error for a
/// non-2xx status, else each SSE `data:` line or the JSON body. The body of an
/// error is not repeated: it can hold what was sent.
///
/// # Errors
/// A non-2xx status, or a body that cannot be read or is larger than `max`.
pub async fn deliver_post(
    url: &str,
    mut response: reqwest::Response,
    max: usize,
    events: &Events,
) -> Result<(), String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "MCP POST to {} failed ({}): {}",
            place(url),
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        ));
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let data = |line: &str| {
        if let Some(d) = line
            .strip_prefix("data: ")
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            let _ = events.send(Event::Message(d.to_owned()));
        }
    };
    if content_type.contains("text/event-stream") {
        let rest = lines(response, max, data).await?;
        data(String::from_utf8_lossy(&rest).as_ref());
    } else {
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(broken)? {
            if body.len() + chunk.len() > max {
                return Err(too_large(max));
            }
            body.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&body);
        if !text.trim().is_empty() {
            let _ = events.send(Event::Message(text.into_owned()));
        }
    }
    Ok(())
}

// ── SSE ──────────────────────────────────────────────────────────────────

pub struct Sse {
    post_url: String,
    headers: Vec<(String, String)>,
    bearer: Option<Arc<dyn Bearer>>,
    client: reqwest::Client,
    cancel: CancellationToken,
    events: Events,
}

impl Sse {
    fn start(
        sse_url: &str,
        post_url: &str,
        headers: Vec<(String, String)>,
        bearer: Option<Arc<dyn Bearer>>,
        max: usize,
        events: Events,
    ) -> Result<Self, String> {
        let t = Self {
            post_url: post_url.to_owned(),
            headers,
            bearer,
            client: client()?,
            cancel: CancellationToken::new(),
            events,
        };
        let (url, client, cancel, events, extra, bearer) = (
            sse_url.to_owned(),
            t.client.clone(),
            t.cancel.clone(),
            t.events.clone(),
            t.headers.clone(),
            t.bearer.clone(),
        );
        tokio::spawn(async move {
            let listen = async {
                let response = send_with(bearer.as_ref(), &extra, &[], || client.get(&url)).await?;
                deliver_sse(response, max, &events).await
            };
            tokio::select! {
                () = cancel.cancelled() => {}
                outcome = listen => if let Err(e) = outcome { let _ = events.send(Event::Error(e)); },
            }
        });
        Ok(t)
    }

    fn send(&self, message: String) {
        if self.cancel.is_cancelled() {
            return;
        }
        let (url, client, cancel, events, extra, bearer) = (
            self.post_url.clone(),
            self.client.clone(),
            self.cancel.clone(),
            self.events.clone(),
            self.headers.clone(),
            self.bearer.clone(),
        );
        tokio::spawn(async move {
            let post = async {
                let base = [(CONTENT_TYPE, "application/json")];
                let request = || client.post(&url).body(message.clone());
                send_with(bearer.as_ref(), &extra, &base, request)
                    .await
                    .map(drop)
            };
            tokio::select! {
                () = cancel.cancelled() => {}
                outcome = post => if let Err(e) = outcome { let _ = events.send(undelivered(&message, e)); },
            }
        });
    }
}

/// An SSE stream's `data:` lines until it ends, then `Close`.
///
/// # Errors
/// A non-2xx status, a broken stream or an event larger than `max`.
pub async fn deliver_sse(
    response: reqwest::Response,
    max: usize,
    events: &Events,
) -> Result<(), String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "SSE connection failed: {} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        ));
    }
    lines(response, max, |line| {
        if let Some(d) = line.strip_prefix("data: ").filter(|d| !d.trim().is_empty()) {
            let _ = events.send(Event::Message(d.to_owned()));
        }
    })
    .await?;
    let _ = events.send(Event::Close);
    Ok(())
}

#[cfg(test)]
mod tail_tests {
    use super::*;

    #[test]
    fn the_end_of_an_error_output_is_kept_in_whole_lines() {
        // In pieces, as a program writes a traceback.
        let mut tail = Tail::default();
        for piece in ["Trace", "back:\n  line 1\n", "ValueError: ", "no key"] {
            tail.push(piece.as_bytes());
        }
        // While it writes, only what is complete: half a login is not known.
        assert_eq!(tail.lines().text, "Traceback:\n  line 1\n");
        assert_eq!(tail.all().text, "Traceback:\n  line 1\nValueError: no key");

        let mut tail = Tail::default();
        for n in 0..2_000 {
            tail.push(format!("line {n}\n").as_bytes());
        }
        let text = tail.all().text;
        assert!(text.len() <= MAX_TAIL_BYTES + 6, "{}", text.len());
        assert!(text.starts_with("[cut]\nline "), "{text}");
        assert!(text.ends_with("\nline 1999\n"), "{text}");

        // One endless line: from the start of a word, else nothing of it.
        let mut tail = Tail::default();
        tail.push("x".repeat(5_000).as_bytes());
        assert_eq!(tail.all().text, "[cut]\n");
        tail.push(b"y z");
        assert_eq!(tail.all().text, "[cut]\ny z");
    }

    #[test]
    fn a_report_says_what_is_new() {
        let mut tail = Tail::default();
        let mut new = |piece: &str| {
            tail.push(piece.as_bytes());
            tail.lines().new
        };
        assert_eq!(new("one\ntw"), "one\n");
        assert_eq!(new("o"), "");
        assert_eq!(new("\nthree\n"), "two\nthree\n");
        // Also when the beginning is dropped meanwhile.
        let long = "x".repeat(MAX_TAIL_BYTES - 5) + "\n";
        assert_eq!(new(&long), long);
        assert_eq!(new("four\nfi"), "four\n");
        assert_eq!(tail.all().new, "fi");
    }
}
