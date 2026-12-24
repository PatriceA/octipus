//! Custom-row settings must reach the HTTP wire, not only `prepare()`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use octipus_models::{CustomEndpoint, Dialect, Message, Provider, Request, collect};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::oneshot;

struct Server {
    url: String,
    request: oneshot::Receiver<(String, BTreeMap<String, String>, Value)>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One HTTP/1.1 request: path, lower-cased headers, JSON body.
async fn read_request(socket: &mut TcpStream) -> (String, BTreeMap<String, String>, Value) {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    let (head, body) = loop {
        let n = socket.read(&mut buf).await.unwrap();
        assert_ne!(n, 0, "request ended early");
        raw.extend_from_slice(&buf[..n]);
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8(raw[..end].to_vec()).unwrap();
            let len = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if raw.len() >= end + 4 + len {
                break (
                    head,
                    serde_json::from_slice(&raw[end + 4..end + 4 + len]).unwrap(),
                );
            }
        }
    };
    let mut lines = head.lines();
    let path = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let headers = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_lowercase(), value.trim().to_owned())
        })
        .collect();
    (path, headers, body)
}

impl Server {
    async fn start(dialect: Dialect, stream: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, request) = oneshot::channel();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (path, headers, body) = read_request(&mut socket).await;
            tx.send((path, headers, body)).unwrap();
            let reply = match (dialect, stream) {
                (Dialect::Gemini, _) => {
                    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]})
                }
                (Dialect::Anthropic, false) => {
                    json!({"id":"qa","model":"m","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}})
                }
                (Dialect::OpenAi, false) => {
                    json!({"model":"m","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]})
                }
                _ => {
                    json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})
                }
            };
            let payload = if dialect == Dialect::Anthropic && stream {
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned()
            } else if stream {
                format!("data: {reply}\n\n")
            } else {
                reply.to_string()
            };
            let content_type = if stream {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        Self { url, request, task }
    }
}

fn request() -> Request {
    Request {
        model: "m".into(),
        messages: vec![Message::user("hi")],
        ..Request::default()
    }
}

#[tokio::test]
async fn custom_auth_and_override_reach_whole_and_stream_http_requests() {
    for (name, dialect) in [
        ("custom-openai", Dialect::OpenAi),
        ("custom-anthropic", Dialect::Anthropic),
        ("custom-gemini", Dialect::Gemini),
    ] {
        for auth in [
            json!({"type":"bearer"}),
            json!({"type":"header","headerName":"api-key"}),
            json!({"type":"query","paramName":"api_key"}),
        ] {
            for stream in [false, true] {
                let mut server = Server::start(dialect, stream).await;
                // Public synthetic test value, identical to the Node peer fixture.
                let provider = Provider::new(name, dialect, &server.url, Some("test-key".into()))
                    .unwrap()
                    .with_custom(CustomEndpoint::from_metadata(&json!({
                        "auth":auth, "pathOverride":"/qa?tenant=isolated",
                        "extraHeaders":{"X-Tenant":"isolated"}
                    })))
                    .with_timeouts(Duration::from_secs(5), Duration::from_secs(5));
                let req = request();
                let prepared = provider.prepare(&req, stream).unwrap();
                let result = if stream {
                    collect(&mut provider.stream(&req).await.unwrap(), &req, |_| {})
                        .await
                        .unwrap()
                } else {
                    provider.complete(&req).await.unwrap()
                };
                assert_eq!(result.content, "ok", "{name} {auth} stream={stream}");
                let (path, headers, body) = (&mut server.request).await.unwrap();
                assert_eq!(body, prepared.body);
                assert_eq!(headers["x-tenant"], "isolated");
                assert_eq!(headers["content-type"], "application/json");
                let mut expected = if dialect == Dialect::OpenAi {
                    "/qa/chat/completions?tenant=isolated"
                } else {
                    "/qa?tenant=isolated"
                }
                .to_owned();
                match auth["type"].as_str().unwrap() {
                    "bearer" => assert_eq!(headers["authorization"], "Bearer test-key"),
                    "header" => assert_eq!(headers["api-key"], "test-key"),
                    _ => expected.push_str("&api_key=test-key"),
                }
                if dialect == Dialect::Gemini && stream {
                    expected.push_str("&alt=sse");
                }
                assert_eq!(path, expected, "{name} {auth} stream={stream}");
                if dialect == Dialect::Anthropic {
                    assert_eq!(headers["x-api-key"], "test-key");
                    assert_eq!(headers["anthropic-version"], "2023-06-01");
                }
                if dialect == Dialect::OpenAi && auth["type"] != "bearer" {
                    assert_eq!(headers["authorization"], "Bearer unused");
                }
            }
        }
    }
}

