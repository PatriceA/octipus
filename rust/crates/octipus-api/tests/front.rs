//! The front over real TCP against an in-process fake Node upstream: HTTP
//! streaming, header handling, WebSocket tunnelling and `web/dist` serving.
// Test-only helpers outside #[test] fns panic on setup failure by design.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{CloseFrame, Message as AxMessage, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use octipus_api::{AppState, router};
use octipus_core::Secret;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const STEP: Duration = Duration::from_secs(5);

async fn within<F: Future>(what: &str, fut: F) -> F::Output {
    tokio::time::timeout(STEP, fut)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

async fn spawn(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    addr
}

async fn front(upstream: SocketAddr, web_dist: Option<PathBuf>) -> SocketAddr {
    let state = AppState::new(
        Some(Secret::new("t")),
        &format!("http://{upstream}").parse().unwrap(),
        web_dist,
    )
    .unwrap();
    spawn(router(Arc::new(state))).await
}

/// Sends `request` verbatim and returns everything until the server closes.
async fn raw(addr: SocketAddr, request: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    within("raw response", stream.read_to_end(&mut out))
        .await
        .unwrap();
    String::from_utf8(out).unwrap()
}

fn header_lines<'a>(response: &'a str, name: &str) -> Vec<&'a str> {
    let head = response.split("\r\n\r\n").next().unwrap();
    head.lines()
        .filter_map(|l| l.split_once(": "))
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
        .collect()
}

fn body_of(response: &str) -> &str {
    response.split_once("\r\n\r\n").unwrap().1
}

#[derive(Clone, Default)]
struct Fake {
    sse_release: Arc<Notify>,
    ws_closed: Option<mpsc::UnboundedSender<(u16, String)>>,
}

/// Fake Node: echo, streaming, cookie/hop-by-hop answers and WebSocket echo.
fn upstream(fake: Fake) -> Router {
    Router::new()
        .route("/api/duplex", post(duplex))
        .route("/api/events", get(events))
        .route("/api/cookies", get(cookies))
        .route("/ws/echo", any(ws_echo))
        .route(
            "/ws/refuse",
            any(|| async { (StatusCode::FORBIDDEN, "not hosting") }),
        )
        .fallback(echo)
        .with_state(fake)
}

/// `{method, uri, headers: [[name, value], …]}` of the received request.
async fn echo(req: Request) -> Response {
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_owned()))
        .collect();
    let body = req.into_body().collect().await.unwrap().to_bytes();
    axum::Json(serde_json::json!({
        "headers": headers,
        "body": String::from_utf8_lossy(&body),
    }))
    .into_response()
}

/// Echoes each request chunk as soon as it arrives, while the request is
/// still open: only works if neither direction is buffered.
async fn duplex(body: Body) -> Body {
    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
    tokio::spawn(async move {
        let mut body = body;
        while let Some(Ok(frame)) = body.frame().await {
            if let Ok(data) = frame.into_data() {
                let mut chunk = b"echo:".to_vec();
                chunk.extend_from_slice(&data);
                if tx.send(Ok(chunk.into())).is_err() {
                    return;
                }
            }
        }
    });
    Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    }))
}

