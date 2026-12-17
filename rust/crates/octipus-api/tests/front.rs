//! The Rust front over TCP with an unused Node origin or a closed port.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use octipus_api::{AppState, router};
use octipus_core::Secret;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

async fn spawn(app: Router) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    (addr, server)
}

async fn front(
    upstream: SocketAddr,
    web_dist: Option<PathBuf>,
) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let state = AppState::new(
        Some(Secret::new("t")),
        &format!("http://{upstream}").parse().unwrap(),
        web_dist,
    )
    .unwrap();
    spawn(router(Arc::new(state))).await
}

async fn raw(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out))
        .await
        .expect("server did not close the response")
        .unwrap();
    String::from_utf8(out).unwrap()
}

fn header_lines<'a>(response: &'a str, name: &str) -> Vec<&'a str> {
    let head = response.split("\r\n\r\n").next().unwrap();
    head.lines()
        .filter_map(|line| line.split_once(": "))
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
        .collect()
}

fn body_of(response: &str) -> &str {
    response.split_once("\r\n\r\n").unwrap().1
}

fn assert_unavailable(response: &str) {
    assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
    assert_eq!(
        body_of(response),
        r#"{"error":"Request context unavailable. Try again shortly."}"#
    );
}

async fn fetch(addr: SocketAddr, method: &str, path: &str) -> String {
    raw(
        addr,
        &format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        ),
    )
    .await
}

#[tokio::test]
async fn api_misses_and_websocket_upgrades_never_reach_the_node_origin() {
    let hits = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&hits);
    let (upstream, upstream_server) = spawn(Router::new().fallback(move || async move {
        observed.fetch_add(1, Ordering::SeqCst);
        "unexpected upstream response"
    }))
    .await;
    let (addr, server) = front(upstream, None).await;

    for (method, path) in [
        ("POST", "/api/duplex"),
        ("GET", "/api/events"),
        ("GET", "/api/cookies"),
        ("DELETE", "/v1/x%2Fy/%7Ez?a=1&b=%2B+&a=2"),
    ] {
        assert_unavailable(&fetch(addr, method, path).await);
    }
    let error = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/unknown"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, tokio_tungstenite::tungstenite::Error::Http(ref res) if res.status() == 503),
        "{error:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    server.abort();
    upstream_server.abort();
}

#[tokio::test]
async fn offline_origin_keeps_liveness_and_counts_native_responses() {
    // Bind without listening so no concurrent fixture can take the port.
    let dead = tokio::net::TcpSocket::new_v4().unwrap();
    dead.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (addr, server) = front(dead.local_addr().unwrap(), None).await;

    assert_unavailable(&fetch(addr, "GET", "/api/sessions").await);
    assert_unavailable(&fetch(addr, "GET", "/login").await);
    let live = fetch(addr, "GET", "/health").await;
    assert!(live.starts_with("HTTP/1.1 200 "), "{live}");
    assert_eq!(body_of(&live), r#"{"status":"ok","upstream":"down"}"#);
    let metrics = raw(
        addr,
        "GET /metrics HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        metrics.contains(r#"upstream_errors_total{kind="health_probe"} 1"#),
        "{metrics}"
    );
    assert!(
        metrics.contains(r#"http_requests_total{route_kind="native",status="503"} 2"#),
        "{metrics}"
    );
    assert!(!metrics.contains(r#"route_kind="proxied""#), "{metrics}");
    server.abort();
}

fn web_dist() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("outside.txt"), "outside the web root").unwrap();
    let dist = root.path().join("dist");
    std::fs::create_dir_all(dist.join("assets")).unwrap();
    std::fs::create_dir_all(dist.join("api")).unwrap();
    std::fs::write(dist.join("index.html"), "<!doctype html>app").unwrap();
    std::fs::write(dist.join("assets/app.js"), "console.log(1)").unwrap();
    std::fs::write(dist.join("api/no-such-group"), "shadow").unwrap();
    std::fs::write(dist.join("gateway"), "shadow").unwrap();
    (root, dist)
}

#[tokio::test]
async fn web_dist_files_and_spa_routes_are_served_but_backend_prefixes_win() {
    let (_root, dist) = web_dist();
    let (addr, server) = front("127.0.0.1:1".parse().unwrap(), Some(dist)).await;

    let res = fetch(addr, "GET", "/assets/app.js").await;
    assert!(res.starts_with("HTTP/1.1 200"), "{res}");
    assert_eq!(body_of(&res), "console.log(1)");
    assert_eq!(header_lines(&res, "content-type"), ["text/javascript"]);

    for spa in ["/", "/login", "/chat/42"] {
        let res = fetch(addr, "GET", spa).await;
        assert_eq!(body_of(&res), "<!doctype html>app", "{spa}");
    }
    let head = fetch(addr, "HEAD", "/assets/app.js").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body_of(&head), "");

    for (method, path) in [
        ("GET", "/assets/missing.js"),
        ("POST", "/login"),
        ("GET", "/api/no-such-group"),
    ] {
        assert_unavailable(&fetch(addr, method, path).await);
    }
    let res = fetch(addr, "GET", "/gateway").await;
    assert!(res.starts_with("HTTP/1.1 404"), "{res}");
    assert_eq!(body_of(&res), r#"{"error":"Not found"}"#);

    let metrics = raw(
        addr,
        "GET /metrics HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        metrics.contains(r#"http_requests_total{route_kind="static",status="200"} 5"#),
        "{metrics}"
    );
    assert!(!metrics.contains(r#"route_kind="proxied""#), "{metrics}");
    server.abort();
}

#[tokio::test]
async fn path_traversal_never_reads_outside_web_dist() {
    let (_root, dist) = web_dist();
    let (addr, server) = front("127.0.0.1:1".parse().unwrap(), Some(dist)).await;
    for path in [
        "/../outside.txt",
        "/assets/../../outside.txt",
        "/%2e%2e/outside.txt",
        "/assets/%2E%2E/%2E%2E/outside.txt",
        "/..%2foutside.txt",
        "/../outside",
    ] {
        let res = fetch(addr, "GET", path).await;
        assert!(!res.contains("outside the web root"), "{path}: {res}");
    }
    server.abort();
}
