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
//! Not here (no caller yet): declared host lists, the plugin host API, the
//! unix socket and its token. They arrive with the plugin and shell proxy
//! items.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONNECTION, HOST, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::git::{Denial, EgressTarget};

/// Set on a 403 the egress policy (or the private-address guard) caused.
pub const EGRESS_REFUSED_HEADER: &str = "x-octipus-egress-refused";

/// A host's addresses (`EgressResolver`).
pub type Resolve = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>> + Send + Sync,
>;

/// The policy's answer for one target: `Some` refuses (`decide` +
/// `reportEgressDenial`, which the judge owns).
pub type Decide = Arc<dyn Fn(&EgressTarget) -> Option<Denial> + Send + Sync>;

/// What the proxy judges with.
#[derive(Clone)]
pub struct ProxyOptions {
    pub decide: Decide,
    pub resolve: Resolve,
    /// `assertPublicAddress`'s test (`isPrivateIP`).
    pub is_private: fn(IpAddr) -> bool,
}

/// A running proxy; dropping it stops it and every connection through it.
pub struct EgressProxy {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    task: JoinHandle<()>,
    /// Tunnels outlive their hyper connection (the upgrade is detached), so
    /// they watch this: dropping the sender ends every one of them.
    _shutdown: watch::Sender<()>,
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        // The accept loop owns the connection set: aborting it drops them all.
        self.task.abort();
    }
}

type Body = BoxBody<Bytes, hyper::Error>;

/// `startEgressProxy` on loopback, any port.
///
/// # Errors
/// The listener could not be bound.
pub async fn start(options: ProxyOptions) -> io::Result<EgressProxy> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let options = Arc::new(options);
    let (shutdown, closed) = watch::channel(());
    let task = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            let Ok((socket, _)) = listener.accept().await else {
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
    });
    Ok(EgressProxy {
        url,
        task,
        _shutdown: shutdown,
    })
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
fn policy_refusal(
    options: &ProxyOptions,
    host: &str,
    port: u16,
    scheme: &'static str,
) -> Option<String> {
    let target = EgressTarget {
        host: host.to_owned(),
        port: u32::from(port),
        scheme,
    };
    (options.decide)(&target)
        .map(|d| format!("Egress policy denies {}:{port} ({})", d.host, d.rule))
}

/// `vet`: resolve once, refuse private addresses, judge again; the address
/// to connect to or `(status, message)`.
async fn vet(
    options: &ProxyOptions,
    host: &str,
    port: u16,
) -> Result<IpAddr, (StatusCode, String)> {
    let addresses = match (options.resolve)(host.to_owned()).await {
        Ok(a) => a,
        Err(err) => {
            return Err((
                StatusCode::BAD_GATEWAY,
                format!("Could not resolve {host}: {err}"),
            ));
        }
    };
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
    // ponytail: Node judges a second time with the resolved addresses; the
    // native judge decides by name (see `EgressJudge`), so the answer before
    // resolution stands. Judge the addresses when the judge takes them.
    Ok(first)
}

async fn serve(
    req: Request<Incoming>,
    options: Arc<ProxyOptions>,
    closed: watch::Receiver<()>,
) -> Result<Response<Body>, Infallible> {
    if req.method() == Method::CONNECT {
        return Ok(tunnel(req, &options, closed).await);
    }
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
    if let Some(refused) = policy_refusal(&options, &host, port, "http") {
        return Ok(text(
            StatusCode::FORBIDDEN,
            format!("{refused}\n"),
            Some(&refused),
        ));
    }
    let ip = match vet(&options, &host, port).await {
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

/// Forward one plain-HTTP request to the vetted address.
async fn forward(
    req: Request<Incoming>,
    target: &url::Url,
    ip: IpAddr,
    port: u16,
) -> Result<Response<Body>, String> {
    let stream = TcpStream::connect(SocketAddr::new(ip, port))
        .await
        .map_err(|e| e.to_string())?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(%err, "Egress proxy upstream connection ended with an error");
        }
    });
    let (parts, body) = req.into_parts();
    let path = match target.query() {
        Some(q) => format!("{}?{q}", target.path()),
        None => target.path().to_owned(),
    };
    let mut up = Request::builder()
        .method(parts.method)
        .uri(path)
        .body(body)
        .map_err(|e| e.to_string())?;
    *up.headers_mut() = strip_hop_by_hop(&parts.headers);
    // The Host the server sees is the target's, never what the client sent.
    let authority = match target.port() {
        Some(p) => format!("{}:{p}", target.host_str().unwrap_or_default()),
        None => target.host_str().unwrap_or_default().to_owned(),
    };
    let host = HeaderValue::from_str(&authority).map_err(|e| e.to_string())?;
    up.headers_mut().insert(HOST, host);
    let res = sender.send_request(up).await.map_err(|e| e.to_string())?;
    let (mut parts, body) = res.into_parts();
    parts.headers = strip_hop_by_hop(&parts.headers);
    Ok(Response::from_parts(parts, body.boxed()))
}

async fn tunnel(
    req: Request<Incoming>,
    options: &ProxyOptions,
    mut closed: watch::Receiver<()>,
) -> Response<Body> {
    let authority = req
        .uri()
        .authority()
        .map(ToString::to_string)
        .unwrap_or_default();
    let Some((host, port)) = parse_authority(&authority) else {
        return text(StatusCode::BAD_REQUEST, String::new(), None);
    };
    // A tunnel's contents are opaque: it is judged as https.
    if let Some(refused) = policy_refusal(options, &host, port, "https") {
        return text(StatusCode::FORBIDDEN, format!("{refused}\n"), None);
    }
    let ip = match vet(options, &host, port).await {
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
}
