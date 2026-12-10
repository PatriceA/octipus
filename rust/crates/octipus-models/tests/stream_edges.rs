//! What the fake provider does not send: streams cut off mid-call, frames
//! split at arbitrary bytes, errors and garbage mid-stream, refused
//! connections, idle streams, and the request bodies each dialect sends.
//! A one-shot raw HTTP server writes the canned bytes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use octipus_models::{
    ClassifiedError, Completion, Dialect, FailoverReason as F, Message, OllamaOptions, Provider,
    RecoveryAction as R, Request, ToolChoice, ToolSpec, collect,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// Serve one request: answer `status` with `parts` written one by one (a pause
/// between them, so the client reads them separately; an empty part stalls for
/// two seconds), then close. Resolves to the request body.
async fn serve(
    status: u16,
    headers: &str,
    parts: Vec<Vec<u8>>,
) -> (String, oneshot::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let headers = headers.to_owned();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 8192];
        let body = loop {
            let n = sock.read(&mut buf).await.unwrap();
            req.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&req).into_owned();
            if let Some(end) = text.find("\r\n\r\n") {
                let len = text[..end]
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if req.len() >= end + 4 + len {
                    break req[end + 4..end + 4 + len].to_vec();
                }
            }
        };
        let _ = tx.send(serde_json::from_slice(&body).unwrap());
        let head = format!("HTTP/1.1 {status} X\r\nconnection: close\r\n{headers}\r\n");
        sock.write_all(head.as_bytes()).await.unwrap();
        for part in parts {
            if part.is_empty() {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            sock.write_all(&part).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    (url, rx)
}

fn sse(events: &[&str]) -> Vec<Vec<u8>> {
    events
        .iter()
        .map(|e| format!("data: {e}\n\n").into_bytes())
        .collect()
}

fn req() -> Request {
    Request {
        model: "m".into(),
        messages: vec![Message::user("hi")],
        ..Request::default()
    }
}

/// Ollama pinned to native `/api/chat` (a context window set); `/v1` is the `OpenAI` dialect.
fn native_ollama(p: Provider) -> Provider {
    p.with_ollama(OllamaOptions {
        context_length: Some(1_000_000),
        ..OllamaOptions::default()
    })
}

fn provider(url: &str, dialect: Dialect) -> Provider {
    native_ollama(Provider::new("p", dialect, url, None).unwrap())
}

async fn streamed(url: &str, dialect: Dialect) -> Result<Completion, ClassifiedError> {
    let p = provider(url, dialect);
    collect(&mut p.stream(&req()).await?, &req(), |_| {}).await
}

const SSE: &str = "content-type: text/event-stream\r\n";
const NDJSON: &str = "content-type: application/x-ndjson\r\n";

/// Informational local throughput sample; correctness is deterministic and
/// timing has no pass/fail threshold. Run explicitly with --ignored --nocapture.
#[tokio::test]
#[ignore = "informational stream collection benchmark"]
async fn benchmark_collect_coalesced_frames() {
    let frame = "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n";
    let payload = format!("{}data: [DONE]\n\n", frame.repeat(1024));
    let (url, _) = serve(200, SSE, vec![payload.into_bytes()]).await;
    let start = std::time::Instant::now();
    let c = streamed(&url, Dialect::OpenAi).await.unwrap();
    assert_eq!(c.content, "x".repeat(1024));
    assert!(c.tool_calls.is_empty());
    println!("collect 1024 coalesced SSE frames: {:?}", start.elapsed());
}

#[tokio::test]
async fn openai_interleaved_tool_indices_keep_arguments_and_usage_separate() {
    let frames = [
        json!({"choices":[{"delta":{"tool_calls":[
            {"index":3,"id":"a","function":{"name":"first","arguments":"{\"x\":"}},
            {"index":8,"id":"b","function":{"name":"second","arguments":"{\"y\":"}}
        ]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[
            {"index":8,"function":{"arguments":"2}"}},
            {"index":3,"function":{"arguments":"1}"}}
        ]},"finish_reason":"tool_calls"}]}),
        json!({"id":"request-1","model":"actual-model","choices":[],
            "usage":{"prompt_tokens":0,"completion_tokens":0}}),
    ];
    let strings: Vec<_> = frames.iter().map(Value::to_string).collect();
    let refs: Vec<_> = strings.iter().map(String::as_str).collect();
    let (url, _) = serve(200, SSE, sse(&refs)).await;
    let c = streamed(&url, Dialect::OpenAi).await.unwrap();
    let calls: Vec<_> = c
        .tool_calls
        .iter()
        .map(|t| (t.id.as_str(), t.name.as_str(), t.arguments.clone()))
        .collect();
    assert_eq!(
        calls,
        [
            ("a", "first", json!({"x":1})),
            ("b", "second", json!({"y":2}))
        ]
    );
    assert_eq!(c.finish_reason, "tool_calls");
    assert_eq!(
        (c.model.as_str(), c.request_id.as_deref()),
        ("actual-model", Some("request-1"))
    );
    assert!(c.usage.available);
    assert_eq!(c.usage.total_tokens, 0);
}

#[tokio::test]
async fn openai_multiline_data_and_comments_preserve_text() {
    let (url, _) = serve(200, SSE, vec![
        b": heartbeat\r\nevent: message\r\ndata: {\"choices\":\r\ndata: [{\"delta\":{\"content\":\"ok\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n".to_vec(),
    ]).await;
    let c = streamed(&url, Dialect::OpenAi).await.unwrap();
    assert_eq!(c.content, "ok");
    assert!(!c.usage.available);
}

#[tokio::test]
async fn invalid_whole_response_is_classified_for_every_dialect() {
    for dialect in [Dialect::OpenAi, Dialect::Anthropic, Dialect::Ollama] {
        let (url, _) = serve(
            200,
            "content-type: application/json\r\n",
            vec![b"{broken".to_vec()],
        )
        .await;
        let e = provider(&url, dialect).complete(&req()).await.unwrap_err();
        assert_eq!((e.reason, e.recovery), (F::InvalidResponse, R::RetryNow));
        assert_eq!(e.provider_hint.as_deref(), Some("p"));
        assert!(e.message.starts_with("Provider returned invalid JSON:"));
    }
}

#[tokio::test]
async fn native_error_body_truncates_unicode_at_character_boundary() {
    let text = "é".repeat(501);
    // First-party Anthropic and Ollama keep 500 characters; any other name on
    // the Anthropic wire is custom-anthropic (`extractErrorMessage`: 300).
    for (name, dialect, kept) in [
        ("anthropic", Dialect::Anthropic, 500),
        ("p", Dialect::Ollama, 500),
        ("p", Dialect::Anthropic, 300),
    ] {
        let (url, _) = serve(
            503,
            "content-type: text/plain\r\n",
            vec![text.as_bytes().to_vec()],
        )
        .await;
        let p = native_ollama(Provider::new(name, dialect, url, None).unwrap());
        let e = p.complete(&req()).await.unwrap_err();
        assert_eq!((e.reason, e.status), (F::ProviderDown, Some(503)), "{name}");
        assert_eq!(e.message, "é".repeat(kept), "{name}");
    }
}

#[tokio::test]
async fn openai_stream_cut_mid_arguments_is_repaired() {
    let (url, _) = serve(200, SSE, sse(&[
        r#"{"choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"write","arguments":"{\"path\":\"a.md\",\"content\":\"line one\\nli"}}]}}]}"#,
    ])).await;
    let c = streamed(&url, Dialect::OpenAi).await.unwrap();
    assert_eq!(
        c.tool_calls[0].arguments,
        json!({ "path": "a.md", "content": "line one\nli" })
    );
    // No finish chunk and no usage arrived: Node's defaults.
    assert_eq!(c.finish_reason, "stop");
    assert!(!c.usage.available);
}

#[tokio::test]
async fn openai_frames_split_at_any_byte() {
    let event = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"h\u{e9}llo\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n";
    let bytes = event.as_bytes();
    let cut = event.find('\u{e9}').unwrap() + 1; // inside the two-byte é
    let (url, _) = serve(
        200,
        SSE,
        vec![
            bytes[..7].to_vec(),
            bytes[7..cut].to_vec(),
            bytes[cut..].to_vec(),
        ],
    )
    .await;
    assert_eq!(
        streamed(&url, Dialect::OpenAi).await.unwrap().content,
        "h\u{e9}llo"
    );
}

#[tokio::test]
async fn openai_ignores_what_follows_done() {
    let (url, _) = serve(
        200,
        SSE,
        sse(&[
            r#"{"choices":[{"index":0,"delta":{"content":"ok"}}]}"#,
            "[DONE]",
            "not json",
        ]),
    )
    .await;
    assert_eq!(streamed(&url, Dialect::OpenAi).await.unwrap().content, "ok");
}

#[tokio::test]
async fn openai_error_mid_stream_is_classified_after_the_text_so_far() {
    let (url, _) = serve(
        200,
        SSE,
        sse(&[
            r#"{"choices":[{"index":0,"delta":{"content":"partial"}}]}"#,
            r#"{"error":{"message":"Rate limit reached","code":"rate_limit_exceeded"}}"#,
        ]),
    )
    .await;
    let p = provider(&url, Dialect::OpenAi);
    let mut s = p.stream(&req()).await.unwrap();
    assert_eq!(
        s.next().await.unwrap().unwrap().content.as_deref(),
        Some("partial")
    );
    let err = s.next().await.unwrap().unwrap_err();
    assert_eq!(
        (err.reason, err.recovery, err.code.as_deref()),
        (F::RateLimit, R::RetryBackoff, Some("rate_limit_exceeded"))
    );
    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn openai_garbage_in_stream_is_invalid_response() {
    let (url, _) = serve(200, SSE, sse(&["{not json"])).await;
    let err = streamed(&url, Dialect::OpenAi).await.unwrap_err();
    assert_eq!(
        (err.reason, err.recovery),
        (F::InvalidResponse, R::RetryNow)
    );
}

#[tokio::test]
async fn openai_unrepairable_arguments_are_tool_call_invalid() {
    let (url, _) = serve(200, SSE, sse(&[
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"t","arguments":"{\"a\":1}}"}}]},"finish_reason":"tool_calls"}]}"#,
    ])).await;
    let err = streamed(&url, Dialect::OpenAi).await.unwrap_err();
    assert_eq!(
        (err.reason, err.recovery),
        (F::ToolCallInvalid, R::RetryNow)
    );
    assert!(
        err.message
            .starts_with("Malformed tool call JSON from p for tool \"t\""),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn openai_no_choices_is_invalid_response() {
    let (url, _) = serve(
        200,
        "content-type: application/json\r\n",
        vec![br#"{"id":"x","choices":[]}"#.to_vec()],
    )
    .await;
    let err = provider(&url, Dialect::OpenAi)
        .complete(&req())
        .await
        .unwrap_err();
    assert_eq!(err.reason, F::InvalidResponse);
    assert_eq!(
        err.message,
        "Provider returned empty response (no choices) for model m"
    );
}

#[tokio::test]
async fn retry_after_is_kept() {
    // `x-should-retry: false`: the SDK answers with the 429 instead of waiting it out.
    let (url, _) = serve(
        429,
        "content-type: application/json\r\nretry-after: 3\r\nx-should-retry: false\r\n",
        vec![br#"{"error":{"message":"slow down"}}"#.to_vec()],
    )
    .await;
    let err = provider(&url, Dialect::OpenAi)
        .complete(&req())
        .await
        .unwrap_err();
    assert_eq!(
        (err.reason, err.retry_after_ms, err.message.as_str()),
        (F::RateLimit, Some(3000), "429 slow down")
    );
}

#[tokio::test]
async fn anthropic_error_event_aborts_the_stream() {
    let (url, _) = serve(200, SSE, vec![
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\n".to_vec(),
        b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n".to_vec(),
    ]).await;
    let err = streamed(&url, Dialect::Anthropic).await.unwrap_err();
    assert_eq!((err.reason, err.recovery), (F::Unknown, R::RetryNow));
    assert_eq!(err.message, "custom-anthropic stream error: Overloaded");
}

#[tokio::test]
async fn anthropic_stream_cut_before_message_delta_keeps_the_text() {
    let (url, _) = serve(200, SSE, vec![
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"m\",\"usage\":{\"input_tokens\":5}}}\n\n".to_vec(),
        b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half an ans\"}}\n\n".to_vec(),
        b"event: ping\ndata: {\"type\":\"ping\"}\n\n".to_vec(),
    ]).await;
    let c = streamed(&url, Dialect::Anthropic).await.unwrap();
    assert_eq!(
        (
            c.content.as_str(),
            c.finish_reason.as_str(),
            c.usage.available
        ),
        ("half an ans", "stop", false)
    );
}

#[tokio::test]
async fn anthropic_usage_folds_cache_counters_and_maps_stop_reason() {
    let (url, _) = serve(200, SSE, vec![
        b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-x\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":90,\"output_tokens\":1}}}\n\n".to_vec(),
        b"event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":7}}\n\n".to_vec(),
        b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_vec(),
    ]).await;
    let c = streamed(&url, Dialect::Anthropic).await.unwrap();
    assert_eq!(c.finish_reason, "length");
    assert_eq!(
        (
            c.usage.input_tokens,
            c.usage.cache_read_tokens,
            c.usage.output_tokens
        ),
        (100, Some(90), 7)
    );
    assert_eq!(
        (c.model.as_str(), c.request_id.as_deref()),
        ("claude-x", Some("msg_1"))
    );
}

#[tokio::test]
async fn ollama_error_line_is_a_provider_failure() {
    let (url, _) = serve(
        200,
        NDJSON,
        vec![
            b"{\"message\":{\"content\":\"a\"},\"done\":false}\n".to_vec(),
            b"{\"error\":\"model runner has unexpectedly stopped\"}\n".to_vec(),
        ],
    )
    .await;
    let err = streamed(&url, Dialect::Ollama).await.unwrap_err();
    assert_eq!((err.reason, err.status), (F::ProviderDown, Some(500)));
    assert_eq!(err.message, "model runner has unexpectedly stopped");
}

#[tokio::test]
async fn ollama_garbage_line_is_invalid_response() {
    let (url, _) = serve(200, NDJSON, vec![b"{\"message\":\n".to_vec()]).await;
    let err = streamed(&url, Dialect::Ollama).await.unwrap_err();
    assert_eq!(err.reason, F::InvalidResponse);
    assert!(
        err.message
            .starts_with("Ollama native stream sent invalid JSON: ")
    );
}

#[tokio::test]
async fn ollama_last_line_without_newline_and_idless_calls() {
    let (url, _) = serve(200, NDJSON, vec![
        b"{\"message\":{\"content\":\"\",\"tool_calls\":[{\"function\":{\"name\":\"a\",\"arguments\":{\"x\":1}}},{\"function\":{\"name\":\"b\",\"arguments\":\"{\\\"y\\\":2}\"}}]},\"done\":true,\"done_reason\":\"stop\",\"prompt_eval_count\":3,\"eval_count\":4}".to_vec(),
    ]).await;
    let c = streamed(&url, Dialect::Ollama).await.unwrap();
    let got: Vec<_> = c
        .tool_calls
        .iter()
        .map(|t| (t.name.as_str(), t.arguments.clone()))
        .collect();
    assert_eq!(got, [("a", json!({ "x": 1 })), ("b", json!({ "y": 2 }))]);
    assert!(c.tool_calls[0].id.ends_with("_0") && c.tool_calls[1].id.ends_with("_1"));
    assert_eq!((c.usage.total_tokens, c.usage.available), (7, true));
}

#[tokio::test]
async fn refused_connection_is_endpoint_unreachable() {
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let err = provider(&format!("http://127.0.0.1:{port}"), Dialect::Ollama)
        .complete(&req())
        .await
        .unwrap_err();
    assert_eq!(
        (err.reason, err.recovery, err.code.as_deref()),
        (F::EndpointUnreachable, R::UserPrompt, Some("ECONNREFUSED"))
    );
    assert!(
        err.message
            .starts_with("Model endpoint unreachable (connection refused, ECONNREFUSED): "),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn idle_stream_times_out() {
    let (url, _) = serve(
        200,
        SSE,
        vec![
            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n".to_vec(),
            Vec::new(),
        ],
    )
    .await;
    let p = provider(&url, Dialect::OpenAi)
        .with_timeouts(Duration::from_secs(5), Duration::from_millis(200));
    let mut s = p.stream(&req()).await.unwrap();
    assert_eq!(
        s.next().await.unwrap().unwrap().content.as_deref(),
        Some("a")
    );
    let err = s.next().await.unwrap().unwrap_err();
    assert_eq!(
        (err.reason, err.recovery),
        (F::NetworkTimeout, R::RetryBackoff),
        "{err:?}"
    );
    assert!(s.next().await.is_none());
}

#[tokio::test]
async fn cross_origin_redirect_does_not_forward_the_key() {
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!(
        "location: http://{}/v1/messages\r\n",
        other.local_addr().unwrap()
    );
    let (url, _) = serve(307, &location, vec![]).await;
    let p = Provider::new("p", Dialect::Anthropic, &url, Some("secret".into())).unwrap();
    let err = p.complete(&req()).await.unwrap_err();
    assert_eq!(err.status, Some(307), "{err:?}");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), other.accept())
            .await
            .is_err(),
        "redirect target was contacted"
    );
}

