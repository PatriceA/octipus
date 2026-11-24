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
