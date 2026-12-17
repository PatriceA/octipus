//! Boundary and status regressions over real TCP, with isolated upstreams.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::any;
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use octipus_api::{AppState, router};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

struct Server {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(app: Router) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Server { addr, task }
}

async fn front(upstream: &Server, dist: Option<std::path::PathBuf>) -> Server {
    let state = AppState::new(
        None,
        &format!("http://{}", upstream.addr).parse().unwrap(),
        dist,
    )
    .unwrap();
    start(router(Arc::new(state))).await
}

async fn fetch(addr: SocketAddr, path: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
    let request = Request::get(format!("http://{addr}{path}"))
        .body(Body::empty())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let response = client.request(request).await.unwrap();
        let (head, body) = response.into_parts();
        (
            head.status,
            head.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    })
    .await
    .expect("proxy exchange timed out")
}

#[tokio::test]
async fn undeclared_head_on_native_path_reaches_upstream_even_with_static_web() {
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "SPA").unwrap();
    std::fs::write(dist.path().join("health"), "STATIC COLLISION").unwrap();
    let upstream = start(Router::new().fallback(|request: Request<Body>| async move {
        (
            StatusCode::ACCEPTED,
            [
                ("x-upstream-method", request.method().to_string()),
                ("x-upstream-uri", request.uri().to_string()),
            ],
        )
    }))
    .await;
    for web_dist in [None, Some(dist.path().to_owned())] {
        let front = front(&upstream, web_dist).await;
        let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
        for path in ["/health?qa=1", "/metrics?qa=1"] {
            let request = Request::builder()
                .method("HEAD")
                .uri(format!("http://{}{path}", front.addr))
                .body(Body::empty())
                .unwrap();
            let response = tokio::time::timeout(Duration::from_secs(5), client.request(request))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "{path}");
            assert_eq!(response.headers()["x-upstream-method"], "HEAD");
            assert_eq!(response.headers()["x-upstream-uri"], path);
            assert!(
                response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .is_empty()
            );
        }
    }
}

#[tokio::test]
async fn every_backend_prefix_wins_over_files_and_spa_but_near_matches_do_not() {
    // Explicit acceptance table: independent of the implementation's table.
    let prefixes = [
        "api",
        "v1",
        "a",
        "__artifacts__",
        "octipus-artifact-client.js",
        "gateway",
        "federation",
        "ws",
    ];
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "SPA").unwrap();
    for prefix in prefixes {
        std::fs::create_dir(dist.path().join(prefix)).unwrap();
        std::fs::write(dist.path().join(prefix).join("collision.js"), "STATIC").unwrap();
        std::fs::write(dist.path().join(format!("{prefix}x")), "NEAR MATCH").unwrap();
    }
    let upstream = start(Router::new().fallback(|| async { "UPSTREAM" })).await;
    let front = front(&upstream, Some(dist.path().to_owned())).await;
    for prefix in prefixes {
        for suffix in ["", "/", "/collision.js", "/extensionless"] {
            let path = format!("/{prefix}{suffix}");
            let (status, _, body) = fetch(front.addr, &path).await;
            // D14: the gateway and federation sockets are Rust's own routes.
            if suffix.is_empty() && matches!(prefix, "gateway" | "federation") {
                assert_ne!(body, b"STATIC", "{path}");
                assert_ne!(body, b"SPA", "{path}");
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(body, b"UPSTREAM", "{path}");
        }
        let path = format!("/{prefix}x");
        assert_eq!(fetch(front.addr, &path).await.2, b"NEAR MATCH", "{path}");
    }
}

#[tokio::test]
async fn upstream_redirects_and_errors_keep_status_headers_and_body() {
    let upstream = start(Router::new().route(
        "/{code}",
        any(
            |axum::extract::Path(code): axum::extract::Path<u16>| async move {
                (
                    StatusCode::from_u16(code).unwrap(),
                    [("location", "/never-follow"), ("x-upstream", "kept")],
                    format!("status {code}"),
                )
            },
        ),
    ))
    .await;
    let front = front(&upstream, None).await;
    for code in [301, 302, 307, 308, 400, 401, 403, 404, 429, 500, 503] {
        let (status, headers, body) = fetch(front.addr, &format!("/{code}")).await;
        assert_eq!(status.as_u16(), code);
        assert_eq!(headers["location"], "/never-follow");
        assert_eq!(headers["x-upstream"], "kept");
        assert_eq!(body, format!("status {code}").as_bytes());
    }
}

