//! The egress proxy a judged browser context is routed through
//! (src/security/egress-proxy.ts with `anyHost: true` and the policy's
//! `decide`, as `browserEgressFor` starts it): every request the context's
//! pages make (the navigation, each redirect hop, sub-resources, a script's
//! fetch or WebSocket) is judged by name and by the addresses its host
//! resolves to BEFORE it is sent, and the connection goes to the address that
//! was checked, so a second resolution cannot swap in another.
//!
//! Plain HTTP is forwarded (absolute-form requests); https and `WebSockets`
//! over TLS arrive as `CONNECT` tunnels, judged as `https`. A refused plain
//! request is answered 403 with [`EGRESS_REFUSED_HEADER`], so the browser
//! tool can tell it from a site's own 403; a refused tunnel fails the
//! navigation (`ERR_TUNNEL_CONNECTION_FAILED`).
//!
//! [`start_with_socket`] also listens on a private unix socket that a
//! sandboxed shell command reaches through the launcher bridge
//! ([`crate::shell::bridge`]): every connection must first send the
//! proxy's token line (`socketToken`), else it is closed unread.
//!
//! A plugin package's proxy ([`start_plugin`], src/security/egress-proxy.ts
//! with `allowed` and `hostApi`) lets through only the hosts its manifest
//! declares ([`host_allowed`]), and forwards plain-HTTP requests to
//! `http://octipus-host.internal/api/plugin-host/…` ([`PLUGIN_HOST_ALIAS`])
//! to the Octipus API, stamped with the package's label and this proxy's own
//! secret ([`HOST_API_EGRESS_HEADER`], [`HOST_API_EGRESS_KEY_HEADER`],
//! [`egress_stamp_valid`]).

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONNECTION, HOST, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::ToolContext;
use crate::git::{Denial, EgressJudge, EgressTarget};

/// Set on a 403 the egress policy (or the private-address guard) caused.
pub const EGRESS_REFUSED_HEADER: &str = "x-octipus-egress-refused";

/// `PLUGIN_HOST_ALIAS`: the name a package reaches the host API by; never resolved.
pub const PLUGIN_HOST_ALIAS: &str = "octipus-host.internal";
/// The only path prefix forwarded to the host API.
pub const HOST_API_PATH_PREFIX: &str = "/api/plugin-host/";
/// Stamped on host API requests with the package's label (any client copy is dropped).
pub const HOST_API_EGRESS_HEADER: &str = "x-octipus-plugin-egress";
/// Carries the proxy's own secret, which proves the request came through it.
pub const HOST_API_EGRESS_KEY_HEADER: &str = "x-octipus-plugin-egress-key";

/// A host's addresses (`EgressResolver`).
pub type Resolve = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>> + Send + Sync,
>;

/// The policy's answer for one target: `Some` refuses (`decide` +
/// `reportEgressDenial`, which the judge owns).
pub type Decide = Arc<dyn Fn(&EgressTarget) -> Option<Denial> + Send + Sync>;

type DecideResolved = Arc<dyn Fn(&EgressTarget, &[IpAddr]) -> Option<Denial> + Send + Sync>;

/// What the proxy judges with.
#[derive(Clone)]
pub struct ProxyOptions {
    pub decide: Decide,
    pub resolve: Resolve,
    /// `assertPublicAddress`'s test (`isPrivateIP`).
    pub is_private: fn(IpAddr) -> bool,
}

impl std::fmt::Debug for ProxyOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyOptions").finish_non_exhaustive()
    }
}

/// What a plugin package's proxy lets through (`label`, `allowed`, `hostApi`).
#[derive(Debug, Clone)]
pub struct PluginEgress {
    /// The package name: the refusal log and the host API stamp.
    pub label: String,
    /// The manifest's `network` entries ([`host_allowed`]).
    pub allowed: Vec<String>,
    /// The Octipus API address, for a package granted host scopes.
    pub host_api: Option<SocketAddr>,
}

/// The secrets of every live host API stamp, by package label (`egressKeys`):
/// a label can briefly have two (a restart), hence a list.
static EGRESS_KEYS: LazyLock<Mutex<HashMap<String, Vec<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One live stamp secret of a package; it stops being valid when dropped.
#[derive(Debug)]
pub struct EgressKey {
    label: String,
    key: String,
}