/// Accept one connection, read the request, never answer.
async fn silent() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 8192];
        while sock.read(&mut buf).await.unwrap_or(0) > 0 {}
    });
    url
}

#[tokio::test]
async fn stream_headers_are_bounded_by_the_request_timeout() {
    let p = provider(&silent().await, Dialect::OpenAi)
        .with_timeouts(Duration::from_millis(200), Duration::from_mins(1));
    let start = std::time::Instant::now();
    let err = p.stream(&req()).await.err().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(
        (err.reason, err.recovery, err.code.as_deref()),
        (F::NetworkTimeout, R::RetryBackoff, Some("ETIMEDOUT")),
        "{err:?}"
    );
}

#[tokio::test]
async fn stream_error_body_is_bounded_by_the_request_timeout() {
    // 500 promising 100 bytes, then sends 7 and stalls.
    let (url, _) = serve(
        500,
        "content-length: 100\r\n",
        vec![b"partial".to_vec(), Vec::new()],
    )
    .await;
    let p = provider(&url, Dialect::Anthropic)
        .with_timeouts(Duration::from_millis(200), Duration::from_mins(1));
    let start = std::time::Instant::now();
    let err = p.stream(&req()).await.err().unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(1500),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        (err.reason, err.recovery),
        (F::NetworkTimeout, R::RetryBackoff),
        "{err:?}"
    );
}

