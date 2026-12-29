//! The addresses this install itself is used at. The tools that act in a
//! person's signed-in browser keep off them: there a click is the person's
//! own, also on an approval.
//!
//! The browser extension has the same rules (`browser-extension/background.js`);
//! `tests/fixtures/own-addresses.json` holds the examples both are tested with.

use std::net::IpAddr;

use serde_json::{Value, json};
use url::{Host, Url};

/// The name of the session cookie; a cookie whose name holds it is one, as the
/// sign-in reads it.
const SESSION_COOKIE: &str = "session_token";

/// Endings of names that only a home, an office or a private network gives.
const LOCAL_NAMES: [&str; 11] = [
    ".localhost",
    ".local",
    ".localdomain",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".intranet",
    ".corp",
    ".fritz.box",
    ".ts.net",
];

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
    web_address(text).or_else(|| {
        // A browser completes `localhost:3005` to an address.
        (!text.contains("://"))
            .then(|| web_address(&format!("http://{text}")))
            .flatten()
    })
}

fn web_address(text: &str) -> Option<(String, u16)> {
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

/// Whether `host` can be this machine without being configured: an IP address
/// or a name no public site has. In a container the server does not know which
/// addresses lead to it.
fn unnamed(host: &str) -> bool {
    !host.contains('.')
        || host.parse::<IpAddr>().is_ok()
        || LOCAL_NAMES.iter().any(|end| host.ends_with(end))
}

impl OwnAddresses {
    /// `ports`: what the server listens on. `configured`: addresses and origins
    /// from the settings; what is no web address among them names none.
    #[must_use]
    pub fn new<'a>(ports: Vec<u16>, configured: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            ports,
            origins: configured
                .into_iter()
                .filter_map(address)
                .filter(|(host, _)| !host.contains('*'))
                .collect(),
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
        // A public name on one of its ports is somebody else's, unless it is
        // configured.
        if self.ports.contains(&port)
            && (unnamed(&host) || self.origins.iter().any(|(own, _)| *own == host))
        {
            return true;
        }
        let web = matches!(port, 80 | 443);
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

    /// The extension passes the same examples
    /// (`scripts/browser-extension.test.ts`).
    #[test]
    fn every_spelling_of_an_own_address_is_known() {
        let table: Value =
            serde_json::from_str(include_str!("../tests/fixtures/own-addresses.json")).unwrap();
        let texts = |v: &Value| -> Vec<String> {
            let list = v.as_array().unwrap().iter();
            list.map(|t| t.as_str().unwrap().to_owned()).collect()
        };
        for install in table.as_array().unwrap() {
            let ports = install["sent"]["ports"].as_array().unwrap();
            let own = OwnAddresses::new(
                ports
                    .iter()
                    .map(|p| u16::try_from(p.as_u64().unwrap()).unwrap())
                    .collect(),
                texts(&install["configured"]).iter().map(String::as_str),
            );
            assert_eq!(own.to_json(), install["sent"]);
            for url in texts(&install["own"]) {
                assert!(own.holds(&url), "{url}");
            }
            for url in texts(&install["other"]) {
                assert!(!own.holds(&url), "{url}");
            }
        }
    }

    #[test]
    fn session_cookies_are_known_by_name() {
        for name in ["session_token", "__Host-session_token", "Session_Token"] {
            assert!(session_cookie(name), "{name}");
        }
        assert!(!session_cookie("sessionid"));
    }
}