impl EgressKey {
    /// A fresh secret for `label`, valid until this is dropped.
    #[must_use]
    pub fn register(label: &str) -> Self {
        let key = socket_token();
        EGRESS_KEYS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(label.to_owned())
            .or_default()
            .push(key.clone());
        Self {
            label: label.to_owned(),
            key,
        }
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for EgressKey {
    fn drop(&mut self) {
        let mut keys = EGRESS_KEYS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(list) = keys.get_mut(&self.label) {
            list.retain(|k| k != &self.key);
            if list.is_empty() {
                keys.remove(&self.label);
            }
        }
    }
}

/// `egressStampValid`: whether `key` is the secret of a live proxy (or wasm
/// session) of `label`. Constant time per candidate.
#[must_use]
pub fn egress_stamp_valid(label: &str, key: Option<&str>) -> bool {
    use subtle::ConstantTimeEq as _;
    let Some(given) = key.filter(|k| !k.is_empty()) else {
        return false;
    };
    let keys = EGRESS_KEYS.lock().unwrap_or_else(PoisonError::into_inner);
    keys.get(label).is_some_and(|list| {
        list.iter()
            .any(|k| k.len() == given.len() && bool::from(k.as_bytes().ct_eq(given.as_bytes())))
    })
}

/// `parseAllowEntry`: `host`, `*.host`, `host:port` or `*.host:port`
/// (host, wildcard, ports); a missing or out-of-range port allows 443 and 80.
fn parse_allow_entry(entry: &str) -> (String, bool, Vec<u16>) {
    let e = entry.trim();
    // `^(.*?)(?::(\d{1,5}))?$`: a trailing `:` and 1–5 digits is the port.
    let split = e.rfind(':').and_then(|i| {
        let digits = &e[i + 1..];
        (!digits.is_empty() && digits.len() <= 5 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| (&e[..i], digits.parse::<u32>().ok()))
    });
    let (host, port) = split.unwrap_or((e, None));
    let mut host = normalize_host(host);
    let wildcard = host.starts_with("*.");
    if wildcard {
        host = host[2..].to_owned();
    }
    let ports = match port.and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0) {
        Some(p) => vec![p],
        None => vec![443, 80],
    };
    (host, wildcard, ports)
}

/// `hostAllowed`: an exact host match on an allowed port, or for
/// `*.example.com` any subdomain of it (not the apex, not an IP literal).
#[must_use]
pub fn host_allowed(allowed: &[String], host: &str, port: u16) -> bool {
    let h = normalize_host(host);
    if h.is_empty() {
        return false;
    }
    allowed.iter().any(|raw| {
        let (entry, wildcard, ports) = parse_allow_entry(raw);
        if !ports.contains(&port) {
            return false;
        }
        if wildcard {
            h.ends_with(&format!(".{entry}")) && h.parse::<IpAddr>().is_err()
        } else {
            h == entry
        }
    })
}

/// `hostApiPathAllowed`: under `/api/plugin-host/`, with nothing a server
/// could decode into another path (`%`, a backslash, an empty or dot segment).
#[must_use]
pub fn host_api_path_allowed(path: &str) -> bool {
    if !path.starts_with(HOST_API_PATH_PREFIX) || path.contains(['%', '\\']) {
        return false;
    }
    let segments: Vec<&str> = path[1..].split('/').collect();
    let last = segments.len() - 1;
    segments
        .iter()
        .enumerate()
        .all(|(i, s)| (!s.is_empty() || i == last) && *s != "." && *s != "..")
}

/// `hostApiHeaders`: what a host API request carries on: no cookie, no
/// forwarding or Octipus headers of the client's; `target` (an authority) as
/// `Host`; the package's label and the stamp secret when `stamp` is given.
#[must_use]
pub fn host_api_headers(
    headers: &HeaderMap,
    stamp: Option<(&str, &str)>,
    target: &str,
) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in &strip_hop_by_hop(headers) {
        let n = name.as_str();
        if n == "cookie"
            || n == "host"
            || n.starts_with("x-forwarded")
            || n == "forwarded"
            || n.starts_with("x-octipus")
            || n == "x-real-ip"
        {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    let mut set = vec![(HOST.as_str(), target)];
    if let Some((label, key)) = stamp {
        set.extend([
            (HOST_API_EGRESS_HEADER, label),
            (HOST_API_EGRESS_KEY_HEADER, key),
        ]);
    }
    for (name, value) in set {
        if let (Ok(n), Ok(v)) = (
            hyper::header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            out.insert(n, v);
        }
    }
    out
}

/// What one proxy serves with: the judge, and a package's routes.
struct Served {
    options: ProxyOptions,
    decide_resolved: Option<DecideResolved>,
    plugin: Option<PluginEgress>,
    /// The host API stamp's secret ([`EgressProxy`] holds its registration).
    key: Option<String>,
}

/// A running proxy; dropping it stops it and every connection through it.
pub struct EgressProxy {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    /// The unix socket ([`start_with_socket`]); its directory is removed
    /// when the proxy is dropped.
    pub socket: Option<ProxySocket>,
    task: JoinHandle<()>,
    unix_task: Option<JoinHandle<()>>,
    /// Tunnels outlive their hyper connection (the upgrade is detached), so
    /// they watch this: dropping the sender ends every one of them.
    shutdown: watch::Sender<()>,
    /// The host API stamp; it stops being valid when the proxy is dropped.
    stamp: Option<EgressKey>,
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        // The accept loop owns the connection set: aborting it drops them all.
        self.task.abort();
        if let Some(task) = &self.unix_task {
            task.abort();
        }
        if let Some(socket) = &self.socket
            && let Err(err) = std::fs::remove_dir_all(&socket.dir)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(dir = %socket.dir.display(), %err, "Egress proxy: the socket directory could not be removed");
        }
    }
}