/// The endpoint as `llama-server` and `vLLM` print it, with `/v1`, and without.
#[tokio::test]
async fn an_endpoint_with_or_without_v1_reaches_the_same_path() {
    for (suffix, custom, expected) in [
        ("", json!({}), "/v1/chat/completions"),
        ("/v1", json!({}), "/v1/chat/completions"),
        ("/v1/", json!({}), "/v1/chat/completions"),
        ("/api/v1", json!({}), "/api/v1/chat/completions"),
        (
            "/v1",
            json!({"pathOverride": "/x/chat/completions"}),
            "/v1/x/chat/completions",
        ),
    ] {
        let mut server = Server::start(Dialect::OpenAi, false).await;
        let provider = Provider::new(
            "custom-openai",
            Dialect::OpenAi,
            format!("{}{suffix}", server.url),
            None,
        )
        .unwrap()
        .with_custom(CustomEndpoint::from_metadata(&custom));
        provider.complete(&request()).await.unwrap();
        let (path, ..) = (&mut server.request).await.unwrap();
        assert_eq!(path, expected, "{suffix} {custom}");
    }
}

/// Chat templates such as Qwen's take one system message, at the front.
#[test]
fn a_custom_model_gets_one_system_message_at_the_front() {
    let sent = |provider: &str, model: &str, messages: Vec<Message>| {
        let req = Request {
            model: model.into(),
            messages,
            ..Request::default()
        };
        Provider::new(provider, Dialect::OpenAi, "http://x/v1", None)
            .unwrap()
            .prepare(&req, false)
            .unwrap()
            .body["messages"]
            .clone()
    };
    let turn = || {
        vec![
            Message::system("shared"),
            Message::system("own"),
            Message::user("hi"),
            Message::system("summary"),
            Message::user("go on"),
        ]
    };
    assert_eq!(
        sent("custom-openai", "qwen3.8-27b", turn()),
        json!([
            {"role": "system", "content": "shared\n\nown\n\nsummary"},
            {"role": "user", "content": "hi"},
            {"role": "user", "content": "go on"},
        ])
    );
    let plain = sent("custom-openai", "m", vec![Message::user("hi")]);
    assert_eq!(plain, json!([{"role": "user", "content": "hi"}]));
    // Claude's cache breakpoints need the messages as they are.
    for (provider, model) in [("custom-openai", "claude-x"), ("litellm", "qwen3.8-27b")] {
        let messages = sent(provider, model, turn());
        assert_eq!(messages.as_array().unwrap().len(), 5, "{provider} {model}");
    }
}

#[test]
fn benchmark_custom_request_preparation() {
    let started = Instant::now();
    let req = request();
    let mut count = 0;
    for (name, dialect) in [
        ("custom-openai", Dialect::OpenAi),
        ("custom-anthropic", Dialect::Anthropic),
        ("custom-gemini", Dialect::Gemini),
    ] {
        let provider = Provider::new(name, dialect, "https://gw.test", None)
            .unwrap()
            .with_custom(CustomEndpoint::default());
        for _ in 0..256 {
            for stream in [false, true] {
                assert!(provider.prepare(&req, stream).unwrap().body.is_object());
                count += 1;
            }
        }
    }
    assert_eq!(count, 1536);
    println!(
        "Prepared {count} custom requests in {:?}; informational, no timing threshold",
        started.elapsed()
    );
}

