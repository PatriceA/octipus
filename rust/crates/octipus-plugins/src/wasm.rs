//! Runtime `wasm` (decision D6): a plugin is a `wasm32-wasip2` component whose
//! `wasi:cli/run` is a stdio MCP server. It runs in-process under `wasmtime`
//! with nothing but what it is granted:
//!
//! - files: its package directory read-only at `/plugin`, its data directory
//!   (if any) read-write at `/data`; nothing else exists for it;
//! - network: no sockets and no name lookup; outbound HTTP only through
//!   `wasi:http`, and only to the Octipus host API origin and the hosts its
//!   manifest declares in `network` (which must resolve to public addresses);
//! - environment: only the variables the host sets;
//! - compute: a fuel budget (instructions), a linear-memory cap, a wall-clock
//!   deadline and a cap on what it may write to stdout.
//!
//! Each MCP exchange runs in a fresh instance ([`WasmPlugin::session`]): the
//! requests go in on stdin, which then closes, and the server answers on
//! stdout before its `run` returns. No state survives between calls (plugin
//! state lives in the host: its store and data directory), and the limits
//! apply per call.
// ponytail: one instance per exchange; a long-lived instance with per-call fuel top-up when a plugin needs warm in-memory state.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use http_body_util::BodyExt;
use serde_json::Value;
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::p2::bindings::CommandPre;
use wasmtime_wasi::p2::pipe::{MemoryInputPipe, MemoryOutputPipe};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    Error as HttpError, RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks,
    WasiHttpView,
};

use octipus_tools::egress_proxy::{
    EgressKey, ProxyOptions, host_allowed, host_api_headers, host_api_path_allowed, policy_refusal,
    vet,
};

use crate::PluginError;

/// What one call may consume.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Fuel (roughly wasm instructions) for the whole exchange.
    pub fuel: u64,
    /// The linear memory the instance may grow to, in bytes.
    pub memory_bytes: usize,
    /// Wall-clock deadline for the exchange.
    pub timeout: Duration,
    /// What the server may write to stdout, in bytes.
    pub max_output: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            // About half a minute of tight-loop compute on a current x86-64 core.
            fuel: 1_000_000_000_000,
            memory_bytes: 256 * 1024 * 1024,
            timeout: Duration::from_mins(2),
            max_output: 16 * 1024 * 1024,
        }
    }
}

/// What a plugin is granted for one call.
#[derive(Debug, Clone, Default)]
pub struct Grants {
    /// The Octipus host API origin (`http://127.0.0.1:3000`); `None`: no host API.
    pub host_api: Option<String>,
    /// The manifest's `network` hosts (`api.example.com`, `api.example.com:8443`).
    pub network: Vec<String>,
    /// The plugin's data directory, mounted read-write at `/data`.
    pub data_dir: Option<PathBuf>,
    /// Environment variables the server sees (nothing else is inherited).
    pub env: Vec<(String, String)>,
    /// The package name: host API requests are stamped with it and a secret
    /// valid while the call runs (`x-octipus-plugin-egress`, as the egress
    /// proxy stamps a `package` server's); `None`: not stamped.
    pub label: Option<String>,
    /// The operator's egress policy and resolver for declared hosts; `None`:
    /// no policy, the system resolver, [`is_private_ip`].
    pub egress: Option<ProxyOptions>,
}

/// The engine every wasm plugin runs on: compiled once, shared.
pub struct WasmRuntime {
    engine: Engine,
    linker: Linker<State>,
}