/// The proxy's unix socket (`socketPath`, `socketDir`, `socketToken`).
#[derive(Debug, Clone)]
pub struct ProxySocket {
    pub path: PathBuf,
    /// A private directory (0700) holding only the socket.
    pub dir: PathBuf,
    /// Sent first, newline-terminated, on every connection.
    pub token: String,
}

/// `MAX_SOCKET_PATH`: room under the `sun_path` limit.
const MAX_SOCKET_PATH: usize = 100;

type Body = BoxBody<Bytes, hyper::Error>;

/// `startEgressProxy` on loopback, any port.
///
/// # Errors
/// The listener could not be bound.
pub async fn start(options: ProxyOptions) -> io::Result<EgressProxy> {
    listen(Arc::new(Served {
        options,
        decide_resolved: None,
        plugin: None,
        key: None,
    }))
    .await
}

/// A browser proxy checks the operator's rules against the same addresses
/// that the proxy resolves and pins for the connection.
pub(crate) async fn start_browser(
    resolve: Resolve,
    is_private: fn(IpAddr) -> bool,
    judge: Arc<dyn EgressJudge>,
    ctx: ToolContext,
) -> io::Result<EgressProxy> {
    listen(Arc::new(browser_proxy(resolve, is_private, judge, ctx))).await
}

fn browser_proxy(
    resolve: Resolve,
    is_private: fn(IpAddr) -> bool,
    judge: Arc<dyn EgressJudge>,
    ctx: ToolContext,
) -> Served {
    let (precheck, precheck_context) = (Arc::clone(&judge), ctx.clone());
    Served {
        options: ProxyOptions {
            decide: Arc::new(move |target| precheck.refuses_hop(&precheck_context, target, None)),
            resolve,
            is_private,
        },
        decide_resolved: Some(Arc::new(move |target, addresses| {
            let addresses: Vec<_> = addresses.iter().map(ToString::to_string).collect();
            judge.refuses_resolved(&ctx, target, Some(&addresses))
        })),
        plugin: None,
        key: None,
    }
}

/// `startEgressProxy` for a plugin package: only `egress.allowed`, plus the
/// host API when `egress.host_api` is set; with `socket_parent` also the
/// unix socket a sandboxed server is bridged to ([`start_with_socket`]).
///
/// # Errors
/// A listener or the socket directory could not be made.
pub async fn start_plugin(
    options: ProxyOptions,
    egress: PluginEgress,
    socket_parent: Option<Option<&Path>>,
) -> io::Result<EgressProxy> {
    let stamp = egress
        .host_api
        .is_some()
        .then(|| EgressKey::register(&egress.label));
    let served = Arc::new(Served {
        options,
        decide_resolved: None,
        key: stamp.as_ref().map(|k| k.key().to_owned()),
        plugin: Some(egress),
    });
    let mut proxy = match socket_parent {
        Some(parent) => with_socket(served, parent).await?,
        None => listen(served).await?,
    };
    proxy.stamp = stamp;
    Ok(proxy)
}

async fn listen(options: Arc<Served>) -> io::Result<EgressProxy> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let (shutdown, closed) = watch::channel(());
    let listener = Arc::new(listener);
    let task = tokio::spawn(accept_loop(
        move || {
            let listener = Arc::clone(&listener);
            async move { listener.accept().await.map(|(s, _)| s) }
        },
        options,
        closed,
    ));
    Ok(EgressProxy {
        url,
        socket: None,
        task,
        unix_task: None,
        shutdown,
        stamp: None,
    })
}

/// [`start`] plus the unix socket (`unixSocket: true`) in a new private
/// directory under `parent` (`socketDirFor`).
///
/// # Errors
/// A listener or the socket directory could not be made.
pub async fn start_with_socket(
    options: ProxyOptions,
    parent: Option<&Path>,
) -> io::Result<EgressProxy> {
    let served = Arc::new(Served {
        options,
        decide_resolved: None,
        plugin: None,
        key: None,
    });
    with_socket(served, parent).await
}

