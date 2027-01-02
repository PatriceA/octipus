//! Independent boundary regressions for request/response fidelity (2c-1b).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use octipus_models::{
    ChunkStream, Dialect, FailoverReason, Message, Provider, Request, Role, StreamChunk, ToolCall,
    ToolCallDelta, collect,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn request(model: &str) -> Request {
    Request {
        model: model.into(),
        messages: vec![Message::user("hello")],
        ..Request::default()
    }
}

#[tokio::test]
async fn empty_deltas_do_not_erase_reasoning_or_completion_metadata() {
    let mut stream = ChunkStream::replay(
        "ollama",
        vec![
            StreamChunk {
                reasoning_content: Some("思考".into()),
                model: Some("actual-model".into()),
                request_id: Some("request-1".into()),
                finish_reason: Some("length".into()),
                provider_raw: Some(
                    json!({"signature":"old", "keep":1})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                ..StreamChunk::default()
            },
            StreamChunk {
                reasoning_content: Some(String::new()),
                model: Some(String::new()),
                request_id: Some(String::new()),
                finish_reason: Some(String::new()),
                ..StreamChunk::default()
            },
            StreamChunk {
                reasoning_content: Some("✓".into()),
                content: Some("answer".into()),
                provider_raw: Some(json!({"signature":null}).as_object().unwrap().clone()),
                ..StreamChunk::default()
            },
        ],
    );
    let mut deltas = Vec::new();
    let result = collect(&mut stream, &request("fallback"), |s| {
        deltas.push(s.to_owned());
    })
    .await
    .unwrap();
    assert_eq!(result.reasoning_content.as_deref(), Some("思考✓"));
    assert_eq!(result.model, "actual-model");
    assert_eq!(result.request_id.as_deref(), Some("request-1"));
    assert_eq!(result.finish_reason, "length");
    assert_eq!(
        result.provider_raw.unwrap(),
        json!({"signature":null,"keep":1})
            .as_object()
            .unwrap()
            .clone()
    );
    assert_eq!(deltas, ["answer"]);
}

#[tokio::test]
async fn explicit_calls_take_precedence_over_template_like_text() {
    let text = "<｜｜DSML｜｜tool_calls>malformed";
    let mut stream = ChunkStream::replay(
        "deepseek",
        vec![
            StreamChunk {
                content: Some(text.into()),
                ..StreamChunk::default()
            },
            StreamChunk {
                tool_call_delta: Some(ToolCallDelta {
                    id: "real".into(),
                    name: Some("lookup".into()),
                    arguments: Some("{}".into()),
                }),
                ..StreamChunk::default()
            },
        ],
    );
    let result = collect(&mut stream, &request("m"), |_| {}).await.unwrap();
    assert_eq!(result.content, text);
    assert_eq!(result.tool_calls.len(), 1);
    assert_eq!(result.tool_calls[0].id, "real");
    assert_eq!(result.tool_calls[0].arguments, json!({}));
}

#[tokio::test]
async fn malformed_template_without_structured_calls_is_retryable() {
    let mut stream = ChunkStream::replay(
        "deepseek",
        vec![StreamChunk {
            content: Some("<｜｜DSML｜｜tool_calls>malformed".into()),
            ..StreamChunk::default()
        }],
    );
    let error = collect(&mut stream, &request("m"), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.reason, FailoverReason::ToolCallInvalid);
    assert_eq!(error.provider_hint.as_deref(), Some("deepseek"));
}

#[tokio::test]
async fn json_object_exemption_does_not_extend_to_json_schema() {
    let text = r#"{"thinking":"private"} visible"#;
    for (format, expected) in [
        (json!({"type":"json_object"}), text),
        (json!({"type":"json_schema"}), "visible"),
    ] {
        let mut req = request("m");
        req.response_format = Some(format);
        let mut stream = ChunkStream::replay(
            "openai",
            vec![StreamChunk {
                content: Some(text.into()),
                ..StreamChunk::default()
            }],
        );
        assert_eq!(
            collect(&mut stream, &req, |_| {}).await.unwrap().content,
            expected
        );
    }
}

/// Finite scripted HTTP peer; joining propagates server assertions to the test.
async fn scripted_peer(
    replies: Vec<(u16, &'static str)>,
) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut bodies = Vec::new();
        for (status, reply) in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            loop {
                let mut buf = [0_u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "request ended before its body");
                bytes.extend_from_slice(&buf[..n]);
                let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&bytes[..end]);
                let len: usize = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|s| s.trim().parse().unwrap())
                    })
                    .unwrap();
                if bytes.len() >= end + 4 + len {
                    bodies.push(serde_json::from_slice(&bytes[end + 4..end + 4 + len]).unwrap());
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                reply.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
        bodies
    });
    (url, task)
}

