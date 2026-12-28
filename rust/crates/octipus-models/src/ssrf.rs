//! The SSRF guard of src/utils/sanitize.ts: `validateExternalUrl`,
//! `isPrivateIP` and `fetchGuarded` (each hop validated, the connection
//! pinned to the vetted address, redirects followed by hand and re-validated,
//! at most five).
//!
//! The operator's egress policy (`precheckEgressUrl` / `enforceEgressForUrl`
//! in `fetchGuarded`) only judges requests made inside a tool call: without an
//! egress subject both return at once. No caller here runs in a tool call (a
//! hook action is not one), so the policy has nothing to do on these paths;
//! it is ported with the tool groups that set a subject.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::redirect::Policy;
use url::Host;

/// `isPrivateIP` for IPv4.
fn private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0
        || a == 127
        || a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224
}

/// `isPrivateIPv6`.
fn private_v6(ip: Ipv6Addr) -> bool {
    let g = ip.segments();
    let [a, b] = [g[0], g[1]];
    let zero = |n: usize| g[..n].iter().all(|x| *x == 0);
    if zero(6) || (zero(5) && g[5] == 0xffff) || (zero(4) && g[4] == 0xffff && g[5] == 0) {
        return true;
    }
    match a {
        0x64 if b == 0xff9b => true,
        0x100 => b == 0 && g[2] == 0 && g[3] == 0,
        0x2001 => b == 0 || b == 0xdb8 || (b & 0xfff0) == 0x10,
        0x2002 => {
            let [h1, l1] = b.to_be_bytes();
            let [h2, l2] = g[2].to_be_bytes();
            private_v4(Ipv4Addr::new(h1, l1, h2, l2))
        }
        _ => {
            (a & 0xfe00) == 0xfc00
                || (a & 0xffc0) == 0xfe80
                || (a & 0xffc0) == 0xfec0
                || (a & 0xff00) == 0xff00
        }
    }
}

/// `isPrivateIP`: private, loopback, link-local (incl. cloud metadata),
/// CGNAT, documentation, multicast and the IPv6 forms that embed them.
#[must_use]
pub fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => private_v4(v4),
        IpAddr::V6(v6) => private_v6(v6),
    }
}