async fn with_socket(options: Arc<Served>, parent: Option<&Path>) -> io::Result<EgressProxy> {
    let mut proxy = listen(Arc::clone(&options)).await?;
    let dir = socket_dir_for(parent)?;
    let path = dir.join("proxy.sock");
    let token = socket_token();
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }
    };
    let closed = proxy.shutdown.subscribe();
    let (listener, expected) = (Arc::new(listener), Arc::new(token.clone()));
    proxy.unix_task = Some(tokio::spawn(accept_loop(
        move || {
            let (listener, expected) = (Arc::clone(&listener), Arc::clone(&expected));
            async move {
                loop {
                    let (mut stream, _) = listener.accept().await?;
                    if token_matches(&mut stream, &expected).await {
                        return Ok(stream);
                    }
                    tracing::warn!(
                        "Egress proxy socket: a client without this proxy's token was refused"
                    );
                }
            }
        },
        options,
        closed,
    )));
    proxy.socket = Some(ProxySocket { path, dir, token });
    Ok(proxy)
}

/// Serve each accepted stream as an HTTP/1 proxy connection.
async fn accept_loop<S, F, A>(mut accept: A, options: Arc<Served>, closed: watch::Receiver<()>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Future<Output = io::Result<S>>,
    A: FnMut() -> F,
{
    let mut connections = JoinSet::new();
    loop {
        let Ok(socket) = accept().await else {
            continue;
        };
        let options = options.clone();
        let closed = closed.clone();
        connections.spawn(async move {
            let service = service_fn(move |req| serve(req, options.clone(), closed.clone()));
            if let Err(err) = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(socket), service)
                .with_upgrades()
                .await
            {
                tracing::debug!(%err, "Egress proxy connection ended with an error");
            }
        });
        // Reap finished connections so the set does not grow.
        while connections.try_join_next().is_some() {}
    }
}

/// The first line must be this proxy's token, within 5 s and 256 bytes;
/// nothing is parsed before it. Read byte by byte so nothing after the
/// newline is consumed.
async fn token_matches(stream: &mut UnixStream, expected: &str) -> bool {
    use subtle::ConstantTimeEq as _;
    let read = async {
        let mut line = Vec::with_capacity(64);
        loop {
            let byte = stream.read_u8().await.ok()?;
            if byte == b'\n' {
                return Some(line);
            }
            if line.len() >= 256 {
                return None;
            }
            line.push(byte);
        }
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), read).await {
        Ok(Some(given)) => {
            given.len() == expected.len() && bool::from(given.ct_eq(expected.as_bytes()))
        }
        _ => false,
    }
}

/// `randomBytes(32).toString('base64url')`, from the OS generator
/// (two v4 UUIDs: 244 random bits).
fn socket_token() -> String {
    use base64::Engine as _;
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// `socketDirFor`: `parent`, else `$XDG_RUNTIME_DIR`, else the temp
/// directory; a new 0700 directory `egress-<pid>-XXXXXX` whose socket path
/// fits.
fn socket_dir_for(parent: Option<&Path>) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt as _;
    let pid = std::process::id();
    let name = |prefix: &str| {
        let id = uuid::Uuid::new_v4().simple().to_string();
        format!("{prefix}{pid}-{}", &id[..6])
    };
    let fits = |base: &Path| {
        base.join(format!("egress-{pid}-XXXXXX"))
            .join("proxy.sock")
            .as_os_str()
            .len()
            < MAX_SOCKET_PATH
    };
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    for base in parent.map(Path::to_path_buf).into_iter().chain(runtime) {
        if !fits(&base) {
            continue;
        }
        let made = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .and_then(|()| {
                let dir = base.join(name("egress-"));
                std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
                Ok(dir)
            });
        if let Ok(dir) = made {
            return Ok(dir);
        }
    }
    let tmp = std::env::temp_dir();
    let tmp = if fits(&tmp) {
        tmp
    } else {
        PathBuf::from("/tmp")
    };
    if parent.is_some() {
        tracing::warn!(dir = %tmp.display(), "Egress proxy socket falls back to the temp directory; firejail's --private-tmp may hide it from the sandbox");
    }
    let dir = tmp.join(name("octipus-egress-"));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

/// `cleanStaleShellSockets`: remove `egress-<pid>-…` directories under
/// `parent` whose process is gone (a crashed run never closed them). A
/// directory without a pid is removed when it is older than `started`.
pub fn clean_stale_sockets(
    parent: &Path,
    started: std::time::SystemTime,
    alive: &dyn Fn(i32) -> bool,
) {
    let entries = match std::fs::read_dir(parent) {
        Ok(e) => e,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::warn!(parent = %parent.display(), %err, "Shell egress: the proxy socket directory could not be listed");
            }
            return;
        }
    };
    let own = i32::try_from(std::process::id()).unwrap_or(-1);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = name.strip_prefix("egress-") else {
            continue;
        };
        let path = entry.path();
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let pid = (!digits.is_empty() && rest[digits.len()..].starts_with('-'))
            .then(|| digits.parse::<i32>().ok())
            .flatten();
        let stale = match pid {
            Some(pid) => pid != own && !alive(pid),
            None => entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m < started),
        };
        if stale && let Err(err) = std::fs::remove_dir_all(&path) {
            tracing::warn!(path = %path.display(), %err, "Shell egress: a stale proxy socket directory could not be removed");
        }
    }
}