#[tokio::test]
async fn streaming_retention_retry_removes_both_fields_and_remembers_model() {
    const OK: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    let (url, task) = scripted_peer(vec![
        (
            400,
            r#"{"error":{"message":"Unsupported prompt_cache_options"}}"#,
        ),
        (200, OK),
        (200, OK),
        (200, OK),
    ])
    .await;
    let provider = Provider::new("openai", Dialect::OpenAi, &url, None).unwrap();
    let mut req = request("qa-stream-retention-model");
    req.extra_body
        .insert("prompt_cache_retention".into(), json!("24h"));
    req.extra_body
        .insert("prompt_cache_options".into(), json!({"ttl":86400}));
    for model in [
        "qa-stream-retention-model",
        "qa-stream-retention-model",
        "qa-other-retention-model",
    ] {
        req.model = model.into();
        let mut stream = provider.stream(&req).await.unwrap();
        assert_eq!(
            collect(&mut stream, &req, |_| {}).await.unwrap().content,
            "ok"
        );
    }
    let bodies = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bodies.len(), 4);
    for field in ["prompt_cache_retention", "prompt_cache_options"] {
        assert!(bodies[0].get(field).is_some());
        assert!(bodies[1].get(field).is_none());
        assert!(bodies[2].get(field).is_none());
        assert!(
            bodies[3].get(field).is_some(),
            "fallback must remain model-scoped"
        );
    }
}

#[tokio::test]
async fn unrelated_400_and_retention_500_do_not_trigger_retry() {
    for (status, message) in [
        (400, "invalid messages"),
        (500, "prompt_cache_retention unavailable"),
    ] {
        let reply = if status == 400 {
            r#"{"error":{"message":"invalid messages"}}"#
        } else {
            r#"{"error":{"message":"prompt_cache_retention unavailable"}}"#
        };
        // The SDK retries a 500 twice with the same body; a 400 not at all.
        let sends = if status == 400 { 1 } else { 3 };
        let (url, task) = scripted_peer(vec![(status, reply); sends]).await;
        let provider = Provider::new("openai", Dialect::OpenAi, &url, None).unwrap();
        let mut req = request("qa-retention-error-model");
        req.extra_body
            .insert("prompt_cache_retention".into(), json!("24h"));
        let error = provider
            .stream(&req)
            .await
            .err()
            .expect("must preserve provider failure");
        assert_eq!(error.status, Some(status));
        assert!(error.message.contains(message));
        let bodies = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bodies.len(), sends);
        assert!(
            bodies
                .iter()
                .all(|b| b.get("prompt_cache_retention").is_some())
        );
    }
}

#[tokio::test]
#[ignore = "informational reasoning collection benchmark"]
async fn benchmark_fragmented_reasoning() {
    let start = Instant::now();
    let chunks = vec![
        StreamChunk {
            reasoning_content: Some("思考".into()),
            ..StreamChunk::default()
        };
        10_000
    ];
    let mut stream = ChunkStream::replay("ollama", chunks);
    let result = collect(&mut stream, &request("m"), |_| {}).await.unwrap();
    assert_eq!(result.reasoning_content.unwrap(), "思考".repeat(10_000));
    eprintln!("collect 10000 reasoning fragments: {:?}", start.elapsed());
}

// Expected bytes use JavaScript JSON.stringify, including even-digit ties,
// signed zero, scientific-notation thresholds and integer-index key order.
// Only a whole number of 64 bits keeps its digits, which JavaScript rounds.
const NUMERIC_ARGUMENTS: &str = r#"{"tail":0.167041778564453125,"10":12.3944854736328125,"2":[0.75852203369140625,-0.0,1e-7,1e-6,1e20,1e21,5e-324],"01":9007199254740993}"#;
const JS_ARGUMENTS: &str = r#"{"2":[0.7585220336914062,0,1e-7,0.000001,100000000000000000000,1e+21,5e-324],"10":12.394485473632812,"tail":0.16704177856445312,"01":9007199254740993}"#;

fn with_numeric_call(arguments: Value) -> Request {
    let mut assistant = Message::user("");
    assistant.role = Role::Assistant;
    assistant.tool_calls.push(ToolCall {
        id: "call_numeric".into(),
        name: "calculate".into(),
        arguments,
    });
    let mut tool = Message::user("done");
    tool.role = Role::Tool;
    tool.tool_call_id = Some("call_numeric".into());
    let mut req = request("qa-numeric-model");
    req.messages.extend([assistant, tool]);
    req
}

#[tokio::test]
async fn numeric_argument_ties_reach_http_peer_as_javascript_bytes() {
    const OK: &str = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
    let (url, task) = scripted_peer(vec![(200, OK)]).await;
    let provider = Provider::new("openai", Dialect::OpenAi, &url, None).unwrap();
    let req = with_numeric_call(serde_json::from_str(NUMERIC_ARGUMENTS).unwrap());
    assert_eq!(provider.complete(&req).await.unwrap().content, "ok");
    let bodies = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bodies[0]["messages"][1]["tool_calls"][0]["function"]["arguments"],
        JS_ARGUMENTS
    );
}