/// `looksLikeNonStandardIpLiteral` for a DNS-name host.
#[must_use]
pub fn non_standard_ip_literal(host: &str) -> bool {
    let all = |f: fn(char) -> bool| !host.is_empty() && host.chars().all(f);
    if all(|c| c.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = host.strip_prefix("0x").or_else(|| host.strip_prefix("0X"))
        && !hex.is_empty()
        && hex.chars().all(|c| c.is_ascii_hexdigit())
    {
        return true;
    }
    if host.contains('.')
        && all(|c| c.is_ascii_hexdigit() || c == '.' || c == 'x' || c == 'X')
        && host.chars().any(|c| c.is_ascii_alphabetic())
    {
        return true;
    }
    let octets: Vec<&str> = host.split('.').collect();
    octets.len() == 4
        && octets
            .iter()
            .all(|o| !o.is_empty() && o.chars().all(|c| c.is_ascii_digit()))
        && octets.iter().any(|o| {
            o.parse::<u32>().map_or(true, |n| n > 255) || (o.len() > 1 && o.starts_with('0'))
        })
}

/// An IPv6 address as the WHATWG URL parser writes a host (what Node's
/// `URL.hostname` holds): hex groups, the first longest run of two or more
/// zero groups compressed. Rust's `Display` writes mapped IPv4 dotted.
fn whatwg_ipv6(ip: Ipv6Addr) -> String {
    let g = ip.segments();
    let (mut best, mut best_len, mut i) = (8, 1, 0);
    while i < 8 {
        let start = i;
        while i < 8 && g[i] == 0 {
            i += 1;
        }
        if i - start > best_len {
            (best, best_len) = (start, i - start);
        }
        i += 1;
    }
    let hex = |r: &[u16]| {
        r.iter()
            .map(|x| format!("{x:x}"))
            .collect::<Vec<_>>()
            .join(":")
    };
    if best == 8 {
        hex(&g)
    } else {
        format!("{}::{}", hex(&g[..best]), hex(&g[best + best_len..]))
    }
}

/// System DNS: every address of `host`, IPv4 first (Node asks `resolve4`,
/// then `resolve6`).
///
/// # Errors
/// The lookup error.
// ponytail: getaddrinfo also reads /etc/hosts, Node's dns.resolve* does not;
// a name only /etc/hosts knows resolves here and fails in Node. Exact with a
// DNS-only resolver (hickory) if that ever matters.
pub async fn system_resolve(host: String) -> io::Result<Vec<IpAddr>> {
    let mut ips: Vec<IpAddr> = Vec::new();
    for a in tokio::net::lookup_host((host.as_str(), 0)).await? {
        if !ips.contains(&a.ip()) {
            ips.push(a.ip());
        }
    }
    ips.sort_by_key(IpAddr::is_ipv6);
    Ok(ips)
}

/// `validateExternalUrl`: the vetted addresses to pin to (empty for an IP
/// literal, which carries its address), or Node's refusal reason.
///
/// # Errors
/// The reason the URL is refused, as Node words it.
pub async fn validate_external_url<R, F>(url: &str, resolve: &R) -> Result<Vec<IpAddr>, String>
where
    R: Fn(String) -> F,
    F: Future<Output = io::Result<Vec<IpAddr>>>,
{
    validate_external_url_with(url, resolve, is_private_ip).await
}

/// [`validate_external_url`] with the private-address test given: a parity
/// test serves its fixture pages from loopback, which it counts as public.
///
/// # Errors
/// The reason the URL is refused, as Node words it.
pub async fn validate_external_url_with<R, F>(
    url: &str,
    resolve: &R,
    is_private_ip: fn(IpAddr) -> bool,
) -> Result<Vec<IpAddr>, String>
where
    R: Fn(String) -> F,
    F: Future<Output = io::Result<Vec<IpAddr>>>,
{
    let parsed = Url::parse(url).map_err(|_| "Invalid URL".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("Disallowed scheme: {}:", parsed.scheme()));
    }
    let ip = match parsed.host() {
        Some(Host::Ipv4(v4)) => IpAddr::V4(v4),
        Some(Host::Ipv6(v6)) => IpAddr::V6(v6),
        Some(Host::Domain(d)) => {
            let host = d.to_lowercase();
            if host == "localhost" || host.ends_with(".localhost") {
                return Err("Localhost URLs are not allowed".into());
            }
            if non_standard_ip_literal(&host) {
                return Err(format!("Ambiguous IP literal not allowed: {host}"));
            }
            let addresses = resolve(host.clone()).await.unwrap_or_default();
            if addresses.is_empty() {
                return Err(format!("Could not resolve hostname: {host}"));
            }
            if let Some(bad) = addresses.iter().find(|a| is_private_ip(**a)) {
                return Err(format!("IP {bad} is in a private/reserved range"));
            }
            return Ok(addresses);
        }
        // An http(s) URL always has a host.
        None => return Err("Invalid URL".into()),
    };
    if is_private_ip(ip) {
        let shown = match ip {
            IpAddr::V6(v6) => whatwg_ipv6(v6),
            IpAddr::V4(_) => ip.to_string(),
        };
        return Err(format!("IP {shown} is in a private/reserved range"));
    }
    Ok(Vec::new())
}

/// The request of one guarded fetch (`RequestInit` as callers here use it).
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    /// In order; a repeated name (any case) is joined with `, ` like
    /// `Headers.append`.
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// A response read whole (`status` + `text()`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

impl Response {
    #[must_use]
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// `Response.text()`: UTF-8 with replacement, a leading BOM dropped.
#[must_use]
pub fn body_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()
}

/// The most of a page, feed or data source that is read into memory.
pub const BODY_MAX: usize = 25 << 20;

/// The whole body as text, which may be endless: refused past [`BODY_MAX`].
///
/// # Errors
/// It is larger, or the network failed.
pub async fn read_text(res: reqwest::Response) -> Result<String, String> {
    read_body(res, |e| e.to_string()).await
}

async fn read_body(
    mut res: reqwest::Response,
    failed: impl Fn(reqwest::Error) -> String,
) -> Result<String, String> {
    let mut all = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(&failed)? {
        if all.len() + chunk.len() > BODY_MAX {
            return Err(format!("The answer is larger than {} MB", BODY_MAX >> 20));
        }
        all.extend_from_slice(&chunk);
    }
    Ok(body_text(&all))
}

fn header_map(headers: &[(String, String)]) -> Result<HeaderMap, String> {
    let mut joined: Vec<(String, String)> = Vec::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        match joined.iter_mut().find(|(n, _)| *n == lower) {
            Some((_, v)) => {
                v.push_str(", ");
                v.push_str(value.trim());
            }
            None => joined.push((lower, value.trim().to_owned())),
        }
    }
    let mut map = HeaderMap::new();
    for (name, value) in joined {
        let n = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("Headers.append: \"{name}\" is an invalid header name."))?;
        let v = HeaderValue::from_str(&value)
            .map_err(|_| format!("Headers.append: \"{value}\" is an invalid header value."))?;
        map.insert(n, v);
    }
    Ok(map)
}