impl WasmRuntime {
    /// An engine with fuel metering and the `wasi:cli` + `wasi:http` imports.
    ///
    /// # Errors
    /// When `wasmtime` cannot set up its engine.
    pub fn new() -> Result<Self, PluginError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).map_err(PluginError::engine)?;
        let mut linker = Linker::new(&engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(PluginError::engine)?;
        wasmtime_wasi_http::p2::add_only_http_to_linker_async(&mut linker)
            .map_err(PluginError::engine)?;
        Ok(Self { engine, linker })
    }

    /// Compile the component of a `wasm` package: `entry` (a `.wasm` file in
    /// `dir`, checked by the manifest rules) must be a `wasi:cli/command`.
    ///
    /// # Errors
    /// A manifest that is not a valid `wasm` manifest, an entry that cannot
    /// be read or is not a component with the command world.
    pub fn load(&self, dir: &Path, manifest: &Value) -> Result<WasmPlugin, PluginError> {
        let problems = octipus_core::plugin_runtime::runtime_problems(manifest);
        if !problems.is_empty() {
            return Err(PluginError::Manifest(problems.join("; ")));
        }
        if manifest.get("runtime").and_then(Value::as_str) != Some("wasm") {
            return Err(PluginError::Manifest("runtime must be \"wasm\"".into()));
        }
        let entry = manifest
            .get("entry")
            .and_then(Value::as_str)
            .ok_or_else(|| PluginError::Manifest("entry is required".into()))?;
        let bytes = std::fs::read(dir.join(entry))
            .map_err(|e| PluginError::Load(format!("{entry}: {e}")))?;
        self.load_bytes(dir, &bytes)
    }

    /// Compile a component from its bytes, the package files served from `dir`.
    ///
    /// # Errors
    /// Bytes that are not a component with the `wasi:cli/command` world.
    pub fn load_bytes(&self, dir: &Path, bytes: &[u8]) -> Result<WasmPlugin, PluginError> {
        let component = Component::new(&self.engine, bytes)
            .map_err(|e| PluginError::Load(format!("not a wasm component: {e:#}")))?;
        let pre = self
            .linker
            .instantiate_pre(&component)
            .and_then(CommandPre::new)
            .map_err(|e| PluginError::Load(format!("not a wasi:cli command component: {e:#}")))?;
        Ok(WasmPlugin {
            engine: self.engine.clone(),
            pre,
            dir: dir.to_path_buf(),
        })
    }
}

/// A compiled plugin, ready to run calls.
pub struct WasmPlugin {
    engine: Engine,
    pre: CommandPre<State>,
    dir: PathBuf,
}

pub use crate::mcp::Session;

