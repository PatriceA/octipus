//! The setup code for the first account (plan E5, decided 2026-12-29).
//!
//! The first local account of an install becomes its administrator. From
//! this machine it is created as before. From anywhere else, so that whoever
//! reaches a fresh, network-exposed install first cannot claim it, it needs a
//! one-time code that the server writes to its log at start. The code lives
//! in this process only and means nothing once an account exists.

use std::net::{IpAddr, SocketAddr};
use std::sync::OnceLock;

use axum::extract::ConnectInfo;
use axum::http::HeaderMap;

/// Letters and digits that are hard to misread (no 0/O, 1/I/L).
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const LENGTH: usize = 10;

/// This process's code, as shown: two groups of five, `ABCDE-FGHJK`.
pub fn code() -> &'static str {
    static CODE: OnceLock<String> = OnceLock::new();
    CODE.get_or_init(|| {
        // A v4 UUID's first ten bytes: 74 random bits from the OS generator
        // (byte 6 holds the version); the code keeps about 49 of them.
        let id = uuid::Uuid::new_v4();
        let raw: String = id.as_bytes()[..LENGTH]
            .iter()
            .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
            .collect();
        format!("{}-{}", &raw[..5], &raw[5..])
    })
}

/// Whether `given` is this process's code; case, spaces and dashes aside.
pub(crate) fn matches(given: Option<&str>) -> bool {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_uppercase())
            .collect()
    };
    given.is_some_and(|g| octipus_security::crypto::secure_compare(&norm(g), &norm(code())))
}

/// A request from this machine: its TCP peer is loopback, it carries no
/// forwarding header, and it names a loopback host in `Host` and in any
/// `Origin`. A reverse proxy on this host forwards from loopback, so a
/// forwarded request counts as remote whether or not the proxy is trusted;
/// one that adds no header still names the public host in `Host`. A page
/// that rebinds its own name to 127.0.0.1 sends that name in `Host` and
/// `Origin`. Without a peer (no socket) it is not local.
pub(crate) fn local_request(peer: Option<&ConnectInfo<SocketAddr>>, headers: &HeaderMap) -> bool {
    let forwarded = [
        "forwarded",
        "x-forwarded-for",
        "x-real-ip",
        "x-forwarded-host",
    ]
    .iter()
    .any(|h| headers.contains_key(*h));
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let host_ok = header("host").is_some_and(loopback_authority);
    let origin_ok = header("origin").is_none_or(|o| {
        o.strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
            .is_some_and(loopback_authority)
    });
    !forwarded && host_ok && origin_ok && peer.is_some_and(|ConnectInfo(addr)| loopback(addr.ip()))
}

/// `localhost`, a loopback address, either with a port.
fn loopback_authority(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else {
            return false;
        };
        if !(after.is_empty() || after.strip_prefix(':').is_some_and(port)) {
            return false;
        }
        ip
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if port(p) => h,
            Some(_) => return false,
            None => authority,
        }
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(loopback)
}

fn loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn port(p: &str) -> bool {
    !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())
}

/// Writes the code to the log when no local account exists yet.
pub async fn announce(state: &crate::AppState, listening: SocketAddr) {
    let Some(native) = state.native.as_ref() else {
        return;
    };
    let any: Result<bool, _> =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE kind = 'local')")
            .fetch_one(&native.db)
            .await;
    if matches!(any, Ok(false)) {
        tracing::warn!(
            setup_code = code(),
            %listening,
            "No account yet. The first account becomes the administrator: create it from this machine, or from another one with this setup code"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_is_stable_readable_and_matched_loosely() {
        let c = code();
        assert_eq!(c, code());
        assert_eq!(c.len(), LENGTH + 1);
        assert!(
            c.chars()
                .all(|ch| ch == '-' || ALPHABET.contains(&(ch as u8)))
        );
        assert!(matches(Some(c)));
        assert!(matches(Some(&c.to_lowercase().replace('-', " "))));
        assert!(!matches(Some("ABCDE-FGHJ")));
        assert!(!matches(Some("")));
        assert!(!matches(None));
    }

    #[test]
    fn only_a_direct_loopback_request_is_local() {
        let peer = |s: &str| ConnectInfo(s.parse::<SocketAddr>().unwrap());
        let with = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(*k, v.parse().unwrap());
            }
            h
        };
        let local = with(&[("host", "127.0.0.1:3005")]);
        assert!(local_request(Some(&peer("127.0.0.1:5000")), &local));
        assert!(local_request(
            Some(&peer("[::1]:5000")),
            &with(&[("host", "[::1]:3005")])
        ));
        assert!(local_request(
            Some(&peer("[::ffff:127.0.0.1]:5000")),
            &with(&[("host", "localhost")])
        ));
        assert!(local_request(
            Some(&peer("127.0.0.1:5000")),
            &with(&[
                ("host", "localhost:3005"),
                ("origin", "http://localhost:3005")
            ])
        ));
        assert!(!local_request(None, &local));
        assert!(!local_request(Some(&peer("192.168.1.20:5000")), &local));
        assert!(!local_request(Some(&peer("[2001:db8::1]:5000")), &local));
        // A proxy: forwarding headers, or the public name in Host.
        let lo = Some(&peer("127.0.0.1:5000"));
        assert!(!local_request(
            lo,
            &with(&[("host", "localhost"), ("x-forwarded-for", "203.0.113.9")])
        ));
        assert!(!local_request(
            lo,
            &with(&[("host", "localhost"), ("forwarded", "for=203.0.113.9")])
        ));
        assert!(!local_request(
            lo,
            &with(&[("host", "octipus.example.com")])
        ));
        // A rebound page names itself in Host and Origin.
        assert!(!local_request(
            lo,
            &with(&[("host", "rebind.example:3005")])
        ));
        assert!(!local_request(
            lo,
            &with(&[
                ("host", "localhost:3005"),
                ("origin", "http://rebind.example:3005")
            ])
        ));
        assert!(!local_request(
            lo,
            &with(&[("host", "localhost"), ("origin", "null")])
        ));
        // No Host, or a name that only starts like a loopback one.
        assert!(!local_request(lo, &HeaderMap::new()));
        for host in [
            "localhost.example",
            "127.0.0.1.nip.io",
            "localhost:abc",
            "[::1]x",
        ] {
            assert!(!local_request(lo, &with(&[("host", host)])), "{host}");
        }
    }
}