/// Whether a process with this pid exists (EPERM: it does, as another user's).
#[must_use]
pub fn process_alive(pid: i32) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return false;
    };
    match rustix::process::test_kill_process(pid) {
        Ok(()) => true,
        Err(e) => e == rustix::io::Errno::PERM,
    }
}

fn text(status: StatusCode, body: String, refused: Option<&str>) -> Response<Body> {
    let mut res = Response::new(
        Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed(),
    );
    *res.status_mut() = status;
    let headers = res.headers_mut();
    headers.insert("content-type", HeaderValue::from_static("text/plain"));
    if let Some(reason) = refused
        && let Ok(v) = HeaderValue::from_str(&header_safe(reason))
    {
        headers.insert(EGRESS_REFUSED_HEADER, v);
    }
    res
}

/// `headerSafe`: printable ASCII only (per UTF-16 unit), at most 300 units.
fn header_safe(value: &str) -> String {
    value
        .encode_utf16()
        .take(300)
        .map(|u| {
            if (0x20..=0x7e).contains(&u) {
                char::from(u8::try_from(u).unwrap_or(b'?'))
            } else {
                '?'
            }
        })
        .collect()
}

/// `normalizeHost`.
fn normalize_host(host: &str) -> String {
    let mut h = host.trim().to_lowercase();
    if h.starts_with('[') && h.ends_with(']') && h.len() >= 2 {
        h = h[1..h.len() - 1].to_owned();
    }
    if let Some(stripped) = h.strip_suffix('.') {
        h = stripped.to_owned();
    }
    h
}

/// `parseAuthority`: `host:port` of a `CONNECT` (IPv6 bracketed).
fn parse_authority(authority: &str) -> Option<(String, u16)> {
    let a = authority.trim();
    let (host, port) = if a.starts_with('[') {
        let end = a.find(']')?;
        (&a[..=end], a[end + 1..].strip_prefix(':')?)
    } else {
        a.rsplit_once(':')?
    };
    let bracketed = host.starts_with('[');
    if host.is_empty()
        || (!bracketed && host.contains(['[', ']', ':']))
        || (bracketed && host[1..host.len() - 1].contains(['[', ']']))
        || port.is_empty()
        || port.len() > 5
        || !port.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let port: u16 = port.parse().ok().filter(|p| *p >= 1)?;
    Some((normalize_host(host), port))
}

/// `stripHopByHop`.
fn strip_hop_by_hop(headers: &HeaderMap) -> HeaderMap {
    const HOP_BY_HOP: [&str; 7] = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    let listed: Vec<String> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let n = name.as_str();
        if HOP_BY_HOP.contains(&n) || listed.iter().any(|l| l == n) || n.starts_with("proxy-") {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// `policyRefusal`'s text, or `None` when the policy allows.
#[must_use]
pub fn policy_refusal(
    options: &ProxyOptions,
    host: &str,
    port: u16,
    scheme: &'static str,
) -> Option<String> {
    (options.decide)(&target(host, port, scheme)).map(|d| refusal_text(&d, port))
}

fn target(host: &str, port: u16, scheme: &'static str) -> EgressTarget {
    EgressTarget {
        host: host.to_owned(),
        port: u32::from(port),
        scheme,
    }
}

fn refusal_text(denial: &Denial, port: u16) -> String {
    format!(
        "Egress policy denies {}:{port} ({})",
        denial.host, denial.rule
    )
}

/// Resolve a public destination and return the address to connect to.
///
/// # Errors
/// The host does not resolve, or resolves to a private address.
pub async fn vet(
    options: &ProxyOptions,
    host: &str,
    port: u16,
) -> Result<IpAddr, (StatusCode, String)> {
    let (first, _) = vetted_addresses(options, host, port).await?;
    Ok(first)
}

async fn vetted_addresses(
    options: &ProxyOptions,
    host: &str,
    port: u16,
) -> Result<(IpAddr, Vec<IpAddr>), (StatusCode, String)> {
    let addresses = (options.resolve)(host.to_owned()).await.map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("Could not resolve {host}: {err}"),
        )
    })?;
    let Some(first) = addresses.first().copied() else {
        return Err((StatusCode::BAD_GATEWAY, format!("Could not resolve {host}")));
    };
    if let Some(private) = addresses.iter().find(|a| (options.is_private)(**a)) {
        tracing::warn!(host, port, address = %private, "Egress proxy request refused: host resolves to a private address");
        return Err((
            StatusCode::FORBIDDEN,
            format!("Host {host} resolves to a private or reserved address ({private}); refused"),
        ));
    }
    Ok((first, addresses))
}