impl WasmPlugin {
    /// Run one instance: `requests` as JSON lines on stdin, then EOF; the
    /// answers it wrote to stdout. The instance is gone when this returns.
    ///
    /// # Errors
    /// A trap (fuel or memory exhausted, a crash), the deadline, or stdout
    /// that is not JSON lines.
    pub async fn session(
        &self,
        requests: &[Value],
        grants: &Grants,
        limits: &Limits,
    ) -> Result<Session, PluginError> {
        let mut input = String::new();
        for r in requests {
            input.push_str(&r.to_string());
            input.push('\n');
        }
        let stdout = MemoryOutputPipe::new(limits.max_output);
        let stderr = MemoryOutputPipe::new(64 * 1024);
        let mut wasi = WasiCtxBuilder::new();
        wasi.stdin(MemoryInputPipe::new(input))
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .envs(&grants.env)
            .allow_tcp(false)
            .allow_udp(false)
            .allow_ip_name_lookup(false);
        wasi.preopened_dir(&self.dir, "/plugin", FsPerms::ReadOnly)
            .map_err(|e| PluginError::Load(format!("package directory: {e:#}")))?;
        if let Some(data) = &grants.data_dir {
            wasi.preopened_dir(data, "/data", FsPerms::ReadWrite)
                .map_err(|e| PluginError::Load(format!("data directory: {e:#}")))?;
        }
        // The stamp's secret is valid while this instance runs.
        let stamp = grants
            .host_api
            .as_ref()
            .and(grants.label.as_deref())
            .map(EgressKey::register);
        let state = State {
            wasi: wasi.build(),
            http: WasiHttpCtx::new(),
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(limits.memory_bytes)
                .trap_on_grow_failure(true)
                .build(),
            policy: EgressPolicy {
                host_api: grants.host_api.clone(),
                network: grants.network.clone(),
                stamp: stamp
                    .as_ref()
                    .map(|k| (k.label().to_owned(), k.key().to_owned())),
                egress: grants.egress.clone().unwrap_or_else(|| ProxyOptions {
                    decide: std::sync::Arc::new(|_| None),
                    resolve: std::sync::Arc::new(|name: String| {
                        Box::pin(octipus_models::ssrf::system_resolve(name))
                    }),
                    is_private: is_private_ip,
                }),
                body_budget: std::sync::Arc::new(tokio::sync::Semaphore::new(limits.memory_bytes)),
            },
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|s| &mut s.limits);
        store.set_fuel(limits.fuel).map_err(PluginError::engine)?;
        // Yield to tokio now and then, so the deadline can stop a busy loop.
        store
            .fuel_async_yield_interval(Some(10_000_000))
            .map_err(PluginError::engine)?;
        let run = async {
            let command = self.pre.instantiate_async(&mut store).await?;
            command.wasi_cli_run().call_run(&mut store).await
        };
        let outcome = tokio::time::timeout(limits.timeout, run).await;
        drop(stamp);
        let stderr_text = String::from_utf8_lossy(&stderr.contents()).into_owned();
        match outcome {
            Err(_) => return Err(PluginError::Timeout(limits.timeout)),
            Ok(Err(trap)) => {
                // A guest `exit(0)` is a clean end; anything else is a crash.
                if trap
                    .downcast_ref::<wasmtime_wasi::I32Exit>()
                    .is_none_or(|e| e.0 != 0)
                {
                    return Err(PluginError::trap(&trap, &stderr_text));
                }
            }
            Ok(Ok(Err(()))) => {
                return Err(PluginError::Crashed(format!(
                    "the server exited with an error{}",
                    crate::mcp::stderr_suffix(&stderr_text)
                )));
            }
            Ok(Ok(Ok(()))) => {}
        }
        let answers = crate::mcp::parse_answers(&stdout.contents())?;
        Ok(Session {
            answers,
            stderr: stderr_text,
        })
    }

    async fn exchange(
        &self,
        requests: Vec<(&str, Value)>,
        grants: &Grants,
        limits: &Limits,
    ) -> Result<Vec<Value>, PluginError> {
        let (lines, ids) = crate::mcp::lines(requests);
        let session = self.session(&lines, grants, limits).await?;
        crate::mcp::results(&session, &ids)
    }

    /// The tools the server lists (`tools/list`).
    ///
    /// # Errors
    /// As [`WasmPlugin::session`], or an answer without a `tools` list.
    pub async fn list_tools(
        &self,
        grants: &Grants,
        limits: &Limits,
    ) -> Result<Vec<Value>, PluginError> {
        crate::mcp::tools_of(
            self.exchange(vec![crate::mcp::list_request()], grants, limits)
                .await?,
        )
    }

    /// One `tools/call`; `meta` is sent as `params._meta` (the host API grant
    /// goes in `meta["octipus/host"]`). The MCP result (`content`, `isError`).
    ///
    /// # Errors
    /// As [`WasmPlugin::session`].
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: &Value,
        meta: Option<&Value>,
        grants: &Grants,
        limits: &Limits,
    ) -> Result<Value, PluginError> {
        let req = crate::mcp::call_request(tool, arguments, meta);
        Ok(self
            .exchange(vec![req], grants, limits)
            .await?
            .pop()
            .unwrap_or(Value::Null))
    }
}

/// The store data of one instance.
struct State {
    wasi: WasiCtx,
    http: WasiHttpCtx,
    table: ResourceTable,
    limits: StoreLimits,
    policy: EgressPolicy,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for State {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.policy,
        }
    }
}

