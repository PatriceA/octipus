//! Reverse proxy to the Node backend, HTTP and WebSocket.
//!
//! Bodies stream in both directions (SSE, large uploads); nothing is buffered
//! and only the connect has a deadline. A WebSocket upgrade is relayed as a
//! byte tunnel once Node answered `101`, so frames, pings and close codes pass
//! through untouched; any other answer to an upgrade (e.g. `403`) is returned
//! as is.
//!
//! Headers are forwarded except the hop-by-hop ones (RFC 9110 section 7.6.1
//! and those named in `Connection`). The client address comes from the TCP
//! peer only: incoming `X-Forwarded-For` / `X-Real-IP` are replaced, so Node
//! must list the front's address (e.g. `127.0.0.1`) in
//! `security.trustedProxies` (src/security/client-ip.ts) — otherwise every
//! client shares the front's rate-limit and lockout bucket.
//!
//! Proxy authentication is addressed to the hop, not the origin (RFC 9110
//! section 11.7): the front authenticates no proxy clients, so it consumes
//! `Proxy-Authorization` instead of leaking the credentials to Node, and never
//! relays Node's `Proxy-Authenticate` / `Proxy-Authentication-Info`.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::uri::{Authority, Scheme};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, Version, header};
use axum::response::{IntoResponse, Response};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::io::AsyncWriteExt;

use crate::{ApiError, AppState, error_chain};

/// Deadline for opening a TCP connection to Node. There is deliberately no
/// total deadline: SSE streams and WebSocket tunnels live as long as they live.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Idle pooled connections are dropped before Node's own keep-alive timeout
/// (Node `http.Server` default: 5 s) closes them, so a request is never sent
/// on a connection Node is about to close.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