impl Served {
    async fn vet(
        &self,
        host: &str,
        port: u16,
        scheme: &'static str,
    ) -> Result<IpAddr, (StatusCode, String)> {
        let (first, addresses) = vetted_addresses(&self.options, host, port).await?;
        if let Some(decide) = &self.decide_resolved {
            let target = target(host, port, scheme);
            // Any denied address refuses the lookup. An allow on a different
            // address must also not authorize the pinned connection.
            let denied = decide(&target, &addresses).or_else(|| {
                (addresses.len() > 1)
                    .then(|| decide(&target, std::slice::from_ref(&first)))
                    .flatten()
            });
            if let Some(denial) = denied {
                return Err((StatusCode::FORBIDDEN, refusal_text(&denial, port)));
            }
        }
        Ok(first)
    }
}

async fn serve(
    req: Request<Incoming>,
    served: Arc<Served>,
    closed: watch::Receiver<()>,
) -> Result<Response<Body>, Infallible> {
    if req.method() == Method::CONNECT {
        return Ok(tunnel(req, &served, closed).await);
    }
    let options = &served.options;
    let Ok(target) = url::Url::parse(&req.uri().to_string()) else {
        return Ok(text(
            StatusCode::BAD_REQUEST,
            "Proxy requests must use an absolute http:// URL\n".into(),
            None,
        ));
    };
    if target.scheme() != "http" {
        return Ok(text(
            StatusCode::BAD_REQUEST,
            "Only http:// is forwarded; use CONNECT for https\n".into(),
            None,
        ));
    }
    let host = normalize_host(target.host_str().unwrap_or_default());
    let port = target.port().unwrap_or(80);
    if let Some(plugin) = &served.plugin {
        if host == PLUGIN_HOST_ALIAS {
            return Ok(host_api(req, &target, port, plugin, served.key.as_deref()).await);
        }
        if !host_allowed(&plugin.allowed, &host, port) {
            refuse(plugin, &host, port, "http");
            return Ok(text(
                StatusCode::FORBIDDEN,
                format!("Host {host}:{port} is not declared in this package's network list\n"),
                None,
            ));
        }
    }
    if let Some(refused) = policy_refusal(options, &host, port, "http") {
        return Ok(text(
            StatusCode::FORBIDDEN,
            format!("{refused}\n"),
            Some(&refused),
        ));
    }
    let ip = match served.vet(&host, port, "http").await {
        Ok(ip) => ip,
        Err((status, message)) => {
            let header = (status == StatusCode::FORBIDDEN).then_some(message.as_str());
            return Ok(text(status, format!("{message}\n"), header));
        }
    };
    Ok(forward(req, &target, ip, port).await.unwrap_or_else(|err| {
        text(
            StatusCode::BAD_GATEWAY,
            format!("Upstream error: {err}\n"),
            None,
        )
    }))
}

/// A refused request of a package, logged with it.
fn refuse(plugin: &PluginEgress, host: &str, port: u16, kind: &str) {
    tracing::warn!(pkg = %plugin.label, host, port, kind, "Plugin package network request refused: host not declared in its manifest");
}

/// `path?query` of a target.
fn path_and_query(target: &url::Url) -> String {
    match target.query() {
        Some(q) => format!("{}?{q}", target.path()),
        None => target.path().to_owned(),
    }
}

/// The host API: a fixed internal target, never resolved, never another port or path.
async fn host_api(
    req: Request<Incoming>,
    target: &url::Url,
    port: u16,
    plugin: &PluginEgress,
    key: Option<&str>,
) -> Response<Body> {
    let (Some(api), Some(key)) = (plugin.host_api, key) else {
        tracing::warn!(pkg = %plugin.label, path = target.path(), "Plugin package host API request refused");
        return text(
            StatusCode::FORBIDDEN,
            "This package declares no host API scopes\n".into(),
            None,
        );
    };
    if port != 80 || !host_api_path_allowed(target.path()) {
        tracing::warn!(pkg = %plugin.label, port, path = target.path(), "Plugin package host API request refused");
        return text(
            StatusCode::FORBIDDEN,
            format!("Only {HOST_API_PATH_PREFIX}… on port 80 reaches the host API\n"),
            None,
        );
    }
    let (parts, body) = req.into_parts();
    let headers = host_api_headers(&parts.headers, Some((&plugin.label, key)), &api.to_string());
    send(api, parts.method, path_and_query(target), headers, body)
        .await
        .unwrap_or_else(|err| {
            text(
                StatusCode::BAD_GATEWAY,
                format!("Host API error: {err}\n"),
                None,
            )
        })
}