/// Where a plugin's `wasi:http` requests may go.
struct EgressPolicy {
    host_api: Option<String>,
    network: Vec<String>,
    /// The package label and the session's stamp secret.
    stamp: Option<(String, String)>,
    /// The operator's policy and resolver, for declared hosts.
    egress: ProxyOptions,
    /// Bytes of request bodies to declared hosts held in host memory at
    /// once, across all of this session's in-flight requests: no more than
    /// the guest itself may hold.
    body_budget: std::sync::Arc<tokio::sync::Semaphore>,
}

impl EgressPolicy {
    /// `Some(true)`: the host API (any address, it is Octipus itself);
    /// `Some(false)`: a declared host (public addresses only); `None`: refused.
    fn classify(&self, scheme: &str, authority: &str) -> Option<bool> {
        let origin = format!("{scheme}://{authority}");
        if self
            .host_api
            .as_deref()
            .is_some_and(|h| h.trim_end_matches('/').eq_ignore_ascii_case(&origin))
        {
            return Some(true);
        }
        let (host, port) = split_authority(authority);
        let port = port
            .and_then(|p| p.parse().ok())
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        // The egress proxy's rule (`hostAllowed`): exact or `*.` hosts, 443/80 or the named port.
        host_allowed(&self.network, host, port).then_some(false)
    }
}

fn split_authority(a: &str) -> (&str, Option<&str>) {
    // `[v6]:port`, `host:port`, `host`.
    if let Some(rest) = a.strip_prefix('[') {
        return match rest.split_once(']') {
            Some((h, p)) => (h, p.strip_prefix(':')),
            None => (a, None),
        };
    }
    match a.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, Some(p)),
        _ => (a, None),
    }
}

/// Loopback, private, link-local, unique-local, multicast, unspecified,
/// documentation or shared (CGNAT) addresses: never reachable by a declared host.
pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || s[0] == 0x2001 && s[1] == 0x0db8
        }
    }
}

impl WasiHttpHooks for EgressPolicy {
    fn send_request(
        &mut self,
        request: http::Request<WasiBody>,
        options: Option<RequestOptions>,
        fut: Box<dyn Future<Output = Result<(), HttpError>> + Send>,
    ) -> Box<dyn Future<Output = Result<(http::Response<WasiBody>, IoFuture), HttpError>> + Send>
    {
        drop(fut);
        let mut request = request;
        let uri = request.uri().clone();
        let scheme = uri.scheme_str().unwrap_or("http").to_ascii_lowercase();
        let authority = uri
            .authority()
            .map(|a| a.as_str().to_owned())
            .unwrap_or_default();
        let mut class = self.classify(&scheme, &authority);
        if class == Some(true) {
            // The host API: its paths only, stamped, nothing of the client's that names Octipus.
            if host_api_path_allowed(uri.path()) {
                let stamp = self.stamp.as_ref().map(|(l, k)| (l.as_str(), k.as_str()));
                *request.headers_mut() = host_api_headers(request.headers(), stamp, &authority);
            } else {
                class = None;
            }
        }
        let host = split_authority(&authority).0.to_ascii_lowercase();
        let port = uri
            .port_u16()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        let egress = self.egress.clone();
        let budget = self.body_budget.clone();
        Box::new(async move {
            let Some(host_api) = class else {
                return Err(HttpError::HttpRequestDenied);
            };
            if host_api {
                // Octipus itself, by the address it was granted as.
                let (res, io) = wasmtime_wasi_http::default_send_request(request, options).await?;
                return Ok((res.map(BodyExt::boxed_unsync), Box::new(io) as IoFuture));
            }
            // A declared host: the operator's policy, then one resolution
            // whose vetted address is the one connected to.
            let judged = if scheme == "https" { "https" } else { "http" };
            if let Some(refusal) = policy_refusal(&egress, &host, port, judged) {
                tracing::warn!(%host, port, %refusal, "Plugin request refused by the egress policy");
                return Err(HttpError::HttpRequestDenied);
            }
            let ip = vet(&egress, &host, port)
                .await
                .map_err(|(status, message)| {
                    tracing::warn!(%host, port, %message, "Plugin request refused");
                    if status == http::StatusCode::FORBIDDEN {
                        HttpError::HttpRequestDenied
                    } else {
                        HttpError::DnsError {
                            rcode: Some("address not available".into()),
                            info_code: None,
                        }
                    }
                })?;
            let res =
                send_pinned(request, options, &host, SocketAddr::new(ip, port), &budget).await?;
            Ok((res, Box::new(async { Ok(()) }) as IoFuture))
        })
    }
}

