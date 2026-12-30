//! `clientIp` / `recordedClientIp` (src/security/client-ip.ts): the TCP peer,
//! unless it is a trusted proxy, in which case the right-most untrusted
//! `X-Forwarded-For` hop (or `X-Real-IP`).

use std::net::IpAddr;

use axum::http::HeaderMap;
use ipnet::IpNet;

/// `security.trustedProxies` could not be parsed (Node throws the same text).
#[derive(Debug, thiserror::Error)]
#[error("security.trustedProxies: \"{0}\" {1}")]
pub(crate) struct BadProxyEntry(String, &'static str);

/// `normalizeAddress`: trimmed, IPv4-mapped IPv6 as dotted IPv4.
fn normalize(address: &str) -> String {
    let t = crate::pipeline::js_trim(address);
    match t.parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => v6
            .to_ipv4_mapped()
            .map_or_else(|| t.to_owned(), |v4| v4.to_string()),
        _ => t.to_owned(),
    }
}

/// `net.isIP` address: an IPv6 zone (`fe80::1%eth0`) is accepted and, as
/// libuv's `inet_pton` does for `BlockList`, dropped.
fn ip(address: &str) -> Option<IpAddr> {
    address.parse().ok().or_else(|| {
        let (bare, zone) = address.split_once('%')?;
        let zone_ok = !zone.is_empty()
            && zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b));
        zone_ok.then(|| bare.parse::<std::net::Ipv6Addr>().ok().map(IpAddr::V6))?
    })
}

/// `parseTrustedProxies`.
pub(crate) fn parse_trusted(entries: &[String]) -> Result<Vec<IpNet>, BadProxyEntry> {
    entries
        .iter()
        .map(|raw| {
            let entry = crate::pipeline::js_trim(raw);
            let (written, prefix) = entry
                .split_once('/')
                .map_or((entry, None), |(a, p)| (a, Some(p)));
            let address = normalize(written);
            let mapped = address != crate::pipeline::js_trim(written);
            let ip = ip(&address)
                .ok_or_else(|| BadProxyEntry(raw.clone(), "is not an IP address or CIDR range"))?;
            let Some(prefix) = prefix else {
                return Ok(IpNet::from(ip));
            };
            let bad = || BadProxyEntry(raw.clone(), "has an invalid prefix length");
            // JS Number(): surrounding whitespace allowed, integers only.
            let written_len: i64 = crate::pipeline::js_trim(prefix)
                .parse()
                .map_err(|_| bad())?;
            let len = if mapped {
                written_len - 96
            } else {
                written_len
            };
            let len = u8::try_from(len).map_err(|_| bad())?;
            IpNet::new(ip, len).map(|n| n.trunc()).map_err(|_| bad())
        })
        .collect()
}

fn trusted(list: &[IpNet], address: &str) -> bool {
    ip(address).is_some_and(|ip| list.iter().any(|n| n.contains(&ip)))
}

/// Header value as the Fetch API reads it: repeated headers joined by `, `.
pub(crate) fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let first = values.next()?;
    Some(values.fold(first, |acc, v| format!("{acc}, {v}")))
}

/// `clientIp`; `None` only without a socket address (Node: `"unknown"`).
pub(crate) fn client_ip(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    list: &[IpNet],
) -> Option<String> {
    let peer = normalize(&peer?.to_string());
    // A webhook the hosted relay forwarded names its original sender.
    if let Some(sender) = crate::hosted_relay::replayed_sender(headers) {
        return Some(normalize(&sender));
    }
    if !trusted(list, &peer) {
        return Some(peer);
    }
    if let Some(forwarded) = header(headers, "x-forwarded-for").filter(|v| !v.is_empty()) {
        let hops: Vec<String> = forwarded
            .split(',')
            .map(normalize)
            .filter(|h| !h.is_empty())
            .collect();
        for hop in hops.iter().rev() {
            if ip(hop).is_none() {
                tracing::warn!(%peer, %forwarded, "Trusted proxy sent a malformed X-Forwarded-For; using the proxy address");
                return Some(peer);
            }
            if !trusted(list, hop) {
                return Some(hop.clone());
            }
        }
        return Some(hops.first().cloned().unwrap_or(peer));
    }
    if let Some(real) = header(headers, "x-real-ip").filter(|v| !v.is_empty()) {
        let address = normalize(&real);
        if ip(&address).is_some() {
            return Some(address);
        }
        tracing::warn!(%peer, %real, "Trusted proxy sent a malformed X-Real-IP; using the proxy address");
    }
    Some(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, v.parse().unwrap());
        }
        h
    }

    fn list(entries: &[&str]) -> Vec<IpNet> {
        parse_trusted(&entries.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn ipv6_zones_are_accepted_and_dropped_like_node() {
        let l = list(&["fe80::1%eth0", "fe80::%a.b-c:1/64"]);
        assert!(trusted(&l, "fe80::1") && trusted(&l, "fe80::9%x"));
        for bad in ["fe80::1%", "fe80::1%e_0", "10.0.0.1%eth0"] {
            assert!(parse_trusted(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }

    #[test]
    fn untrusted_peer_ignores_forwarding_headers() {
        let h = headers(&[("x-forwarded-for", "1.2.3.4"), ("x-real-ip", "5.6.7.8")]);
        assert_eq!(
            client_ip(&h, "10.0.0.9".parse().ok(), &[]).as_deref(),
            Some("10.0.0.9")
        );
        assert_eq!(
            client_ip(&h, "::ffff:10.0.0.9".parse().ok(), &[]).as_deref(),
            Some("10.0.0.9")
        );
        assert_eq!(client_ip(&h, None, &[]), None);
    }

    #[test]
    fn trusted_peer_takes_rightmost_untrusted_hop() {
        let l = list(&["127.0.0.1", "10.0.0.0/8"]);
        let h = headers(&[("x-forwarded-for", "9.9.9.9, 1.2.3.4, 10.1.1.1")]);
        assert_eq!(
            client_ip(&h, "127.0.0.1".parse().ok(), &l).as_deref(),
            Some("1.2.3.4")
        );
        let all_trusted = headers(&[("x-forwarded-for", "10.0.0.2, 10.0.0.3")]);
        assert_eq!(
            client_ip(&all_trusted, "127.0.0.1".parse().ok(), &l).as_deref(),
            Some("10.0.0.2")
        );
        let malformed = headers(&[("x-forwarded-for", "1.2.3.4, nope")]);
        assert_eq!(
            client_ip(&malformed, "127.0.0.1".parse().ok(), &l).as_deref(),
            Some("127.0.0.1")
        );
        let real = headers(&[("x-real-ip", " 8.8.8.8 ")]);
        assert_eq!(
            client_ip(&real, "127.0.0.1".parse().ok(), &l).as_deref(),
            Some("8.8.8.8")
        );
    }

    #[test]
    fn trusted_proxy_entries_parse_like_node() {
        assert!(
            list(&["::ffff:10.0.0.0/104"])
                .iter()
                .any(|n| n.contains(&"10.2.3.4".parse::<IpAddr>().unwrap()))
        );
        for bad in ["nope", "10.0.0.0/33", "10.0.0.0/x", "::1/129"] {
            assert!(parse_trusted(&[bad.to_owned()]).is_err(), "{bad}");
        }
    }
}
