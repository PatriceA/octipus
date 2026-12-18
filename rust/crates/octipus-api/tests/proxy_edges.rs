//! Native HTTP route precedence over the static application.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use octipus_api::{AppState, router};
use reqwest::StatusCode;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

async fn front(dist: Option<PathBuf>) -> (SocketAddr, JoinHandle<std::io::Result<()>>) {
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), dist).unwrap();
    let app = router(Arc::new(state));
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

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

#[tokio::test]
async fn implicit_head_uses_native_routes_even_with_static_web() {
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "SPA").unwrap();
    std::fs::write(dist.path().join("health"), "STATIC COLLISION").unwrap();
    let client = client();

    for web_dist in [None, Some(dist.path().to_owned())] {
        let (addr, server) = front(web_dist).await;
        for (path, status) in [
            ("/health?qa=1", StatusCode::OK),
            ("/metrics?qa=1", StatusCode::NOT_FOUND),
        ] {
            let response = client
                .head(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
            assert!(response.bytes().await.unwrap().is_empty(), "{path}");
        }
        server.abort();
    }
}

#[tokio::test]
async fn every_backend_prefix_wins_over_files_and_spa_but_near_matches_do_not() {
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
    let (addr, server) = front(Some(dist.path().to_owned())).await;
    let client = client();
    for prefix in prefixes {
        for suffix in ["", "/", "/collision.js", "/extensionless"] {
            let path = format!("/{prefix}{suffix}");
            let response = client
                .get(format!("http://{addr}{path}"))
                .send()
                .await
                .unwrap();
            assert_ne!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
            let body = response.text().await.unwrap();
            assert_ne!(body, "STATIC", "{path}");
            assert_ne!(body, "SPA", "{path}");
        }
        let path = format!("/{prefix}x");
        let body = client
            .get(format!("http://{addr}{path}"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "NEAR MATCH", "{path}");
    }
    server.abort();
}