/// Send `request` to `addr` only (no second resolution): TLS still checks
/// the certificate against `host`, no redirect is followed, no proxy is used.
/// The body is buffered against `budget` (one permit per byte, held until
/// the response arrives); a body the budget cannot cover is refused before
/// anything is sent.
// ponytail: one client per request; share one per session if plugins make many calls.
async fn send_pinned(
    request: http::Request<WasiBody>,
    options: Option<RequestOptions>,
    host: &str,
    addr: SocketAddr,
    budget: &std::sync::Arc<tokio::sync::Semaphore>,
) -> Result<http::Response<WasiBody>, HttpError> {
    let connect = options
        .and_then(|o| o.connect_timeout)
        .unwrap_or(Duration::from_mins(10));
    let first_byte = options
        .and_then(|o| o.first_byte_timeout)
        .unwrap_or(Duration::from_mins(10));
    let internal = |e: &dyn std::fmt::Display| HttpError::InternalError(Some(e.to_string()));
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve(host, addr)
        .connect_timeout(connect)
        .build()
        .map_err(|e| internal(&e))?;
    let (parts, mut body) = request.into_parts();
    // ponytail: buffered (reqwest needs a `Sync` body, `WasiBody` is not), so
    // budgeted per session; a streaming sender would need no budget.
    let mut held: Option<tokio::sync::OwnedSemaphorePermit> = None;
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame?.into_data() else {
            continue; // trailers are not forwarded
        };
        if data.is_empty() {
            continue;
        }
        let permit = u32::try_from(data.len())
            .ok()
            .and_then(|n| budget.clone().try_acquire_many_owned(n).ok())
            .ok_or(HttpError::HttpRequestBodySize(None))?;
        match held.as_mut() {
            Some(h) => h.merge(permit),
            None => held = Some(permit),
        }
        buf.extend_from_slice(&data);
    }
    let body = buf;
    let sent = client
        .request(parts.method, parts.uri.to_string())
        .headers(parts.headers)
        .body(body)
        .send();
    let res = tokio::time::timeout(first_byte, sent)
        .await
        .map_err(|_| HttpError::ConnectionReadTimeout)?
        .map_err(|e| {
            if e.is_connect() {
                HttpError::ConnectionRefused
            } else {
                internal(&e)
            }
        })?;
    drop(held);
    let res: http::Response<reqwest::Body> = res.into();
    Ok(res.map(|b| {
        b.map_err(|e| HttpError::InternalError(Some(e.to_string())))
            .boxed_unsync()
    }))
}