/// Informational benchmark; timing never determines pass/fail on shared hosts.
#[tokio::test]
async fn proxy_keep_alive_throughput_benchmark() {
    let upstream = start(Router::new().fallback(|| async { "ok" })).await;
    let front = front(&upstream, None).await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
    let uri = format!("http://{}/api/benchmark", front.addr);
    let started = Instant::now();
    for _ in 0..100 {
        let request = Request::get(&uri).body(Body::empty()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let response = client.request(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                "ok"
            );
        })
        .await
        .expect("benchmark request timed out");
    }
    println!(
        "proxy keep-alive: 100 complete requests in {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn proxy_authentication_headers_stop_at_the_front_in_both_directions() {
    let upstream = start(
        Router::new().fallback(|headers: axum::http::HeaderMap| async move {
            let seen = headers
                .get("proxy-authorization")
                .map_or("none", |v| v.to_str().unwrap())
                .to_owned();
            (
                [
                    ("proxy-authenticate", "Basic realm=\"node\""),
                    ("proxy-authentication-info", "nextnonce=\"n\""),
                    ("www-authenticate", "Bearer"),
                ],
                format!("{seen}|{}", headers["authorization"].to_str().unwrap()),
            )
        }),
    )
    .await;
    let front = front(&upstream, None).await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
    let request = Request::get(format!("http://{}/api/x", front.addr))
        .header("proxy-authorization", "Basic c2VjcmV0")
        .header("authorization", "Bearer origin")
        .body(Body::empty())
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), client.request(request))
        .await
        .unwrap()
        .unwrap();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, "none|Bearer origin");
    assert!(headers.get("proxy-authenticate").is_none(), "{headers:?}");
    assert!(
        headers.get("proxy-authentication-info").is_none(),
        "{headers:?}"
    );
    assert_eq!(headers["www-authenticate"], "Bearer");
}

/// Raw upstream that answers any upgrade with `101` and hands the socket to
/// `after`.
async fn raw_upgrade_upstream<F, Fut>(after: F) -> Server
where
    F: FnOnce(tokio::net::TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.ends_with(b"\r\n\r\n") {
            let n = socket.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "upgrade request truncated");
            head.extend_from_slice(&buf[..n]);
        }
        socket
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n")
            .await
            .unwrap();
        after(socket).await;
    });
    Server { addr, task }
}

/// Client socket after a `101` through the front.
async fn upgraded_client(front: &Server) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::net::TcpStream::connect(front.addr).await.unwrap();
    socket
        .write_all(
            b"GET /ws/x HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&head)
    );
    socket
}

/// Reads until EOF; panics if the socket stays open.
async fn expect_eof(what: &str, socket: &mut tokio::net::TcpStream) {
    use tokio::io::AsyncReadExt;
    let mut sink = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut sink))
        .await
        .unwrap_or_else(|_| panic!("{what}: connection still open"))
        .ok();
}

#[tokio::test]
async fn tunnel_closes_the_upstream_when_the_client_half_closes() {
    let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
    // Upstream never closes on its own: it only reports when it sees EOF and
    // then waits for its own connection to be closed by the front.
    let upstream = raw_upgrade_upstream(|mut socket| async move {
        expect_eof("upstream", &mut socket).await;
        eof_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    })
    .await;
    let front = front(&upstream, None).await;
    let mut client = upgraded_client(&front).await;
    tokio::io::AsyncWriteExt::shutdown(&mut client)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), eof_rx)
        .await
        .unwrap()
        .unwrap();
    expect_eof("client", &mut client).await;
}

#[tokio::test]
async fn tunnel_closes_the_client_when_the_upstream_half_closes() {
    let (eof_tx, eof_rx) = tokio::sync::oneshot::channel();
    let upstream = raw_upgrade_upstream(|mut socket| async move {
        tokio::io::AsyncWriteExt::shutdown(&mut socket)
            .await
            .unwrap();
        // Read half stays open: the front must still drop this connection.
        expect_eof("upstream", &mut socket).await;
        eof_tx.send(()).unwrap();
    })
    .await;
    let front = front(&upstream, None).await;
    let mut client = upgraded_client(&front).await;
    // Client keeps its write half open and still sees the close.
    expect_eof("client", &mut client).await;
    tokio::time::timeout(Duration::from_secs(5), eof_rx)
        .await
        .unwrap()
        .unwrap();
}