#[tokio::test]
async fn collected_numeric_arguments_resend_without_rounding_or_order_drift() {
    // Split inside a decimal token: collect must parse only after reassembly.
    let split = NUMERIC_ARGUMENTS.find("8125").unwrap() + 2;
    let mut stream = ChunkStream::replay(
        "openai",
        vec![
            StreamChunk {
                tool_call_delta: Some(ToolCallDelta {
                    id: "call_numeric".into(),
                    name: Some("calculate".into()),
                    arguments: Some(NUMERIC_ARGUMENTS[..split].into()),
                }),
                ..StreamChunk::default()
            },
            StreamChunk {
                tool_call_delta: Some(ToolCallDelta {
                    id: "call_numeric".into(),
                    name: None,
                    arguments: Some(NUMERIC_ARGUMENTS[split..].into()),
                }),
                ..StreamChunk::default()
            },
        ],
    );
    let completion = collect(&mut stream, &request("m"), |_| {}).await.unwrap();
    assert_eq!(completion.tool_calls.len(), 1);
    let arguments = completion.tool_calls[0].arguments.clone();
    assert_eq!(arguments["01"].as_u64(), Some(9_007_199_254_740_993));
    let provider = Provider::new("openai", Dialect::OpenAi, "http://127.0.0.1", None).unwrap();
    let prepared = provider
        .prepare(&with_numeric_call(arguments), false)
        .unwrap();
    assert_eq!(
        prepared.body["messages"][1]["tool_calls"][0]["function"]["arguments"],
        JS_ARGUMENTS
    );
}

/// The number of a call goes back to the provider as the model wrote it, in
/// the arguments and in what the tool answered.
#[tokio::test]
async fn whole_numbers_go_back_to_the_provider_with_their_digits() {
    const REPLY: &str =
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    let mut asks = Message::user("");
    asks.role = Role::Assistant;
    asks.tool_calls = vec![ToolCall {
        id: "c1".into(),
        name: "get".into(),
        arguments: json!({ "id": 9_007_199_254_740_993_i64, "n": 1.0 }),
    }];
    let mut answer = Message::user(r#"{"next":9007199254740995}"#);
    answer.role = Role::Tool;
    answer.tool_call_id = Some("c1".into());
    answer.name = Some("get".into());
    let mut req = request("m");
    req.messages.extend([asks, answer]);
    for (name, dialect, call) in [
        (
            "openai",
            Dialect::OpenAi,
            r#""arguments":"{\"id\":9007199254740993,\"n\":1}""#,
        ),
        (
            "anthropic",
            Dialect::Anthropic,
            r#""input":{"id":9007199254740993,"n":1}"#,
        ),
        (
            "gemini",
            Dialect::Gemini,
            r#""args":{"id":9007199254740993,"n":1}"#,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut sent = Vec::new();
            let mut buf = [0_u8; 4096];
            // Every body here ends after the tool's answer.
            while !String::from_utf8_lossy(&sent).contains("9007199254740995") {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "{}", String::from_utf8_lossy(&sent));
                sent.extend_from_slice(&buf[..n]);
            }
            let head = format!(
                "HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                REPLY.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(REPLY.as_bytes()).await.unwrap();
            String::from_utf8(sent).unwrap()
        });
        let provider = Provider::new(name, dialect, &url, Some("k".into())).unwrap();
        // Only what is sent matters.
        let _ = provider.stream(&req).await;
        let sent = tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .unwrap()
            .unwrap();
        assert!(sent.contains(call), "{name}: {sent}");
    }
}

#[tokio::test]
async fn openrouter_sampling_no_endpoint_takes_is_dropped_once_that_helps() {
    const OK: &str = r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#;
    const NONE: &str = r#"{"error":{"message":"No endpoints found that can handle the requested parameters. To learn more","code":404}}"#;
    let (url, task) = scripted_peer(vec![
        // Refused without sampling too: an error, and nothing is remembered.
        (404, NONE),
        (404, NONE),
        (404, NONE),
        (200, OK),
        (200, OK),
        (200, OK),
    ])
    .await;
    let provider = Provider::new("openrouter", Dialect::OpenAi, &url, None).unwrap();
    let ask = async |model: &str| {
        let mut req = request(model);
        req.temperature = Some(0.2);
        req.response_format = Some(json!({ "type": "json_object" }));
        provider.complete(&req).await
    };
    assert_eq!(ask("qa/no-sampling").await.unwrap_err().status, Some(404));
    assert_eq!(ask("qa/no-sampling").await.unwrap().content, "ok");
    assert_eq!(ask("qa/no-sampling").await.unwrap().content, "ok");
    assert_eq!(ask("qa/other").await.unwrap().content, "ok");
    let bodies = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    let sent: Vec<bool> = bodies
        .iter()
        .map(|b| b.get("temperature").is_some())
        .collect();
    assert_eq!(sent, [true, false, true, false, false, true]);
    assert!(
        bodies.iter().all(
            |b| b["provider"]["require_parameters"] == true && b["response_format"].is_object()
        )
    );
}