/// How long `/health` waits for the Node backend before reporting it down.
/// Same budget as Node's own `/api/metrics` probes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Hop-by-hop headers of RFC 9110 section 7.6.1 (`Proxy-Connection` is the
/// legacy spelling of `Connection`).
const HOP_BY_HOP: [HeaderName; 6] = [
    header::CONNECTION,
    HeaderName::from_static("proxy-connection"),
    HeaderName::from_static("keep-alive"),
    header::TE,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");
const X_FORWARDED_HOST: HeaderName = HeaderName::from_static("x-forwarded-host");
const X_FORWARDED_PROTO: HeaderName = HeaderName::from_static("x-forwarded-proto");
const X_REAL_IP: HeaderName = HeaderName::from_static("x-real-ip");

/// Proxy-authentication headers Node must never send to the client.
const PROXY_AUTH_RESPONSE: [HeaderName; 2] = [
    header::PROXY_AUTHENTICATE,
    HeaderName::from_static("proxy-authentication-info"),
];

/// The Node backend and the pooled HTTP/1.1 client that reaches it.
pub(crate) struct Upstream {
    scheme: Scheme,
    authority: Authority,
    client: Client<HttpConnector, Body>,
}

impl Upstream {
    pub(crate) fn new(origin: &Uri) -> Result<Self, ApiError> {
        let parts = origin.clone().into_parts();
        let (Some(scheme), Some(authority)) = (parts.scheme, parts.authority) else {
            return Err(ApiError::UpstreamOrigin(origin.clone()));
        };
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .pool_timer(TokioTimer::new())
            .build(connector);
        Ok(Self {
            scheme,
            authority,
            client,
        })
    }

    /// `incoming`'s path and query (bytes untouched) on the upstream origin.
    fn uri_for(&self, incoming: &Uri) -> Result<Uri, axum::http::Error> {
        let path_and_query = incoming
            .path_and_query()
            .map_or("/", axum::http::uri::PathAndQuery::as_str);
        Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(path_and_query)
            .build()
    }

    /// `GET /api/health/live` on Node; the failure reason otherwise.
    pub(crate) async fn probe_live(&self) -> Result<(), String> {
        let uri = self
            .uri_for(&Uri::from_static("/api/health/live"))
            .map_err(|err| error_chain(&err))?;
        match tokio::time::timeout(PROBE_TIMEOUT, self.client.get(uri)).await {
            Ok(Ok(res)) if res.status().is_success() => Ok(()),
            Ok(Ok(res)) => Err(format!("status {}", res.status())),
            Ok(Err(err)) => Err(error_chain(&err)),
            Err(_) => Err("timed out".to_owned()),
        }
    }
}

/// Deadline of a [`Upstream::call`]: a native route waits on it before it
/// answers, so it must end.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The headers of a request as Node should see them (cookies, bearer token,
/// workspace and CSRF headers included), kept for the calls a native route
/// makes to Node as its caller ([`Upstream::call`]). Put on the request by
/// the hand-over, which knows the TCP peer.
#[derive(Clone)]
pub(crate) struct Caller(HeaderMap);

impl Caller {
    pub(crate) fn of(headers: &HeaderMap, peer: Option<IpAddr>) -> Self {
        let mut headers = headers.clone();
        // The call carries its own body, and reads a plain one.
        for name in [
            header::CONTENT_LENGTH,
            header::CONTENT_TYPE,
            header::ACCEPT_ENCODING,
        ] {
            headers.remove(name);
        }
        let host = headers.get(header::HOST).cloned();
        forwarded_request_headers(&mut headers, host, peer, None);
        Self(headers)
    }
}

impl Upstream {
    /// `method path` on Node as `caller`, with a JSON `body`: Node's status
    /// and JSON reply (`null` when empty or not JSON), or why it failed.
    pub(crate) async fn call(
        &self,
        caller: &Caller,
        method: axum::http::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<(StatusCode, serde_json::Value), String> {
        use http_body_util::BodyExt;
        let path = Uri::try_from(path).map_err(|err| error_chain(&err))?;
        let uri = self.uri_for(&path).map_err(|err| error_chain(&err))?;
        let mut headers = caller.0.clone();
        let body = match body {
            Some(b) => {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let mut req = Request::new(body);
        *req.method_mut() = method;
        *req.uri_mut() = uri;
        *req.headers_mut() = headers;
        let exchange = async {
            let res = self
                .client
                .request(req)
                .await
                .map_err(|err| error_chain(&err))?;
            let status = res.status();
            let bytes = res
                .into_body()
                .collect()
                .await
                .map_err(|err| error_chain(&err))?
                .to_bytes();
            Ok((
                status,
                serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
            ))
        };
        tokio::time::timeout(CALL_TIMEOUT, exchange)
            .await
            .map_err(|_| "timed out".to_owned())?
    }
}

/// Forward `req` to Node and return its answer.
pub(crate) async fn forward(state: Arc<AppState>, mut req: Request) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let upgrade = upgrade_protocol(req.headers());
    // Must be taken before the request is consumed: resolves to the client's
    // raw connection once the 101 below has been written.
    let client_upgrade = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));

    let (mut parts, body) = req.into_parts();
    let upstream = &state.upstream;
    let uri = match upstream.uri_for(&parts.uri) {
        Ok(uri) => uri,
        Err(err) => {
            tracing::warn!(error = %error_chain(&err), uri = %parts.uri, "cannot build upstream URI");
            return bad_gateway(&state, "request");
        }
    };
    let host = parts.headers.get(header::HOST).cloned().or_else(|| {
        // HTTP/2 carries the host as `:authority` only.
        parts
            .uri
            .authority()
            .and_then(|a| HeaderValue::from_str(a.as_str()).ok())
    });
    let mut headers = std::mem::take(&mut parts.headers);
    forwarded_request_headers(&mut headers, host, peer, upgrade);

    let mut out = Request::new(body);
    *out.method_mut() = parts.method;
    *out.uri_mut() = uri;
    *out.version_mut() = Version::HTTP_11;
    *out.headers_mut() = headers;

    let mut res = match upstream.client.request(out).await {
        Ok(res) => res,
        Err(err) => {
            let kind = if err.is_connect() {
                "connect"
            } else {
                "request"
            };
            tracing::warn!(error = %error_chain(&err), "upstream request failed");
            return bad_gateway(&state, kind);
        }
    };

    if res.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(client_upgrade) = client_upgrade
    {
        let upstream_upgrade = hyper::upgrade::on(&mut res);
        tokio::spawn(tunnel(state.clone(), client_upgrade, upstream_upgrade));
        let protocol = res.headers().get(header::UPGRADE).cloned();
        response_headers(res.headers_mut());
        if let Some(protocol) = protocol {
            res.headers_mut().insert(header::UPGRADE, protocol);
            res.headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        }
        return res.map(|_| Body::empty());
    }
    response_headers(res.headers_mut());
    res.map(Body::new)
}

/// Relay bytes between the client and Node until either side closes, then
/// shut down and drop both connections.
///
/// Not `copy_bidirectional`: it only half-closes the other side on EOF and
/// keeps waiting for that side's EOF, so a peer that never closes would pin
/// both sockets forever. Bytes still in flight from the open side when the
/// other one is gone have nowhere to go anyway.
async fn tunnel(
    state: Arc<AppState>,
    client: hyper::upgrade::OnUpgrade,
    upstream: hyper::upgrade::OnUpgrade,
) {
    let (client, upstream) = match tokio::try_join!(client, upstream) {
        Ok(pair) => pair,
        Err(err) => {
            state.metrics.upstream_error("upgrade");
            tracing::warn!(error = %error_chain(&err), "websocket upgrade failed");
            return;
        }
    };
    let (mut client_rx, mut client_tx) = tokio::io::split(TokioIo::new(client));
    let (mut upstream_rx, mut upstream_tx) = tokio::io::split(TokioIo::new(upstream));
    let ended = tokio::select! {
        r = tokio::io::copy(&mut client_rx, &mut upstream_tx) => r,
        r = tokio::io::copy(&mut upstream_rx, &mut client_tx) => r,
    };
    if let Err(err) = ended {
        // A peer vanishing without a close handshake is normal for sockets.
        tracing::debug!(error = %error_chain(&err), "websocket tunnel ended");
    }
    // Best effort FIN before the drop closes the sockets; errors mean the
    // peer is already gone.
    let _ = tokio::join!(client_tx.shutdown(), upstream_tx.shutdown());
}

/// The `Upgrade` value when the request asks for a protocol switch
/// (`Connection: upgrade` plus `Upgrade`).
fn upgrade_protocol(headers: &HeaderMap) -> Option<HeaderValue> {
    connection_tokens(headers)
        .any(|token| token.eq_ignore_ascii_case("upgrade"))
        .then(|| headers.get(header::UPGRADE).cloned())
        .flatten()
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let listed: Vec<HeaderName> = connection_tokens(headers)
        .filter_map(|t| HeaderName::from_bytes(t.as_bytes()).ok())
        .collect();
    for name in listed.iter().chain(&HOP_BY_HOP) {
        headers.remove(name);
    }
}

/// Response headers as the client should see them: hop-by-hop and
/// proxy-authentication headers dropped.
fn response_headers(headers: &mut HeaderMap) {
    strip_hop_by_hop(headers);
    for name in &PROXY_AUTH_RESPONSE {
        headers.remove(name);
    }
}

/// Request headers as Node should see them behind the front.
///
/// - hop-by-hop headers dropped (an upgrade keeps `Connection`/`Upgrade`);
/// - `Proxy-Authorization` dropped: credentials for this hop, not for Node;
/// - `X-Forwarded-For` and `X-Real-IP` replaced by the TCP peer, since only
///   the front knows it and Node trusts the front;
/// - `X-Forwarded-Host` set to the original `Host`;
/// - `http` appended to `X-Forwarded-Proto`: the front speaks plain HTTP.
///   Appending keeps a TLS terminator's `https` first (src/api/session-cookie.ts
///   reads the first value for `Secure` cookies) while federation, which reads
///   the last value (src/core/federation/host-server.ts), sees this hop.
///
/// The original `Host` stays as it is.
fn forwarded_request_headers(
    headers: &mut HeaderMap,
    host: Option<HeaderValue>,
    peer: Option<IpAddr>,
    upgrade: Option<HeaderValue>,
) {
    strip_hop_by_hop(headers);
    headers.remove(header::PROXY_AUTHORIZATION);
    headers.remove(X_FORWARDED_FOR);
    headers.remove(X_REAL_IP);
    if let Some(peer) = peer
        && let Ok(value) = HeaderValue::from_str(&peer.to_string())
    {
        headers.insert(X_FORWARDED_FOR, value.clone());
        headers.insert(X_REAL_IP, value);
    }
    if let Some(host) = host {
        headers.insert(X_FORWARDED_HOST, host.clone());
        headers.entry(header::HOST).or_insert(host);
    }
    let mut proto: Vec<u8> = Vec::new();
    for value in headers.get_all(X_FORWARDED_PROTO) {
        proto.extend_from_slice(value.as_bytes());
        proto.extend_from_slice(b", ");
    }
    proto.extend_from_slice(b"http");
    if let Ok(value) = HeaderValue::from_bytes(&proto) {
        headers.insert(X_FORWARDED_PROTO, value);
    }
    if let Some(protocol) = upgrade {
        headers.insert(header::UPGRADE, protocol);
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
}

/// Node is unreachable or broke off the exchange.
fn bad_gateway(state: &AppState, kind: &str) -> Response {
    state.metrics.upstream_error(kind);
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({ "error": "upstream unavailable" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn values(h: &HeaderMap, name: &str) -> Vec<String> {
        h.get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn strips_standard_and_connection_listed_hop_by_hop_headers() {
        let mut h = map(&[
            ("connection", "keep-alive, X-Secret"),
            ("connection", "x-other"),
            ("keep-alive", "timeout=5"),
            ("proxy-connection", "keep-alive"),
            ("te", "trailers"),
            ("transfer-encoding", "chunked"),
            ("upgrade", "websocket"),
            ("x-secret", "1"),
            ("x-other", "1"),
            ("set-cookie", "a=1"),
            ("set-cookie", "b=2"),
        ]);
        strip_hop_by_hop(&mut h);
        assert_eq!(h.len(), 2, "{h:?}");
        assert_eq!(values(&h, "set-cookie"), ["a=1", "b=2"]);
    }

    #[test]
    fn request_drops_proxy_credentials_but_keeps_origin_ones() {
        let mut h = map(&[
            ("proxy-authorization", "Basic c2VjcmV0"),
            ("authorization", "Bearer origin"),
            ("proxy-authenticate", "kept: not a request header to us"),
        ]);
        forwarded_request_headers(&mut h, None, None, None);
        assert!(h.get("proxy-authorization").is_none());
        assert_eq!(values(&h, "authorization"), ["Bearer origin"]);
        assert_eq!(h.len(), 3, "{h:?}"); // + x-forwarded-proto
    }

    #[test]
    fn note_bridge_caller_preserves_identity_without_proxy_credentials() {
        let headers = map(&[
            ("authorization", "Bearer fixture-session"),
            ("cookie", "session=fixture-cookie"),
            ("x-octipus-workspace", "fixture-space"),
            ("proxy-authorization", "Basic fixture-proxy"),
            ("x-forwarded-for", "6.6.6.6"),
            ("x-real-ip", "6.6.6.6"),
        ]);
        for peer in [None, Some("127.0.0.1".parse().unwrap())] {
            let caller = Caller::of(&headers, peer);
            assert_eq!(
                values(&caller.0, "authorization"),
                ["Bearer fixture-session"]
            );
            assert_eq!(values(&caller.0, "cookie"), ["session=fixture-cookie"]);
            assert_eq!(values(&caller.0, "x-octipus-workspace"), ["fixture-space"]);
            assert!(caller.0.get("proxy-authorization").is_none());
            let expected: Vec<String> = peer.map(|ip| ip.to_string()).into_iter().collect();
            assert_eq!(values(&caller.0, "x-forwarded-for"), expected);
            assert_eq!(values(&caller.0, "x-real-ip"), expected);
        }
        assert_eq!(values(&headers, "x-forwarded-for"), ["6.6.6.6"]);
    }

    #[test]
    fn response_drops_proxy_challenges_but_keeps_origin_ones() {
        let mut h = map(&[
            ("proxy-authenticate", "Basic realm=\"node\""),
            ("proxy-authentication-info", "nextnonce=\"x\""),
            ("www-authenticate", "Bearer"),
            ("authentication-info", "rspauth=1"),
        ]);
        response_headers(&mut h);
        assert!(h.get("proxy-authenticate").is_none());
        assert!(h.get("proxy-authentication-info").is_none());
        assert_eq!(values(&h, "www-authenticate"), ["Bearer"]);
        assert_eq!(values(&h, "authentication-info"), ["rspauth=1"]);
    }

    #[test]
    fn upgrade_needs_connection_token_and_upgrade_header() {
        let ws = map(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
        ]);
        assert_eq!(upgrade_protocol(&ws).unwrap(), "websocket");
        assert!(upgrade_protocol(&map(&[("upgrade", "websocket")])).is_none());
        assert!(upgrade_protocol(&map(&[("connection", "upgrade")])).is_none());
    }

    #[test]
    fn forwarded_headers_replace_spoofed_client_address() {
        let mut h = map(&[
            ("host", "octipus.example:8080"),
            ("x-forwarded-for", "1.2.3.4"),
            ("x-forwarded-for", "5.6.7.8"),
            ("x-real-ip", "1.2.3.4"),
            ("x-forwarded-host", "evil.example"),
            ("x-forwarded-proto", "https"),
            // A client cannot strip the front's headers via `Connection`.
            ("connection", "x-forwarded-for, x-forwarded-proto"),
        ]);
        let host = h.get("host").cloned();
        forwarded_request_headers(&mut h, host, Some("10.0.0.7".parse().unwrap()), None);
        assert_eq!(values(&h, "x-forwarded-for"), ["10.0.0.7"]);
        assert_eq!(values(&h, "x-real-ip"), ["10.0.0.7"]);
        assert_eq!(values(&h, "x-forwarded-host"), ["octipus.example:8080"]);
        assert_eq!(values(&h, "host"), ["octipus.example:8080"]);
        // The client-sent `https` was named in Connection, hence dropped.
        assert_eq!(values(&h, "x-forwarded-proto"), ["http"]);
        assert!(h.get("connection").is_none());
    }

    #[test]
    fn forwarded_proto_is_appended_and_upgrade_restored() {
        let mut h = map(&[
            ("x-forwarded-proto", "https"),
            ("x-forwarded-proto", "http"),
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
        ]);
        let upgrade = upgrade_protocol(&h);
        forwarded_request_headers(&mut h, None, None, upgrade);
        assert_eq!(values(&h, "x-forwarded-proto"), ["https, http, http"]);
        assert!(h.get("x-forwarded-for").is_none());
        assert_eq!(values(&h, "connection"), ["upgrade"]);
        assert_eq!(values(&h, "upgrade"), ["websocket"]);
    }

    #[test]
    fn upstream_uri_keeps_path_and_query_bytes() {
        let up = Upstream::new(&Uri::from_static("http://127.0.0.1:3001")).unwrap();
        let uri = up
            .uri_for(&Uri::from_static("/api/x%2Fy?a=1&b=%20&a=2"))
            .unwrap();
        assert_eq!(uri, "http://127.0.0.1:3001/api/x%2Fy?a=1&b=%20&a=2");
        assert_eq!(
            up.uri_for(&Uri::default()).unwrap(),
            "http://127.0.0.1:3001/"
        );
    }

    #[test]
    fn upstream_requires_an_absolute_origin() {
        assert!(Upstream::new(&Uri::from_static("/relative")).is_err());
    }
}