/// The `io::Error` under a reqwest error, if any.
fn io_kind(err: &reqwest::Error) -> Option<io::ErrorKind> {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<io::Error>() {
            return Some(io.kind());
        }
        source = e.source();
    }
    None
}

/// The message Node throws for a failed hop: undici's `fetch` (no `pin`)
/// says "fetch failed" for every network error; `node:http` names it.
/// The URL is stripped from reqwest's text: its query may carry a
/// signature or key, and callers log this message.
fn network_error(url: &Url, pin: Option<IpAddr>, e: reqwest::Error) -> String {
    match (pin, io_kind(&e)) {
        (None, _) => "fetch failed".into(),
        (Some(ip), Some(io::ErrorKind::ConnectionRefused)) => format!(
            "connect ECONNREFUSED {ip}:{}",
            url.port_or_known_default().unwrap_or_default()
        ),
        // ponytail: other node:http errors (TLS, resets) keep reqwest's text.
        (Some(_), _) => e.without_url().to_string(),
    }
}

/// One hop. `pin` is the vetted address (a DNS-name host): the `node:http`
/// path of `fetchPinned`. Without one (an IP literal) it is undici's
/// `fetch`. The body is left unread: a followed redirect drops it.
async fn hop(url: &Url, pin: Option<IpAddr>, req: &Request) -> Result<reqwest::Response, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(Policy::none())
        .no_proxy();
    let mut headers = req.headers.clone();
    let method = if let Some(ip) = pin {
        if let Some(host) = url.host_str() {
            // The port of the override is ignored: the URL's is used.
            builder = builder.resolve(host, SocketAddr::new(ip, 0));
        }
        headers.retain(|(n, _)| !n.eq_ignore_ascii_case("accept-encoding"));
        headers.push(("accept-encoding".into(), "identity".into()));
        req.method.to_ascii_uppercase()
    } else {
        let m = req.method.to_ascii_uppercase();
        // undici normalises only these; any other method is sent as given.
        let m = if ["DELETE", "GET", "HEAD", "OPTIONS", "POST", "PUT"].contains(&m.as_str()) {
            m
        } else {
            req.method.clone()
        };
        if req.body.is_some() && (m == "GET" || m == "HEAD") {
            return Err("Request with GET/HEAD method cannot have body.".into());
        }
        m
    };
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("'{}' is not a valid HTTP method.", req.method))?;
    let headers = header_map(&headers)?;
    let client = builder.build().map_err(|e| e.to_string())?;
    let mut rb = client.request(method, url.clone()).headers(headers);
    if let Some(body) = &req.body {
        rb = rb.body(body.clone());
    }
    rb.send().await.map_err(|e| network_error(url, pin, e))
}

/// `fetchGuarded(url, init)` with `redirect` left at its default: each hop
/// validated and pinned, a redirect followed only after its target passes
/// the guard, at most `max_redirects` times (Node: 5). The method and body
/// stay the same on every hop, as in Node. A followed hop's body is never
/// read (Node cancels it), so an endless redirect body cannot stall it.
///
/// # Errors
/// The message of what Node throws: `URL blocked (SSRF guard): <reason>`,
/// `Invalid URL` for an unusable `Location`, or the network error.
pub async fn fetch_guarded<R, F>(
    url: &str,
    req: &Request,
    max_redirects: u32,
    resolve: &R,
) -> Result<Response, String>
where
    R: Fn(String) -> F,
    F: Future<Output = io::Result<Vec<IpAddr>>>,
{
    let (res, parsed, pin) =
        guarded_hops(url, req, max_redirects, resolve, is_private_ip, &|_, _| {
            Ok(())
        })
        .await?;
    let status = res.status().as_u16();
    let body = read_body(res, |e| network_error(&parsed, pin, e)).await?;
    Ok(Response { status, body })
}

/// [`fetch_guarded`] with the final response left unread, for a caller that
/// streams the body (`res.body.getReader()` in Node).
///
/// # Errors
/// As [`fetch_guarded`], before the body is read.
pub async fn fetch_guarded_response<R, F>(
    url: &str,
    req: &Request,
    max_redirects: u32,
    resolve: &R,
) -> Result<reqwest::Response, String>
where
    R: Fn(String) -> F,
    F: Future<Output = io::Result<Vec<IpAddr>>>,
{
    fetch_guarded_response_with(url, req, max_redirects, resolve, is_private_ip, &|_, _| {
        Ok(())
    })
    .await
}

