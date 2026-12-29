//! The addresses this install itself is used at. The tools that act in a
//! person's signed-in browser keep off them: there a click is the person's
//! own, also on an approval.

use std::net::{IpAddr, UdpSocket};

use serde_json::{Value, json};
use url::{Host, Url};

/// The name of the session cookie; a cookie whose name holds it is one, as the
/// sign-in reads it.
const SESSION_COOKIE: &str = "session_token";

/// Whether a cookie of this name carries an Octipus session.
#[must_use]
pub fn session_cookie(name: &str) -> bool {
    name.to_ascii_lowercase().contains(SESSION_COOKIE)
}

/// The ports this server listens on and every origin it is configured with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnAddresses {
    ports: Vec<u16>,
    origins: Vec<(String, u16)>,
}

/// The host as every spelling of it is compared, and the port.
fn address(url: &str) -> Option<(String, u16)> {
    let mut text = url.trim();
    // What these show has the address inside.
    while let Some((scheme, rest)) = text.split_once(':')
        && ["blob", "view-source", "filesystem"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
    {
        text = rest;
    }
    let url = Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let host = match url.host()? {
        Host::Domain(d) => d.trim_end_matches('.').to_ascii_lowercase(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => IpAddr::V6(ip).to_canonical().to_string(),
    };
    Some((host, url.port_or_known_default()?))
}

/// Whether `host` names this machine to itself.
fn loopback(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Whether `host` is an address of this machine: only those can be bound.
fn of_this_machine(host: &str) -> bool {
    loopback(host)
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| UdpSocket::bind((ip, 0)).is_ok())
}

impl OwnAddresses {
    /// `ports`: what the server listens on. `configured`: addresses and origins
    /// from the settings; what is no web address among them names none.
    #[must_use]
    pub fn new<'a>(ports: Vec<u16>, configured: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            ports,
            origins: configured.into_iter().filter_map(address).collect(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ports.is_empty() && self.origins.is_empty()
    }

    /// Whether `url` is a page of this install.
    #[must_use]
    pub fn holds(&self, url: &str) -> bool {
        let Some((host, port)) = address(url) else {
            return false;
        };
        let web = matches!(port, 80 | 443);
        // Its own port is Octipus at whatever name the browser reaches it;
        // the two web ports are everybody's.
        if self.ports.contains(&port) && (!web || of_this_machine(&host)) {
            return true;
        }
        self.origins.iter().any(|(own, own_port)| {
            if loopback(own) {
                loopback(&host) && port == *own_port
            } else {
                host == *own && (web || port == *own_port)
            }
        })
    }

    /// For the browser extension, which checks again where it acts.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "ports": self.ports,
            "origins": self.origins.iter()
                .map(|(host, port)| json!({ "host": host, "port": port }))
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_of_an_own_address_is_known() {
        let own = OwnAddresses::new(
            vec![3005],
            [
                "https://Octi.Example.com/app",
                "http://localhost:3001",
                "*",
                "",
            ],
        );
        for url in [
            "http://localhost:3005/chat",
            "HTTP://LOCALHOST.:3005",
            "http://app.localhost:3005",
            "http://127.0.0.1:3005",
            "http://127.1:3005",
            "http://0x7f000001:3005",
            "http://[::1]:3005",
            "http://[::ffff:127.0.0.1]:3005",
            "http://0.0.0.0:3005",
            "http://192.168.1.20:3005",
            "http://user@mybox.lan:3005",
            "http://127.0.0.1:3001",
            "https://octi.example.com",
            "https://OCTI.example.com.:443/a",
            "http://octi.example.com",
            "blob:http://localhost:3005/2f1c",
            "view-source:https://octi.example.com/",
        ] {
            assert!(own.holds(url), "{url}");
        }
        for url in [
            "https://example.com",
            "https://octi.example.com.evil.net",
            "http://localhost:8080",
            "http://octi.example.com:8443",
            "about:blank",
            "chrome://settings",
            "data:text/html,http://localhost:3005",
            "",
        ] {
            assert!(!own.holds(url), "{url}");
        }
    }

    #[test]
    fn a_web_port_is_own_only_on_this_machine() {
        let own = OwnAddresses::new(vec![80], []);
        assert!(own.holds("http://127.0.0.1/"));
        assert!(own.holds("http://localhost"));
        assert!(!own.holds("http://example.com/"));
        // TEST-NET-1: no machine has it.
        assert!(!own.holds("http://192.0.2.1/"));
    }

    #[test]
    fn session_cookies_are_known_by_name() {
        for name in ["session_token", "__Host-session_token", "Session_Token"] {
            assert!(session_cookie(name), "{name}");
        }
        assert!(!session_cookie("sessionid"));
    }
}