/// Forward one plain-HTTP request to the vetted address.
async fn forward(
    req: Request<Incoming>,
    target: &url::Url,
    ip: IpAddr,
    port: u16,
) -> Result<Response<Body>, String> {
    let (parts, body) = req.into_parts();
    let mut headers = strip_hop_by_hop(&parts.headers);
    // The Host the server sees is the target's, never what the client sent.
    let authority = match target.port() {
        Some(p) => format!("{}:{p}", target.host_str().unwrap_or_default()),
        None => target.host_str().unwrap_or_default().to_owned(),
    };
    headers.insert(
        HOST,
        HeaderValue::from_str(&authority).map_err(|e| e.to_string())?,
    );
    send(
        SocketAddr::new(ip, port),
        parts.method,
        path_and_query(target),
        headers,
        body,
    )
    .await
}

/// One request to `addr` on its own connection; the answer without hop-by-hop headers.
async fn send(
    addr: SocketAddr,
    method: Method,
    path: String,
    headers: HeaderMap,
    body: Incoming,
) -> Result<Response<Body>, String> {
    let stream = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(%err, "Egress proxy upstream connection ended with an error");
        }
    });
    let mut up = Request::builder()
        .method(method)
        .uri(path)
        .body(body)
        .map_err(|e| e.to_string())?;
    *up.headers_mut() = headers;
    let res = sender.send_request(up).await.map_err(|e| e.to_string())?;
    let (mut parts, body) = res.into_parts();
    parts.headers = strip_hop_by_hop(&parts.headers);
    Ok(Response::from_parts(parts, body.boxed()))
}