/// Server-sent events: the second event is held back until the test saw
/// the first one through the front.
async fn events(State(fake): State<Fake>) -> Response {
    let release = fake.sse_release.clone();
    let stream = futures_util::stream::unfold(0, move |n| {
        let release = release.clone();
        async move {
            match n {
                0 => Some((Ok::<_, std::io::Error>("data: one\n\n"), 1)),
                1 => {
                    release.notified().await;
                    Some((Ok("data: two\n\n"), 2))
                }
                _ => None,
            }
        }
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn cookies() -> Response {
    let mut headers = HeaderMap::new();
    headers.append(
        header::SET_COOKIE,
        "session_token=a; HttpOnly".parse().unwrap(),
    );
    headers.append(header::SET_COOKIE, "csrf=b; Path=/".parse().unwrap());
    headers.append("x-dup", "1".parse().unwrap());
    headers.append("x-dup", "2".parse().unwrap());
    headers.append(header::CONNECTION, "x-hop".parse().unwrap());
    headers.append("x-hop", "secret".parse().unwrap());
    headers.append("keep-alive", "timeout=5".parse().unwrap());
    headers.append("proxy-connection", "keep-alive".parse().unwrap());
    (headers, "cookies").into_response()
}

async fn ws_echo(State(fake): State<Fake>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let cookie = headers
        .get(header::COOKIE)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    ws.protocols(["octipus.v1"])
        .on_upgrade(move |mut socket| async move {
            socket.send(AxMessage::Text(cookie.into())).await.unwrap();
            while let Some(Ok(msg)) = socket.recv().await {
                match msg {
                    AxMessage::Text(t) if t.as_str() == "close-me" => {
                        let frame = CloseFrame {
                            code: 4403,
                            reason: "not hosting".into(),
                        };
                        let _ = socket.send(AxMessage::Close(Some(frame))).await;
                    }
                    AxMessage::Text(_) | AxMessage::Binary(_) => {
                        socket.send(msg).await.unwrap();
                    }
                    AxMessage::Close(frame) => {
                        if let (Some(tx), Some(f)) = (&fake.ws_closed, frame) {
                            let _ = tx.send((f.code, f.reason.to_string()));
                        }
                        return;
                    }
                    AxMessage::Ping(_) | AxMessage::Pong(_) => {}
                }
            }
        })
}

async fn setup(fake: Fake, web_dist: Option<PathBuf>) -> SocketAddr {
    front(spawn(upstream(fake)).await, web_dist).await
}

#[tokio::test]
async fn request_and_response_bodies_stream_without_buffering() {
    let addr = setup(Fake::default(), None).await;
    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|item| (item, rx))
    }));
    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
    let req = axum::http::Request::post(format!("http://{addr}/api/duplex"))
        .body(body)
        .unwrap();

    tx.send(Ok(Bytes::from_static(b"one"))).unwrap();
    let res = within("response head", client.request(req)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let mut res = res.into_body();
    let first = within("first echo", res.frame()).await.unwrap().unwrap();
    assert_eq!(first.into_data().unwrap(), "echo:one");

    // The request is still open: the second chunk is sent only now.
    tx.send(Ok(Bytes::from_static(b"two"))).unwrap();
    let second = within("second echo", res.frame()).await.unwrap().unwrap();
    assert_eq!(second.into_data().unwrap(), "echo:two");

    drop(tx);
    assert!(within("end of stream", res.frame()).await.is_none());
}

#[tokio::test]
async fn server_sent_events_arrive_as_they_are_sent() {
    let fake = Fake::default();
    let release = fake.sse_release.clone();
    let addr = setup(fake, None).await;
    let client = Client::builder(TokioExecutor::new()).build_http::<Body>();
    let res = within(
        "sse head",
        client.get(format!("http://{addr}/api/events").parse().unwrap()),
    )
    .await
    .unwrap();
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut body = res.into_body();
    let first = within("first event", body.frame()).await.unwrap().unwrap();
    assert_eq!(first.into_data().unwrap(), "data: one\n\n");
    release.notify_one();
    let second = within("second event", body.frame()).await.unwrap().unwrap();
    assert_eq!(second.into_data().unwrap(), "data: two\n\n");
}

#[tokio::test]
async fn response_keeps_every_set_cookie_and_duplicate_but_drops_hop_by_hop() {
    let addr = setup(Fake::default(), None).await;
    let res = raw(
        addr,
        "GET /api/cookies HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 200 OK\r\n"), "{res}");
    assert_eq!(
        header_lines(&res, "set-cookie"),
        ["session_token=a; HttpOnly", "csrf=b; Path=/"]
    );
    assert_eq!(header_lines(&res, "x-dup"), ["1", "2"]);
    for hop in ["x-hop", "keep-alive", "proxy-connection"] {
        assert!(header_lines(&res, hop).is_empty(), "{hop}: {res}");
    }
    // The front adds nothing of its own beyond HTTP framing.
    let head = res.split("\r\n\r\n").next().unwrap();
    for line in head.lines().skip(1) {
        let name = line.split_once(": ").unwrap().0.to_ascii_lowercase();
        assert!(
            [
                "set-cookie",
                "x-dup",
                "content-type",
                "content-length",
                "date",
                "connection"
            ]
            .contains(&name.as_str()),
            "unexpected header {line}"
        );
    }
    assert_eq!(header_lines(&res, "connection"), ["close"]);
    assert_eq!(body_of(&res), "cookies");
}

#[tokio::test]
async fn request_headers_are_forwarded_with_client_address_from_the_socket() {
    let addr = setup(Fake::default(), None).await;
    let res = raw(
        addr,
        "PATCH /api/things/a%2Fb?x=1&x=%20 HTTP/1.1\r\n\
         Host: octipus.example:8080\r\n\
         X-Forwarded-For: 6.6.6.6\r\n\
         X-Real-IP: 6.6.6.6\r\n\
         X-Forwarded-Host: evil.example\r\n\
         X-Forwarded-Proto: https\r\n\
         Cookie: session_token=s\r\n\
         X-Multi: 1\r\n\
         X-Multi: 2\r\n\
         Connection: close, X-Hop\r\n\
         X-Hop: secret\r\n\
         Keep-Alive: timeout=5\r\n\
         TE: trailers\r\n\
         Content-Length: 4\r\n\
         \r\n\
         body",
    )
    .await;
    let echoed: serde_json::Value = serde_json::from_str(body_of(&res)).unwrap();
    let headers: Vec<(String, String)> = serde_json::from_value(echoed["headers"].clone()).unwrap();
    let get = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    assert_eq!(echoed["body"], "body");
    assert_eq!(get("host"), ["octipus.example:8080"]);
    assert_eq!(get("x-forwarded-for"), ["127.0.0.1"]);
    assert_eq!(get("x-real-ip"), ["127.0.0.1"]);
    assert_eq!(get("x-forwarded-host"), ["octipus.example:8080"]);
    assert_eq!(get("x-forwarded-proto"), ["https, http"]);
    assert_eq!(get("cookie"), ["session_token=s"]);
    assert_eq!(get("x-multi"), ["1", "2"]);
    for hop in ["x-hop", "keep-alive", "te"] {
        assert!(get(hop).is_empty(), "{hop}: {headers:?}");
    }
}