/// The connection driver a sent request hands back.
type IoFuture = Box<dyn Future<Output = Result<(), HttpError>> + Send>;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use http_body_util::StreamBody;
    use serde_json::json;
    use std::sync::Arc;

    use crate::testing::FakeHost;

    fn budget(bytes: usize) -> Arc<tokio::sync::Semaphore> {
        Arc::new(tokio::sync::Semaphore::new(bytes))
    }

    fn post(addr: SocketAddr, chunks: Vec<Result<Bytes, HttpError>>) -> http::Request<WasiBody> {
        let frames = chunks
            .into_iter()
            .map(|chunk| chunk.map(hyper::body::Frame::data));
        let body = StreamBody::new(futures_util::stream::iter(frames)).boxed_unsync();
        http::Request::post(format!("http://pinned.invalid:{}/x", addr.port()))
            .body(body)
            .unwrap()
    }

    #[tokio::test]
    async fn declared_host_bodies_are_capped() {
        let host = FakeHost::start(Arc::new(|_| (200, json!({"ok": true}))))
            .await
            .unwrap();
        let addr = host.url.strip_prefix("http://").unwrap().parse().unwrap();
        let chunks = [Bytes::from_static(b"[1,2,"), Bytes::from_static(b"3,4]")];
        let cap = 9;
        let over_cap = chunks
            .iter()
            .cloned()
            .chain([Bytes::from_static(b" ")])
            .map(Ok)
            .collect();
        let result = send_pinned(
            post(addr, over_cap),
            None,
            "pinned.invalid",
            addr,
            &budget(cap),
        )
        .await;
        assert!(matches!(result, Err(HttpError::HttpRequestBodySize(None))));
        assert!(host.seen().is_empty());

        let at_cap = chunks.into_iter().map(Ok).collect();
        let response = send_pinned(
            post(addr, at_cap),
            None,
            "pinned.invalid",
            addr,
            &budget(cap),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        let seen = host.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].body, json!([1, 2, 3, 4]));
    }

    #[tokio::test]
    async fn declared_host_body_stream_errors_are_preserved() {
        let host = FakeHost::start(Arc::new(|_| (200, json!({"ok": true}))))
            .await
            .unwrap();
        let addr = host.url.strip_prefix("http://").unwrap().parse().unwrap();
        let chunks = vec![
            Ok(Bytes::from_static(b"123")),
            Err(HttpError::ConnectionReadTimeout),
        ];
        let result =
            send_pinned(post(addr, chunks), None, "pinned.invalid", addr, &budget(3)).await;
        assert!(matches!(result, Err(HttpError::ConnectionReadTimeout)));
        assert!(host.seen().is_empty());
    }

    #[tokio::test]
    async fn concurrent_declared_host_bodies_share_one_budget() {
        let host = FakeHost::start(Arc::new(|_| (200, json!({"ok": true}))))
            .await
            .unwrap();
        let addr: SocketAddr = host.url.strip_prefix("http://").unwrap().parse().unwrap();
        let shared = budget(9);
        // A holds 5 bytes and never finishes its body.
        let first = futures_util::stream::iter([Ok::<_, HttpError>(hyper::body::Frame::data(
            Bytes::from_static(b"12345"),
        ))]);
        let frames = futures_util::StreamExt::chain(first, futures_util::stream::pending());
        let stalled = http::Request::post(format!("http://pinned.invalid:{}/x", addr.port()))
            .body(StreamBody::new(frames).boxed_unsync())
            .unwrap();
        let a = tokio::spawn({
            let shared = shared.clone();
            async move { send_pinned(stalled, None, "pinned.invalid", addr, &shared).await }
        });
        while shared.available_permits() != 4 {
            tokio::task::yield_now().await;
        }
        // B fits its own 9-byte cap, not what A left.
        let five = || vec![Ok(Bytes::from_static(b"[1,2]"))];
        let result = send_pinned(post(addr, five()), None, "pinned.invalid", addr, &shared).await;
        assert!(matches!(result, Err(HttpError::HttpRequestBodySize(None))));
        assert!(host.seen().is_empty());
        assert_eq!(shared.available_permits(), 4);
        // A gone: its bytes return to the budget and B goes through.
        a.abort();
        assert!(a.await.unwrap_err().is_cancelled());
        assert_eq!(shared.available_permits(), 9);
        let response = send_pinned(post(addr, five()), None, "pinned.invalid", addr, &shared)
            .await
            .unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(shared.available_permits(), 9);
        assert_eq!(host.seen()[0].body, json!([1, 2]));
    }
}