/// The body a provider named `openai` sends for `r` in `dialect`.
async fn sent(dialect: Dialect, r: &Request) -> Value {
    let (url, rx) = serve(200, SSE, vec![]).await;
    let p = native_ollama(Provider::new("openai", dialect, url, Some("k".into())).unwrap());
    let _ = p.stream(r).await;
    rx.await.unwrap()
}

#[tokio::test]
async fn request_bodies_per_dialect() {
    let tool = ToolSpec {
        name: "t".into(),
        description: "d".into(),
        parameters: json!({ "type": "object" }),
        strict: false,
    };
    let call = octipus_models::ToolCall {
        id: "c1".into(),
        name: "t".into(),
        arguments: json!({ "a": 1 }),
    };
    let r = Request {
        model: "o3-mini".into(),
        messages: vec![
            Message::system("one"),
            Message::system("two"),
            Message::user("q"),
            Message::assistant("", vec![call.clone()]),
            Message::tool_result(&call, "r"),
        ],
        tools: vec![tool],
        tool_choice: Some(ToolChoice::Required),
        max_tokens: Some(9),
        temperature: Some(0.2),
        ..Request::default()
    };
    let o = sent(Dialect::OpenAi, &r).await;
    assert_eq!(o["max_completion_tokens"], 9);
    assert!(o.get("temperature").is_none() && o.get("max_tokens").is_none());
    assert_eq!(
        (
            o["stream"].clone(),
            o["stream_options"].clone(),
            o["tool_choice"].clone()
        ),
        (
            json!(true),
            json!({ "include_usage": true }),
            json!("required")
        )
    );
    assert_eq!(
        o["messages"][3],
        json!({ "role": "assistant", "content": null, "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "t", "arguments": "{\"a\":1}" } }] })
    );
    assert_eq!(
        o["messages"][4],
        json!({ "role": "tool", "content": "r", "tool_call_id": "c1" })
    );

    // An Anthropic-shaped endpoint serving a non-Claude model (Node's
    // custom-anthropic): cached system, history breakpoint, forced choice and
    // sampling kept, no tool breakpoint.
    let a = sent(Dialect::Anthropic, &r).await;
    assert_eq!(
        a["system"],
        json!([{ "type": "text", "text": "one\n\ntwo", "cache_control": { "type": "ephemeral" } }])
    );
    assert_eq!(a["tool_choice"], json!({ "type": "any" }));
    assert_eq!(a["temperature"], 0.2);
    assert_eq!(
        a["tools"][0],
        json!({ "name": "t", "description": "d", "input_schema": { "type": "object" } })
    );
    assert_eq!(
        a["messages"],
        json!([
            { "role": "user", "content": [{ "type": "text", "text": "q" }] },
            { "role": "assistant", "content": [{ "type": "tool_use", "id": "c1", "name": "t", "input": { "a": 1 }, "cache_control": { "type": "ephemeral" } }] },
            { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "c1", "content": "r" }] },
        ])
    );

    let l = sent(Dialect::Ollama, &r).await;
    assert_eq!(
        l["options"],
        json!({ "temperature": 0.2, "num_predict": 9, "num_ctx": 1_000_000 })
    );
    assert_eq!(
        l["messages"][3]["tool_calls"],
        json!([{ "function": { "name": "t", "arguments": { "a": 1 } } }])
    );
    assert_eq!(
        l["messages"][4],
        json!({ "role": "tool", "content": "r", "tool_name": "t" })
    );
}