#[tokio::test]
async fn method_path_and_query_bytes_reach_the_upstream_unchanged() {
    let upstream = Router::new()
        .fallback(|req: Request| async move { format!("{} {}", req.method(), req.uri()) });
    let addr = front(spawn(upstream).await, None).await;
    let res = raw(
        addr,
        "DELETE /v1/x%2Fy/%7Ez?a=1&b=%2B+&a=2 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(body_of(&res), "DELETE /v1/x%2Fy/%7Ez?a=1&b=%2B+&a=2");
}

#[tokio::test]
async fn dead_upstream_is_a_502_with_json_error_and_a_metric() {
    // Bound but never listening: connects get RST, and unlike a dropped
    // listener no concurrent test or lane can take the port meanwhile.
    let dead = tokio::net::TcpSocket::new_v4().unwrap();
    dead.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let dead_addr = dead.local_addr().unwrap();
    // Listeners elsewhere in the suite bind with SO_REUSEADDR; the port must
    // still be refused to them while `dead` lives.
    for ip in ["127.0.0.1", "0.0.0.0"] {
        let contender = tokio::net::TcpSocket::new_v4().unwrap();
        contender.set_reuseaddr(true).unwrap();
        let competing_addr = SocketAddr::new(ip.parse().unwrap(), dead_addr.port());
        let error = contender.bind(competing_addr).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    }
    let error = within(
        "reserved upstream refuses connections",
        TcpStream::connect(dead_addr),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    let addr = front(dead_addr, None).await;
    let res = raw(
        addr,
        "GET /api/sessions HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(res.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{res}");
    assert_eq!(header_lines(&res, "content-type"), ["application/json"]);
    assert_eq!(body_of(&res), r#"{"error":"upstream unavailable"}"#);

    let metrics = raw(
        addr,
        "GET /metrics HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(
        metrics.contains(r#"upstream_errors_total{kind="connect"} 1"#),
        "{metrics}"
    );
    assert!(
        metrics.contains(r#"http_requests_total{route_kind="proxied",status="502"} 1"#),
        "{metrics}"
    );
}

#[tokio::test]
async fn websocket_frames_subprotocol_cookies_and_close_codes_pass_through() {
    let (closed_tx, mut closed_rx) = mpsc::unbounded_channel();
    let fake = Fake {
        ws_closed: Some(closed_tx),
        ..Fake::default()
    };
    let addr = setup(fake, None).await;

    let connect = |cookie: &'static str| {
        let mut req = format!("ws://{addr}/ws/echo")
            .into_client_request()
            .unwrap();
        let h = req.headers_mut();
        h.insert(
            "sec-websocket-protocol",
            "other, octipus.v1".parse().unwrap(),
        );
        h.insert(header::COOKIE, cookie.parse().unwrap());
        tokio_tungstenite::connect_async(req)
    };

    // Upstream-initiated close with an application code.
    let (mut ws, res) = within("ws handshake", Box::pin(connect("session_token=abc")))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(res.headers()["sec-websocket-protocol"], "octipus.v1");
    assert_eq!(next(&mut ws).await, Message::text("session_token=abc"));
    ws.send(Message::text("hello")).await.unwrap();
    assert_eq!(next(&mut ws).await, Message::text("hello"));
    ws.send(Message::binary(vec![0u8, 159, 255])).await.unwrap();
    assert_eq!(next(&mut ws).await, Message::binary(vec![0u8, 159, 255]));
    ws.send(Message::Ping(Bytes::from_static(b"p")))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await, Message::Pong(Bytes::from_static(b"p")));
    ws.send(Message::text("close-me")).await.unwrap();
    let Message::Close(Some(frame)) = next(&mut ws).await else {
        panic!("expected a close frame");
    };
    assert_eq!(u16::from(frame.code), 4403);
    assert_eq!(frame.reason.as_str(), "not hosting");

    // Client-initiated close reaches the upstream with code and reason.
    let (mut ws, _) = within("ws handshake", Box::pin(connect("session_token=def")))
        .await
        .unwrap();
    assert_eq!(next(&mut ws).await, Message::text("session_token=def"));
    ws.close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: 4000.into(),
        reason: "bye".into(),
    }))
    .await
    .unwrap();
    let closed = within("upstream saw close", closed_rx.recv())
        .await
        .unwrap();
    assert_eq!(closed, (4000, "bye".to_owned()));
    // The front then closes the client's side too.
    while let Some(Ok(_)) = within("client side closed", ws.next()).await {}
}