/// A query-auth key is part of the URL; transport failures must not echo it.
#[tokio::test]
async fn transport_errors_do_not_disclose_query_credentials() {
    // Keep the address bound without listening so parallel fake providers
    // cannot acquire it while the client is testing connection refusal.
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    // Public synthetic test value.
    let provider = Provider::new(
        "custom-openai",
        Dialect::OpenAi,
        &url,
        Some("qa-secret-key".into()),
    )
    .unwrap()
    .with_custom(CustomEndpoint::from_metadata(
        &json!({"auth":{"type":"query","paramName":"api_key"}}),
    ))
    .with_timeouts(Duration::from_secs(5), Duration::from_secs(5));
    let req = request();
    let whole = provider.complete(&req).await.err().unwrap();
    let stream = provider.stream(&req).await.err().unwrap();
    for err in [whole, stream] {
        assert_eq!(err.code.as_deref(), Some("ECONNREFUSED"), "{err:?}");
        assert!(!err.message.contains("qa-secret-key"), "{}", err.message);
        assert!(!err.message.contains("api_key="), "{}", err.message);
    }
}

/// Node checks the SDK error's structured `error` object too, so a 400 that
/// names `stream_options` only in `param` still triggers the one retry.
#[tokio::test]
async fn structured_stream_usage_rejection_retries_without_stream_options() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut bodies = Vec::new();
        for reply in [
            (
                "400 Bad Request",
                "application/json",
                json!({"error":{"message":"Unrecognized request argument","param":"stream_options","code":null}}).to_string(),
            ),
            (
                "200 OK",
                "text/event-stream",
                format!(
                    "data: {}\n\n",
                    json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]})
                ),
            ),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            bodies.push(read_request(&mut socket).await.2);
            let (status, content_type, payload) = reply;
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        bodies
    });
    let provider = Provider::new(
        "custom-openai",
        Dialect::OpenAi,
        &url,
        Some("test-key".into()),
    )
    .unwrap()
    .with_custom(CustomEndpoint::from_metadata(
        &json!({"auth":{"type":"bearer"}}),
    ))
    .with_timeouts(Duration::from_secs(5), Duration::from_secs(5));
    let req = request();
    let result = collect(&mut provider.stream(&req).await.unwrap(), &req, |_| {})
        .await
        .unwrap();
    assert_eq!(result.content, "ok");
    let bodies = task.await.unwrap();
    assert!(bodies[0].get("stream_options").is_some());
    assert!(bodies[1].get("stream_options").is_none());
}

/// A PDF for the `gemini` provider goes to the native endpoint beside the
/// compatible one its row names, with Google's key header.
#[tokio::test]
async fn gemini_sends_a_pdf_to_its_native_endpoint() {
    use octipus_models::{GEMINI_COMPAT_PATH, Media, MediaKind};
    let mut server = Server::start(Dialect::Gemini, false).await;
    let base = format!("{}{GEMINI_COMPAT_PATH}", server.url);
    let provider = Provider::new("gemini", Dialect::OpenAi, base, Some("k".into())).unwrap();
    let mut req = request();
    req.messages[0].media.push(Media {
        kind: MediaKind::Document,
        mime_type: "application/pdf".into(),
        path: None,
        data: Some("JVBERg==".into()),
        pages: Some(1),
    });
    let answer = provider.complete(&req).await.unwrap();
    assert_eq!(answer.content, "ok");
    let (path, headers, body) = (&mut server.request).await.unwrap();
    assert_eq!(path, "/v1beta/models/m:generateContent");
    assert_eq!(headers["x-goog-api-key"], "k");
    assert!(!headers.contains_key("authorization"));
    assert!(body.to_string().contains("inline_data"));
    (&mut server.task).await.unwrap();
}
