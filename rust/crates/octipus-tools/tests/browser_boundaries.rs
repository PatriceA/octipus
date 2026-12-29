//! Browser bridge and egress boundaries with isolated local peers only.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use octipus_tools::browser_ext::BrowserBridge;
use octipus_tools::egress_proxy::{self, ProxyOptions};
use octipus_tools::git::Denial;
use octipus_tools::own_address::OwnAddresses;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const DEADLINE: Duration = Duration::from_secs(5);

async fn frame(rx: &mut mpsc::UnboundedReceiver<String>) -> Value {
    serde_json::from_str(
        &tokio::time::timeout(DEADLINE, rx.recv())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn bridge_correlates_out_of_order_replies_and_ignores_unknown_and_duplicate_ids() {
    let bridge = Arc::new(BrowserBridge::default());
    let (tx, mut rx) = mpsc::unbounded_channel();
    bridge.register_connection(tx, Map::new());
    let send = |command: &'static str| {
        let bridge = bridge.clone();
        tokio::spawn(async move {
            bridge
                .send_command(command, json!({}), DEADLINE, &OwnAddresses::default())
                .await
        })
    };
    let first = send("click");
    let a = frame(&mut rx).await;
    let second = send("get_tabs");
    let b = frame(&mut rx).await;
    assert_ne!(a["id"], b["id"]);
    assert_eq!(bridge.status().pending_commands, 2);
    bridge.handle_result("unknown", json!(null), None);
    assert_eq!(bridge.status().pending_commands, 2);
    bridge.handle_result(b["id"].as_str().unwrap(), json!([17]), None);
    assert_eq!(second.await.unwrap().unwrap(), json!([17]));
    bridge.handle_result(b["id"].as_str().unwrap(), json!("duplicate"), None);
    assert_eq!(bridge.status().pending_commands, 1);
    bridge.handle_result(
        a["id"].as_str().unwrap(),
        json!(null),
        Some("element missing"),
    );
    assert_eq!(first.await.unwrap().unwrap_err(), "element missing");
    assert_eq!(bridge.status().pending_commands, 0);
}

#[tokio::test]
async fn bridge_late_replies_cannot_answer_next_command_and_failed_sends_leave_no_pending() {
    let bridge = Arc::new(BrowserBridge::default());
    let (tx, mut rx) = mpsc::unbounded_channel();
    bridge.register_connection(tx, Map::new());
    let old = bridge
        .send_command("click", json!({}), Duration::ZERO, &OwnAddresses::default())
        .await;
    let a = frame(&mut rx).await;
    assert_eq!(
        old.unwrap_err(),
        "Browser command \"click\" timed out after 0ms"
    );
    assert_eq!(bridge.status().pending_commands, 0);
    let b = bridge.clone();
    let next = tokio::spawn(async move {
        b.send_command("click", json!({}), DEADLINE, &OwnAddresses::default())
            .await
    });
    let request = frame(&mut rx).await;
    bridge.handle_result(a["id"].as_str().unwrap(), json!("stale"), None);
    assert_eq!(bridge.status().pending_commands, 1);
    bridge.handle_result(request["id"].as_str().unwrap(), json!(false), Some(""));
    assert_eq!(next.await.unwrap().unwrap(), json!(false));
    drop(rx);
    assert_eq!(
        bridge
            .send_command("click", json!({}), DEADLINE, &OwnAddresses::default())
            .await
            .unwrap_err(),
        "Failed to send command: channel closed"
    );
    assert_eq!(bridge.status().pending_commands, 0);
}

/// Observational benchmark: assertions cover correctness, never wall-clock speed.
#[tokio::test]
async fn bridge_roundtrip_benchmark() {
    let bridge = Arc::new(BrowserBridge::default());
    let (tx, mut rx) = mpsc::unbounded_channel();
    bridge.register_connection(tx, Map::new());
    let peer = bridge.clone();
    let responder = tokio::spawn(async move {
        for _ in 0..1_000 {
            let request = frame(&mut rx).await;
            peer.handle_result(
                request["id"].as_str().unwrap(),
                request["params"].clone(),
                None,
            );
        }
    });
    let started = Instant::now();
    for i in 0..1_000 {
        assert_eq!(
            bridge
                .send_command("click", json!({"i": i}), DEADLINE, &OwnAddresses::default())
                .await
                .unwrap(),
            json!({"i": i})
        );
    }
    responder.await.unwrap();
    eprintln!(
        "1000 bridge roundtrips: {:?} (observational)",
        started.elapsed()
    );
    assert_eq!(bridge.status().pending_commands, 0);
}

async fn request(proxy: &str, raw: &str) -> String {
    tokio::time::timeout(DEADLINE, async {
        let mut socket = TcpStream::connect(proxy.strip_prefix("http://").unwrap())
            .await
            .unwrap();
        socket.write_all(raw.as_bytes()).await.unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        answer
    })
    .await
    .unwrap()
}

fn options(addresses: Vec<IpAddr>) -> ProxyOptions {
    ProxyOptions {
        decide: Arc::new(|_| None),
        resolve: Arc::new(move |_| {
            let addresses = addresses.clone();
            Box::pin(async move { Ok(addresses) })
        }),
        is_private: |ip| ip.is_loopback(),
    }
}

#[tokio::test]
async fn proxy_refuses_policy_before_dns_and_rejects_invalid_protocols() {
    let resolved = Arc::new(AtomicUsize::new(0));
    let counter = resolved.clone();
    let proxy = egress_proxy::start(ProxyOptions {
        decide: Arc::new(|target| {
            Some(Denial {
                host: target.host.clone(),
                rule: "test deny".into(),
            })
        }),
        resolve: Arc::new(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { panic!("denied requests must not resolve") })
        }),
        is_private: |_| false,
    })
    .await
    .unwrap();
    for raw in [
        "GET http://denied.test/ HTTP/1.1\r\nHost: ignored.test\r\nConnection: close\r\n\r\n",
        "CONNECT denied.test:443 HTTP/1.1\r\nHost: denied.test\r\nConnection: close\r\n\r\n",
    ] {
        let response = request(&proxy.url, raw).await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(
            response.contains("Egress policy denies denied.test:"),
            "{response}"
        );
    }
    for raw in [
        "GET /relative HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
        "GET https://example.test/ HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
        "CONNECT example.test:0 HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    ] {
        let response = request(&proxy.url, raw).await;
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    }
    assert_eq!(resolved.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn proxy_refuses_empty_dns_and_any_private_answer_even_after_public_answer() {
    for (addresses, status, message) in [
        (vec![], "502", "Could not resolve example.test"),
        (
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            ],
            "403",
            "private or reserved address (127.0.0.1); refused",
        ),
        (
            vec![IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)],
            "403",
            "private or reserved address (::1); refused",
        ),
    ] {
        let proxy = egress_proxy::start(options(addresses)).await.unwrap();
        let answer = request(
            &proxy.url,
            "GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{answer}"
        );
        assert!(answer.contains(message), "{answer}");
        assert_eq!(
            answer.contains("x-octipus-egress-refused:"),
            status == "403"
        );
    }
}