#[tokio::test]
async fn refused_upgrade_answer_is_relayed_as_is() {
    let addr = setup(Fake::default(), None).await;
    let err = within(
        "refused handshake",
        Box::pin(tokio_tungstenite::connect_async(format!(
            "ws://{addr}/ws/refuse"
        ))),
    )
    .await
    .unwrap_err();
    let tokio_tungstenite::tungstenite::Error::Http(res) = err else {
        panic!("expected an HTTP refusal, got {err:?}");
    };
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(res.body().as_deref(), Some(&b"not hosting"[..]));
}

async fn next<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>) -> Message
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    within("ws frame", ws.next()).await.unwrap().unwrap()
}

fn web_dist() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("secret.txt"), "TOP SECRET").unwrap();
    let dist = root.path().join("dist");
    std::fs::create_dir_all(dist.join("assets")).unwrap();
    std::fs::create_dir_all(dist.join("api")).unwrap();
    std::fs::write(dist.join("index.html"), "<!doctype html>app").unwrap();
    std::fs::write(dist.join("assets/app.js"), "console.log(1)").unwrap();
    std::fs::write(dist.join("api/no-such-group"), "shadow").unwrap();
    std::fs::write(dist.join("gateway"), "shadow").unwrap();
    (root, dist)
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

/// The fake upstream echoes JSON with a `headers` key.
fn proxied(res: &str) -> bool {
    body_of(res).starts_with(r#"{"body""#) || body_of(res).starts_with(r#"{"headers""#)
}

#[tokio::test]
async fn web_dist_files_and_spa_routes_are_served_but_backend_prefixes_win() {
    let (_root, dist) = web_dist();
    let addr = setup(Fake::default(), Some(dist)).await;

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

    // A missing asset, a non-GET and backend prefixes go to Node even when
    // web/dist has a file of that name.
    for (method, path) in [
        ("GET", "/assets/missing.js"),
        ("POST", "/login"),
        ("GET", "/api/no-such-group"),
    ] {
        let res = fetch(addr, method, path).await;
        assert!(proxied(&res), "{method} {path}: {res}");
    }
    // D14: the gateway socket is Rust's; without a gateway it is a native 404.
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
    assert!(
        metrics.contains(r#"http_requests_total{route_kind="proxied",status="200"} 3"#),
        "{metrics}"
    );
}

#[tokio::test]
async fn path_traversal_never_reads_outside_web_dist() {
    let (_root, dist) = web_dist();
    let addr = setup(Fake::default(), Some(dist)).await;
    for path in [
        "/../secret.txt",
        "/assets/../../secret.txt",
        "/%2e%2e/secret.txt",
        "/assets/%2E%2E/%2E%2E/secret.txt",
        "/..%2fsecret.txt",
        "/../secret",
    ] {
        let res = fetch(addr, "GET", path).await;
        assert!(!res.contains("TOP SECRET"), "{path}: {res}");
    }
}

#[tokio::test]
async fn static_serving_is_off_without_web_dist() {
    let addr = setup(Fake::default(), None).await;
    let res = fetch(addr, "GET", "/login").await;
    assert!(proxied(&res), "{res}");
}

/// Node destroys the socket of an upgrade to an unknown path without an HTTP
/// answer (src/api/http/serve.ts); the front can only answer 502.
#[tokio::test]
async fn upgrade_dropped_by_upstream_without_answer_is_a_502() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            drop(socket);
        }
    });
    let addr = front(upstream_addr, None).await;
    // The client connection stays open after the 502 (it asked for
    // `Connection: Upgrade`, not `close`): read until the JSON body ended.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            b"GET /ws/unknown HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
              Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();
    let mut res = Vec::new();
    while !res.ends_with(b"}") {
        let mut buf = [0u8; 1024];
        let n = within("502 answer", stream.read(&mut buf)).await.unwrap();
        assert_ne!(n, 0, "closed early: {}", String::from_utf8_lossy(&res));
        res.extend_from_slice(&buf[..n]);
    }
    let res = String::from_utf8(res).unwrap();
    assert!(res.starts_with("HTTP/1.1 502 Bad Gateway\r\n"), "{res}");
    assert_eq!(body_of(&res), r#"{"error":"upstream unavailable"}"#);
}