async fn tunnel(
    req: Request<Incoming>,
    served: &Served,
    mut closed: watch::Receiver<()>,
) -> Response<Body> {
    let options = &served.options;
    let authority = req
        .uri()
        .authority()
        .map(ToString::to_string)
        .unwrap_or_default();
    let Some((host, port)) = parse_authority(&authority) else {
        return text(StatusCode::BAD_REQUEST, String::new(), None);
    };
    // The host API is plain HTTP through the proxy only: no tunnel to it, whatever is declared.
    if let Some(plugin) = &served.plugin
        && (host == PLUGIN_HOST_ALIAS || !host_allowed(&plugin.allowed, &host, port))
    {
        refuse(plugin, &host, port, "connect");
        return text(
            StatusCode::FORBIDDEN,
            "Host not declared in this package's network list\n".into(),
            None,
        );
    }
    // A tunnel's contents are opaque: it is judged as https.
    if let Some(refused) = policy_refusal(options, &host, port, "https") {
        return text(StatusCode::FORBIDDEN, format!("{refused}\n"), None);
    }
    let ip = match served.vet(&host, port, "https").await {
        Ok(ip) => ip,
        Err((status, message)) => return text(status, format!("{message}\n"), None),
    };
    let Ok(mut upstream) = TcpStream::connect(SocketAddr::new(ip, port)).await else {
        return text(StatusCode::BAD_GATEWAY, String::new(), None);
    };
    tokio::spawn(async move {
        match hyper::upgrade::on(req).await {
            Ok(upgraded) => {
                let mut client = TokioIo::new(upgraded);
                tokio::select! {
                    res = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {
                        if let Err(err) = res {
                            tracing::debug!(%err, "Egress proxy tunnel ended with an error");
                        }
                    }
                    // Only errors once the proxy is dropped: both ends close.
                    _ = closed.changed() => {}
                }
            }
            Err(err) => tracing::debug!(%err, "Egress proxy tunnel was not upgraded"),
        }
    });
    Response::new(
        Full::new(Bytes::new())
            .map_err(|never| match never {})
            .boxed(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_and_header_rules_match_node() {
        assert_eq!(
            parse_authority("Example.COM.:443"),
            Some(("example.com".into(), 443))
        );
        assert_eq!(parse_authority("[::1]:8443"), Some(("::1".into(), 8443)));
        assert_eq!(parse_authority("example.com"), None);
        assert_eq!(parse_authority("example.com:0"), None);
        assert_eq!(parse_authority("example.com:65536"), None);
        assert_eq!(parse_authority("a:b:443"), None);
        assert_eq!(header_safe("ä\u{1F600}x"), "???x");
        assert_eq!(header_safe(&"a".repeat(400)).len(), 300);
    }

    #[tokio::test]
    async fn browser_proxy_enforces_cidr_rules_on_its_resolved_addresses() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::egress_policy::{EgressPolicy, PolicyJudge};

        let policy = serde_json::from_value::<EgressPolicy>(serde_json::json!({
            "rules": [{ "action": "deny", "cidr": "203.0.114.0/24" }],
        }))
        .unwrap();
        let judge = PolicyJudge::active(policy, "browser", "browser", None)
            .unwrap()
            .with_resolver(Box::new(|_| panic!("the proxy owns DNS resolution")));
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&lookups);
        let allowed = IpAddr::from([93, 184, 216, 34]);
        let denied = IpAddr::from([203, 0, 114, 9]);
        let proxy = browser_proxy(
            Arc::new(move |host| {
                counted.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    Ok(if host == "mixed.invalid" {
                        vec![allowed, denied]
                    } else {
                        vec![allowed]
                    })
                })
            }),
            octipus_models::ssrf::is_private_ip,
            Arc::new(judge),
            ToolContext::default(),
        );

        for (port, scheme) in [(80, "http"), (443, "https")] {
            assert!(policy_refusal(&proxy.options, "mixed.invalid", port, scheme).is_none());
            let (status, message) = proxy.vet("mixed.invalid", port, scheme).await.unwrap_err();
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(message.contains("203.0.114.0/24"), "{message}");
            assert_eq!(
                proxy.vet("allowed.invalid", port, scheme).await,
                Ok(allowed)
            );
        }
        assert_eq!(lookups.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn browser_proxy_requires_the_pinned_address_to_be_allowed() {
        use crate::egress_policy::{EgressPolicy, PolicyJudge};

        let policy = serde_json::from_value::<EgressPolicy>(serde_json::json!({
            "default": "deny",
            "rules": [{ "action": "allow", "cidr": "93.184.216.0/24" }],
        }))
        .unwrap();
        let judge = PolicyJudge::active(policy, "browser", "browser", None).unwrap();
        let allowed = IpAddr::from([93, 184, 216, 34]);
        let outside = IpAddr::from([203, 0, 114, 9]);
        let proxy = browser_proxy(
            Arc::new(move |_| Box::pin(async move { Ok(vec![outside, allowed]) })),
            octipus_models::ssrf::is_private_ip,
            Arc::new(judge),
            ToolContext::default(),
        );

        assert!(policy_refusal(&proxy.options, "mixed.invalid", 443, "https").is_none());
        let (status, message) = proxy.vet("mixed.invalid", 443, "https").await.unwrap_err();
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(message.contains("default (deny)"), "{message}");
    }

    /// shell-egress.test.ts: "the proxy socket answers only a client that
    /// sends this command's token"; the directory is private and goes with
    /// the proxy.
    #[tokio::test]
    async fn the_socket_answers_only_a_client_with_the_token() {
        use std::os::unix::fs::PermissionsExt as _;
        use tokio::io::AsyncWriteExt as _;
        let parent = tempfile::tempdir().unwrap();
        let options = ProxyOptions {
            decide: Arc::new(|t: &EgressTarget| {
                Some(Denial {
                    host: t.host.clone(),
                    rule: "default (deny)".into(),
                })
            }),
            resolve: Arc::new(|_| Box::pin(async { Ok(Vec::new()) })),
            is_private: |_| true,
        };
        let proxy = start_with_socket(options, Some(parent.path()))
            .await
            .unwrap();
        let socket = proxy.socket.clone().unwrap();
        assert!(socket.dir.starts_with(parent.path()));
        let name = socket
            .dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.starts_with(&format!("egress-{}-", std::process::id())),
            "{name}"
        );
        let mode = std::fs::metadata(&socket.dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let request = b"GET http://denied.example/ HTTP/1.1\r\nhost: denied.example\r\nconnection: close\r\n\r\n";
        let ask = |token: String| {
            let path = socket.path.clone();
            async move {
                let mut s = UnixStream::connect(&path).await.unwrap();
                s.write_all(format!("{token}\n").as_bytes()).await.unwrap();
                s.write_all(request).await.unwrap();
                let mut out = Vec::new();
                let _ = s.read_to_end(&mut out).await;
                String::from_utf8_lossy(&out).into_owned()
            }
        };
        assert_eq!(ask("wrong".into()).await, "");
        assert_eq!(ask(format!("{}x", socket.token)).await, "");
        let answer = ask(socket.token.clone()).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
        assert!(answer.contains(EGRESS_REFUSED_HEADER), "{answer}");
        drop(proxy);
        assert!(!socket.dir.exists());
    }

    /// shell-egress.test.ts: "stale socket directories are removed only when
    /// their process is gone".
    #[test]
    fn stale_socket_directories_go_only_with_their_process() {
        let parent = tempfile::tempdir().unwrap();
        let own = std::process::id();
        for name in [
            "egress-999999-aaaaaa".to_owned(),
            "egress-4242-bbbbbb".to_owned(),
            format!("egress-{own}-cccccc"),
            "other-1-dddddd".to_owned(),
            "egress-old".to_owned(),
        ] {
            std::fs::create_dir(parent.path().join(name)).unwrap();
        }
        let later = std::time::SystemTime::now() + std::time::Duration::from_mins(1);
        clean_stale_sockets(parent.path(), later, &|pid| pid == 4242);
        let mut left: Vec<_> = std::fs::read_dir(parent.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let mut want = vec![
            "egress-4242-bbbbbb".to_owned(),
            format!("egress-{own}-cccccc"),
            "other-1-dddddd".to_owned(),
        ];
        want.sort();
        assert_eq!(left, want);
        assert!(process_alive(i32::try_from(own).unwrap()));
    }
}