/// [`fetch_guarded_response`] with the private-address test given (see
/// [`validate_external_url_with`]) and `check` run twice on every hop, as
/// `fetchGuarded` runs the egress policy on each redirect hop: with `None`
/// before the name is resolved (`precheckEgressUrl`), then with the vetted
/// addresses the hop is pinned to (`enforceEgressForUrl`). An `Err` ends the
/// fetch with that message.
///
/// # Errors
/// As [`fetch_guarded`], before the body is read.
pub async fn fetch_guarded_response_with<R, F>(
    url: &str,
    req: &Request,
    max_redirects: u32,
    resolve: &R,
    is_private_ip: fn(IpAddr) -> bool,
    check: &HopCheck<'_>,
) -> Result<reqwest::Response, String>
where
    R: Fn(String) -> F,
    F: Future<Output = io::Result<Vec<IpAddr>>>,
{
    Ok(
        guarded_hops(url, req, max_redirects, resolve, is_private_ip, check)
            .await?
            .0,
    )
}

/// A caller's judgement of one hop (the egress policy): called with `None`
/// before the name is looked up (`precheckEgressName`, so a name the policy
/// refuses is never resolved), then with the addresses the hop will connect
/// to. Judging the same addresses the connection is pinned to leaves no
/// second lookup a rebinding name could answer differently.
pub type HopCheck<'a> = dyn Fn(&str, Option<&[IpAddr]>) -> Result<(), String> + Sync + 'a;