#[tokio::test]
async fn proxy_pins_connection_preserves_target_path_and_strips_hop_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0; 1024];
            let n = socket.read(&mut buffer).await.unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&buffer[..n]);
            if bytes.windows(4).any(|s| s == b"\r\n\r\n") {
                break;
            }
        }
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close, x-private\r\nx-private: hidden\r\nx-kept: yes\r\n\r\nok").await.unwrap();
        String::from_utf8(bytes).unwrap().to_lowercase()
    });
    let resolved = Arc::new(AtomicUsize::new(0));
    let counter = resolved.clone();
    let mut config = options(vec![]);
    config.is_private = |_| false; // Only this test's loopback fixture may be dialed.
    config.resolve = Arc::new(move |host| {
        assert_eq!(host, "fixture.test");
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) })
    });
    let proxy = egress_proxy::start(config).await.unwrap();
    let answer = request(&proxy.url, &format!("GET http://fixture.test:{port}/path?q=1 HTTP/1.1\r\nHost: attacker.test\r\nConnection: close, x-remove\r\nx-remove: hidden\r\nProxy-Authorization: test-only\r\nx-kept: yes\r\n\r\n")).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.ends_with("ok"), "{answer}");
    assert!(!answer.contains("x-private:"), "{answer}");
    assert!(answer.contains("x-kept: yes"), "{answer}");
    let sent = tokio::time::timeout(DEADLINE, upstream)
        .await
        .unwrap()
        .unwrap();
    assert!(sent.starts_with("get /path?q=1 http/1.1\r\n"), "{sent}");
    assert!(
        sent.contains(&format!("host: fixture.test:{port}\r\n")),
        "{sent}"
    );
    assert!(sent.contains("x-kept: yes"), "{sent}");
    assert!(
        !sent.contains("attacker.test")
            && !sent.contains("x-remove:")
            && !sent.contains("proxy-authorization:"),
        "{sent}"
    );
    assert_eq!(resolved.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bridge_cancelled_command_leaves_no_pending_entry() {
    let bridge = Arc::new(BrowserBridge::default());
    let (tx, mut rx) = mpsc::unbounded_channel();
    bridge.register_connection(tx, Map::new());
    let b = bridge.clone();
    let task = tokio::spawn(async move {
        b.send_command("click", json!({}), DEADLINE, &OwnAddresses::default())
            .await
    });
    frame(&mut rx).await;
    assert_eq!(bridge.status().pending_commands, 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(bridge.status().pending_commands, 0);
}

#[tokio::test]
async fn proxy_drop_closes_open_connect_tunnels() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = upstream.local_addr().unwrap().port();
    let mut opts = options(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    opts.is_private = |_| false;
    let proxy = egress_proxy::start(opts).await.unwrap();
    let mut client = TcpStream::connect(proxy.url.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    client
        .write_all(
            format!("CONNECT fixture.test:{port} HTTP/1.1\r\nHost: fixture.test:{port}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let (mut server, _) = tokio::time::timeout(DEADLINE, upstream.accept())
        .await
        .unwrap()
        .unwrap();
    let mut buf = [0; 1024];
    let n = tokio::time::timeout(DEADLINE, client.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    client.write_all(b"before").await.unwrap();
    let n = tokio::time::timeout(DEADLINE, server.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&buf[..n], b"before");
    drop(proxy);
    // Both ends see EOF; nothing written after the drop reaches upstream.
    let n = tokio::time::timeout(DEADLINE, server.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0, "upstream end of the tunnel must close");
    let n = tokio::time::timeout(DEADLINE, client.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0, "client end of the tunnel must close");
}
