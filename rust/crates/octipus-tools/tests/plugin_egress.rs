//! A plugin package's egress proxy (src/plugins/packages/network.test.ts and
//! host-network.test.ts): only declared hosts, the host API stamped with the
//! package and the proxy's own secret, everything else refused. Every server
//! runs on 127.0.0.1, so declared hosts are allowed private addresses here
//! (`is_private: |_| false`).
#![allow(clippy::unwrap_used)] // test helpers outside #[test] fns

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use octipus_tools::egress_proxy::{
    self, EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER, PluginEgress,
    ProxyOptions, egress_stamp_valid, host_allowed, host_api_path_allowed,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

/// A server that answers every request with `<name> <request head>` and records the heads.
async fn server(name: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let record = record.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = s.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                record.lock().unwrap().push(head.clone());
                let body = format!("{name} {head}");
                let _ = s
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
            });
        }
    });
    (port, seen)
}

fn options() -> ProxyOptions {
    ProxyOptions {
        decide: Arc::new(|_| None),
        resolve: Arc::new(|_| Box::pin(async { Ok(vec![IpAddr::from([127, 0, 0, 1])]) })),
        is_private: |_| false,
    }
}

/// One raw exchange with the proxy; the whole answer.
async fn raw(proxy: &str, request: &str) -> String {
    let addr = proxy.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

async fn get(proxy: &str, url: &str, headers: &str) -> String {
    raw(
        proxy,
        &format!("GET {url} HTTP/1.1\r\nhost: x\r\n{headers}connection: close\r\n\r\n"),
    )
    .await
}

/// A `CONNECT`; the proxy's answer head (a tunnel stays open, so read only that).
async fn connect(proxy: &str, authority: &str) -> String {
    let mut s = TcpStream::connect(proxy.trim_start_matches("http://"))
        .await
        .unwrap();
    s.write_all(format!("CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    while !out.ends_with(b"\r\n\r\n") && s.read(&mut byte).await.unwrap_or(0) == 1 {
        out.push(byte[0]);
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn host_matching_is_nodes() {
    let one = |e: &str| vec![e.to_owned()];
    assert!(host_allowed(
        &one("api.example.com"),
        "api.example.com",
        443
    ));
    assert!(host_allowed(
        &one("api.example.com"),
        "API.example.com.",
        80
    ));
    assert!(!host_allowed(
        &one("api.example.com"),
        "api.example.com",
        22
    ));
    assert!(!host_allowed(&one("api.example.com"), "evil.com", 443));
    assert!(!host_allowed(
        &one("api.example.com"),
        "api.example.com.evil.com",
        443
    ));
    assert!(host_allowed(&one("*.example.com"), "a.b.example.com", 443));
    assert!(!host_allowed(&one("*.example.com"), "example.com", 443));
    assert!(!host_allowed(&one("*.example.com"), "badexample.com", 443));
    assert!(host_allowed(
        &one("api.example.com:8443"),
        "api.example.com",
        8443
    ));
    assert!(!host_allowed(
        &one("api.example.com:8443"),
        "api.example.com",
        443
    ));
    assert!(!host_allowed(&[], "api.example.com", 443));
}

#[test]
fn the_host_api_path_cannot_decode_into_another() {
    assert!(host_api_path_allowed("/api/plugin-host/notes"));
    assert!(host_api_path_allowed("/api/plugin-host/documents/abc"));
    for p in [
        "/api/notes",
        "/api/plugin-hostx/notes",
        "/api/plugin-host/%2e%2e/auth",
        "/api/plugin-host/../auth",
        "/api/plugin-host//notes",
        "/api/plugin-host/./notes",
        "/api/plugin-host/a\\b",
        "/",
    ] {
        assert!(!host_api_path_allowed(p), "{p}");
    }
}

/// network.test.ts: "forwards and tunnels to a declared host; refuses an undeclared one with 403".
#[tokio::test]
async fn only_declared_hosts_are_forwarded_and_tunnelled() {
    let (up, _) = server("upstream").await;
    let (other, other_seen) = server("other").await;
    let proxy = egress_proxy::start_plugin(
        options(),
        PluginEgress {
            label: "demo-pkg".into(),
            allowed: vec![format!("127.0.0.1:{up}")],
            host_api: None,
        },
        None,
    )
    .await
    .unwrap();
    let ok = get(&proxy.url, &format!("http://127.0.0.1:{up}/x"), "").await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok.contains("upstream GET /x HTTP/1.1"), "{ok}");
    let tunnel = connect(&proxy.url, &format!("127.0.0.1:{up}")).await;
    assert!(tunnel.starts_with("HTTP/1.1 200"), "{tunnel}");

    let refused = get(&proxy.url, &format!("http://127.0.0.1:{other}/x"), "").await;
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
    assert!(
        refused.contains(&format!(
            "Host 127.0.0.1:{other} is not declared in this package's network list"
        )),
        "{refused}"
    );
    assert!(
        connect(&proxy.url, &format!("127.0.0.1:{other}"))
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        connect(&proxy.url, "internet.example.org:443")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(other_seen.lock().unwrap().is_empty());
}

/// host-network.test.ts: "forwards the host API path to the API, stamped with
/// the package, without cookies or forwarding headers".
#[tokio::test]
async fn the_host_api_is_stamped_with_the_package_and_a_live_secret() {
    let (api, seen) = server("api").await;
    let api_addr = SocketAddr::from(([127, 0, 0, 1], api));
    let proxy = egress_proxy::start_plugin(
        options(),
        PluginEgress {
            label: "acme".into(),
            allowed: vec![],
            host_api: Some(api_addr),
        },
        None,
    )
    .await
    .unwrap();
    let res = get(
        &proxy.url,
        "http://octipus-host.internal/api/plugin-host/notes?limit=2",
        "authorization: Bearer ocph_x\r\ncookie: session_token=abc\r\nx-octipus-plugin-egress: forged\r\nx-octipus-workspace: w\r\nx-octipus-plugin-egress-key: forged-key\r\nx-forwarded-for: 1.2.3.4\r\nx-forwarded-host: evil\r\n",
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 200"), "{res}");
    let head = seen.lock().unwrap()[0].to_lowercase();
    assert!(
        head.starts_with("get /api/plugin-host/notes?limit=2 http/1.1"),
        "{head}"
    );
    let header = |name: &str| {
        head.lines()
            .filter_map(|l| l.split_once(": "))
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v.to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(header(HOST_API_EGRESS_HEADER), ["acme"]);
    assert_eq!(header("authorization"), ["bearer ocph_x"]);
    assert_eq!(header("host"), [format!("127.0.0.1:{api}")]);
    for k in [
        "cookie",
        "x-octipus-workspace",
        "x-forwarded-for",
        "x-forwarded-host",
    ] {
        assert!(header(k).is_empty(), "{k}");
    }
    // The original-case key, from the raw head.
    let raw_head = seen.lock().unwrap()[0].clone();
    let key = raw_head
        .lines()
        .find_map(|l| {
            l.split_once(": ")
                .filter(|(n, _)| n.eq_ignore_ascii_case(HOST_API_EGRESS_KEY_HEADER))
                .map(|(_, v)| v.to_owned())
        })
        .unwrap();
    assert_ne!(key, "forged-key");
    assert!(egress_stamp_valid("acme", Some(&key)));
    assert!(!egress_stamp_valid("other", Some(&key)));
    assert!(!egress_stamp_valid("acme", Some("forged-key")));
    assert!(!egress_stamp_valid("acme", None));
    drop(proxy);
    // Gone with its proxy.
    assert!(!egress_stamp_valid("acme", Some(&key)));
}

/// host-network.test.ts: "refuses other paths, ports and tunnels to the host, and other loopback ports".
#[tokio::test]
async fn other_paths_ports_and_tunnels_to_the_host_are_refused() {
    let (api, seen) = server("api").await;
    let (other, _) = server("other").await;
    let proxy = egress_proxy::start_plugin(
        options(),
        PluginEgress {
            label: "acme".into(),
            allowed: vec![],
            host_api: Some(SocketAddr::from(([127, 0, 0, 1], api))),
        },
        None,
    )
    .await
    .unwrap();
    for url in [
        "http://octipus-host.internal/api/auth/me".to_owned(),
        "http://octipus-host.internal/api/plugin-host/%2e%2e/auth/me".to_owned(),
        "http://octipus-host.internal/api/plugin-host/../../api/auth/me".to_owned(),
        format!("http://octipus-host.internal:{api}/api/plugin-host/notes"),
        "http://octipus-host.internal:8080/api/plugin-host/notes".to_owned(),
        format!("http://127.0.0.1:{api}/api/plugin-host/notes"),
        format!("http://127.0.0.1:{other}/"),
        format!("http://localhost:{api}/api/plugin-host/notes"),
    ] {
        let res = get(&proxy.url, &url, "").await;
        assert!(res.starts_with("HTTP/1.1 403"), "{url}: {res}");
    }
    assert!(
        connect(&proxy.url, "octipus-host.internal:80")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        connect(&proxy.url, "octipus-host.internal:443")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(seen.lock().unwrap().is_empty());
}

/// host-network.test.ts: "a package without host scopes reaches nothing by
/// that name, even when it declares it as a host".
#[tokio::test]
async fn without_host_scopes_the_alias_reaches_nothing_even_when_declared() {
    let (_, seen) = server("api").await;
    let proxy = egress_proxy::start_plugin(
        options(),
        PluginEgress {
            label: "acme".into(),
            allowed: vec!["octipus-host.internal".into()],
            host_api: None,
        },
        None,
    )
    .await
    .unwrap();
    let res = get(
        &proxy.url,
        "http://octipus-host.internal/api/plugin-host/notes",
        "",
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 403"), "{res}");
    assert!(
        res.contains("This package declares no host API scopes"),
        "{res}"
    );
    assert!(
        connect(&proxy.url, "octipus-host.internal:443")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_registered_key_is_valid_until_dropped() {
    let k = EgressKey::register("wasm-pkg");
    let key = k.key().to_owned();
    let twin = EgressKey::register("wasm-pkg");
    assert!(egress_stamp_valid("wasm-pkg", Some(&key)));
    assert!(egress_stamp_valid("wasm-pkg", Some(twin.key())));
    drop(k);
    assert!(!egress_stamp_valid("wasm-pkg", Some(&key)));
    assert!(egress_stamp_valid("wasm-pkg", Some(twin.key())));
}