/// The hops of [`fetch_guarded`]: the final response, its URL and pin.
async fn guarded_hops<R, F>(
    url: &str,
    req: &Request,
    max_redirects: u32,
    resolve: &R,
    is_private_ip: fn(IpAddr) -> bool,
    check: &HopCheck<'_>,
) -> Result<(reqwest::Response, Url, Option<IpAddr>), String>
where
    R: Fn(String) -> F,
    F: Future<Output = io::Result<Vec<IpAddr>>>,
{
    let mut url = url.to_owned();
    let mut left = max_redirects;
    loop {
        check(&url, None)?;
        // One lookup per hop, shared by the egress check, the SSRF guard and the pin.
        let resolved = match Url::parse(&url).ok().as_ref().and_then(Url::host) {
            Some(Host::Domain(d)) => Some(resolve(d.to_lowercase()).await.unwrap_or_default()),
            Some(Host::Ipv4(v4)) => Some(vec![IpAddr::V4(v4)]),
            Some(Host::Ipv6(v6)) => Some(vec![IpAddr::V6(v6)]),
            None => None,
        };
        if let Some(addresses) = &resolved {
            check(&url, Some(addresses))?;
        }
        let cached = resolved.unwrap_or_default();
        let addresses = validate_external_url_with(
            &url,
            &|_| std::future::ready(Ok(cached.clone())),
            is_private_ip,
        )
        .await
        .map_err(|reason| format!("URL blocked (SSRF guard): {reason}"))?;
        let parsed = Url::parse(&url).map_err(|_| "Invalid URL".to_owned())?;
        let pin = addresses.first().copied();
        let res = hop(&parsed, pin, req).await?;
        let status = res.status().as_u16();
        let location = res
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            // An empty `Location` is falsy in Node: the 3xx is the answer.
            .filter(|l| !l.is_empty() && (300..400).contains(&status) && left > 0);
        if let Some(loc) = location {
            url = parsed
                .join(loc)
                .map_err(|_| "Invalid URL".to_owned())?
                .to_string();
            left -= 1;
            continue; // `res` dropped unread: the connection is closed.
        }
        return Ok((res, parsed, pin));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn private_ranges_match_node() {
        for p in [
            "0.1.2.3",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.0.1",
            "192.0.0.8",
            "192.0.2.1",
            "198.18.0.1",
            "198.19.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:8.8.8.8",
            "::ffff:0:8.8.8.8",
            "64:ff9b::8.8.8.8",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2001:10::1",
            "2002:7f00:1::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(is_private_ip(ip(p)), "{p}");
        }
        for p in [
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "198.51.101.1",
            "11.222.33.1",
            "2606:4700::1",
            "2002:808:808::",
            "2001:20::1",
        ] {
            assert!(!is_private_ip(ip(p)), "{p}");
        }
    }

    #[test]
    fn non_standard_literals_match_node() {
        for h in [
            "2130706433",
            "0x7f000001",
            "0x7f.0.0.1",
            "0177.0.0.1",
            "1.2.3.256",
            "dead.beef",
        ] {
            assert!(non_standard_ip_literal(h), "{h}");
        }
        for h in ["example.com", "1.2.3", "fa.example"] {
            assert!(!non_standard_ip_literal(h), "{h}");
        }
    }

    #[test]
    fn private_ipv4_range_boundaries() {
        // Both ends of each CIDR and their public neighbours. These are
        // local parser checks: no network or external DNS is involved.
        for (before, first, last, after) in [
            (
                "172.15.255.255",
                "172.16.0.0",
                "172.31.255.255",
                "172.32.0.0",
            ),
            (
                "100.63.255.255",
                "100.64.0.0",
                "100.127.255.255",
                "100.128.0.0",
            ),
            (
                "169.253.255.255",
                "169.254.0.0",
                "169.254.255.255",
                "169.255.0.0",
            ),
            (
                "198.17.255.255",
                "198.18.0.0",
                "198.19.255.255",
                "198.20.0.0",
            ),
        ] {
            assert!(!is_private_ip(ip(before)), "{before}");
            assert!(is_private_ip(ip(first)), "{first}");
            assert!(is_private_ip(ip(last)), "{last}");
            assert!(!is_private_ip(ip(after)), "{after}");
        }
    }

    #[tokio::test]
    async fn resolver_failures_and_mixed_ipv6_answers_fail_closed() {
        let failed = |_: String| async { Err(io::Error::other("fixture resolver failure")) };
        assert_eq!(
            validate_external_url("https://failed.invalid/", &failed).await,
            Err("Could not resolve hostname: failed.invalid".into())
        );
        for answers in [
            vec![ip("8.8.8.8"), ip("::1")],
            vec![ip("::1"), ip("8.8.8.8")],
        ] {
            let mixed = |_: String| {
                let answers = answers.clone();
                async move { Ok(answers) }
            };
            assert_eq!(
                validate_external_url("https://mixed.invalid/", &mixed).await,
                Err("IP ::1 is in a private/reserved range".into())
            );
        }
    }

    /// `fetchGuarded` judges the egress policy on every hop: a redirect to a
    /// refused host ends the fetch before that host is resolved or reached.
    #[tokio::test]
    async fn hop_check_refuses_a_redirect_target() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let served = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                served.fetch_add(1, Ordering::SeqCst);
                let res = if String::from_utf8_lossy(&buf[..n]).starts_with("GET /start ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://denied.test:{port}/schema.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".into()
                };
                let _ = sock.write_all(res.as_bytes()).await;
            }
        });
        let loopback = |_: String| async { Ok(vec![ip("127.0.0.1")]) };
        let get = Request {
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
        };
        let start = format!("http://allowed.test:{port}/start");
        let deny = |hop: &str, _: Option<&[IpAddr]>| {
            if Url::parse(hop)
                .ok()
                .and_then(|u| u.host_str().map(str::to_owned))
                .as_deref()
                == Some("denied.test")
            {
                Err("denied by policy".to_owned())
            } else {
                Ok(())
            }
        };

        let refused =
            fetch_guarded_response_with(&start, &get, 5, &loopback, |_| false, &deny).await;
        assert_eq!(refused.err().as_deref(), Some("denied by policy"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "denied hop was requested");

        // Control: without the refusal the same redirect is followed.
        let res =
            fetch_guarded_response_with(&start, &get, 5, &loopback, |_| false, &|_, _| Ok(()))
                .await
                .unwrap();
        assert_eq!(res.status().as_u16(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    /// A failed pinned hop reports reqwest's error without the URL: a signed
    /// image URL's query must not reach the "Image download refused" log.
    #[tokio::test]
    async fn pinned_network_error_omits_the_signed_url() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Accept and hang up without a response: not ECONNREFUSED, so the
        // error is reqwest's own text.
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        let loopback = |_: String| async { Ok(vec![ip("127.0.0.1")]) };
        let get = Request {
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
        };
        let url = format!("http://image.test:{port}/image.png?signature=REDACTION_PROBE");
        let err = fetch_guarded_response_with(&url, &get, 5, &loopback, |_| false, &|_, _| Ok(()))
            .await
            .expect_err("hang-up must fail");
        assert!(!err.contains("REDACTION_PROBE"), "signature leaked: {err}");
        assert!(!err.contains("image.test"), "URL leaked: {err}");
    }

    /// A rebinding name answers each lookup differently: the hop is judged,
    /// guarded and pinned on one answer, never on a second.
    #[tokio::test]
    async fn one_lookup_per_hop_feeds_check_guard_and_pin() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            }
        });
        let lookups = AtomicUsize::new(0);
        // First answer the approved loopback, then an address the policy refuses.
        let rebinding = |_: String| {
            let first = lookups.fetch_add(1, Ordering::SeqCst) == 0;
            async move { Ok(vec![ip(if first { "127.0.0.1" } else { "192.0.2.1" })]) }
        };
        let only_loopback = |_: &str, addresses: Option<&[IpAddr]>| {
            // `None` is the name-only precheck before the lookup.
            if addresses.is_none() || addresses == Some(&[ip("127.0.0.1")][..]) {
                Ok(())
            } else {
                Err(format!("refused {addresses:?}"))
            }
        };
        let get = Request {
            method: "GET".into(),
            headers: Vec::new(),
            body: None,
        };
        let url = format!("http://rebind.test:{port}/");
        let res = fetch_guarded_response_with(&url, &get, 5, &rebinding, |_| false, &only_loopback)
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 200);
        assert_eq!(lookups.load(Ordering::SeqCst), 1, "one lookup per hop");
    }

    async fn none(_: String) -> io::Result<Vec<IpAddr>> {
        Ok(Vec::new())
    }

    #[tokio::test]
    async fn refusals_use_node_reasons() {
        let r = |u: &'static str| async move { validate_external_url(u, &none).await };
        assert_eq!(r("not a url").await, Err("Invalid URL".into()));
        assert_eq!(
            r("ftp://x.example/").await,
            Err("Disallowed scheme: ftp:".into())
        );
        assert_eq!(
            r("http://LocalHost:80/").await,
            Err("Localhost URLs are not allowed".into())
        );
        assert_eq!(
            r("http://a.localhost/").await,
            Err("Localhost URLs are not allowed".into())
        );
        // WHATWG parsing turns numeric hosts into the address they mean.
        assert_eq!(
            r("http://2130706433/").await,
            Err("IP 127.0.0.1 is in a private/reserved range".into())
        );
        assert_eq!(
            r("http://[::ffff:169.254.169.254]/").await,
            Err("IP ::ffff:a9fe:a9fe is in a private/reserved range".into())
        );
        assert_eq!(
            r("http://169.254.169.254/latest/meta-data").await,
            Err("IP 169.254.169.254 is in a private/reserved range".into())
        );
        assert_eq!(
            r("http://nowhere.invalid/").await,
            Err("Could not resolve hostname: nowhere.invalid".into())
        );
        assert_eq!(r("https://8.8.8.8/").await, Ok(Vec::new()));
        let rebind = |_: String| async { Ok(vec![ip("93.184.216.34"), ip("10.0.0.5")]) };
        assert_eq!(
            validate_external_url("http://x.example/", &rebind).await,
            Err("IP 10.0.0.5 is in a private/reserved range".into())
        );
    }

    #[test]
    fn headers_join_like_fetch() {
        let m = header_map(&[
            ("Content-Type".into(), "application/json".into()),
            ("content-type".into(), " text/plain ".into()),
            ("X-A".into(), "1".into()),
        ])
        .unwrap();
        assert_eq!(m["content-type"], "application/json, text/plain");
        assert_eq!(m["x-a"], "1");
        assert!(header_map(&[("bad name".into(), "v".into())]).is_err());
    }

    #[test]
    fn ipv6_hosts_print_like_whatwg() {
        for (a, want) in [
            ("::ffff:169.254.169.254", "::ffff:a9fe:a9fe"),
            ("::", "::"),
            ("::1", "::1"),
            ("fe80::1", "fe80::1"),
            ("1:0:0:2:0:0:0:3", "1:0:0:2::3"),
            ("1:0:2:0:3:0:4:0", "1:0:2:0:3:0:4:0"),
            ("1:0:0:2:0:0:3:4", "1::2:0:0:3:4"),
        ] {
            let IpAddr::V6(v6) = ip(a) else {
                unreachable!()
            };
            assert_eq!(whatwg_ipv6(v6), want, "{a}");
        }
    }

    #[test]
    fn text_drops_bom() {
        assert_eq!(body_text(b"\xef\xbb\xbfhi"), "hi");
        assert_eq!(body_text(b"a\xffb"), "a\u{fffd}b");
    }
}
