//! Differential test against the Node providers (tests/provider-peer.ts) over
//! the shared cases in tests/fixtures/provider-parity.json:
//!
//! - `body`: the URL, provider headers and JSON body each provider sends for
//!   the same `CompletionOptions`, whole and streamed (JSON compared
//!   key-order-insensitively; strings such as tool-call `arguments` exactly;
//!   headers are `anthropic-beta`, `x-grok-conv-id` and the case's `headers`,
//!   the API key redacted on both sides);
//! - `response`: the completion each provider returns for the same scripted
//!   reply (the case's `status`, 200 by default), whole or collected from a
//!   stream (reasoning, `providerRaw`, leak recovery, error wording);
//! - `collect`: `collect` over the same chunks (Node's own leak vectors).
//!
//! A case with `rustDeviation` is a Node defect the port fixes (numbered in
//! docs/plans/octipus-known-issues.md): Rust must give the fixed result and
//! Node must still give another.
//!
//! Needs the repository's `node_modules`. Deleted with src/ in phase 6.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::Path;
use std::process::Command;

use octipus_models::{
    CachePacing, CachePolicy, ChunkStream, ClassifiedError, Completion, CustomEndpoint, Dialect,
    Media, MediaKind, Message, OllamaOptions, Provider, Request, Role, StreamChunk, ToolCall,
    ToolCallDelta, ToolChoice, ToolSpec, Usage, collect,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn fixture() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/provider-parity.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn node_results() -> Vec<Value> {
    let root = node_reference();
    let out = Command::new(root.join("node_modules/.bin/tsx"))
        .arg(in_node_reference(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/provider-peer.ts"),
        ))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/provider-parity.json"))
        .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
        .output()
        .expect("the repository's node_modules (tsx) is required");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

// ── Node CompletionOptions → Request ────────────────────────────────────

fn str_of(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

fn message(m: &Value) -> Message {
    let role = match m["role"].as_str().unwrap() {
        "system" => Role::System,
        "user" => Role::User,
        "assistant" => Role::Assistant,
        _ => Role::Tool,
    };
    let mut msg = Message::user(m["content"].as_str().unwrap_or_default());
    msg.role = role;
    msg.tool_calls = m["toolCalls"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| ToolCall {
            id: c["id"].as_str().unwrap().into(),
            name: c["name"].as_str().unwrap().into(),
            arguments: c["arguments"].clone(),
        })
        .collect();
    msg.tool_call_id = str_of(&m["toolCallId"]);
    msg.name = str_of(&m["name"]);
    msg.reasoning_content = str_of(&m["reasoningContent"]);
    msg.provider_raw = m["providerRaw"].as_object().cloned();
    msg.cache_break = m["cacheBreak"] == true;
    msg.media = m["media"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| Media {
            kind: if x["kind"] == "audio" {
                MediaKind::Audio
            } else {
                MediaKind::Image
            },
            mime_type: x["mimeType"].as_str().unwrap().into(),
            data: str_of(&x["data"]),
        })
        .collect();
    msg
}

fn request(o: &Value, fx: &Value) -> Request {
    let resolve = |v: &Value, sets: &str| match v {
        Value::String(name) => fx[sets][name].clone(),
        other => other.clone(),
    };
    let messages = resolve(&o["messages"], "messageSets");
    let tools = resolve(&o["tools"], "toolSets");
    Request {
        model: o["model"].as_str().unwrap().into(),
        messages: messages.as_array().unwrap().iter().map(message).collect(),
        tools: tools
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| ToolSpec {
                name: t["function"]["name"].as_str().unwrap().into(),
                description: t["function"]["description"].as_str().unwrap().into(),
                parameters: t["function"]["parameters"].clone(),
                strict: t["function"]["strict"] == true,
            })
            .collect(),
        tool_choice: o["toolChoice"].as_str().map(|c| match c {
            "required" => ToolChoice::Required,
            "none" => ToolChoice::None,
            _ => ToolChoice::Auto,
        }),
        max_tokens: o["maxTokens"].as_u64().map(|n| u32::try_from(n).unwrap()),
        temperature: o["temperature"].as_f64(),
        top_p: o["topP"].as_f64(),
        stop: o["stopSequences"]
            .as_array()
            .map(|a| a.iter().map(|s| s.as_str().unwrap().to_owned()).collect()),
        response_format: o.get("responseFormat").cloned(),
        extra_body: o["extraBody"].as_object().cloned().unwrap_or_default(),
        cache_policy: o["cachePolicy"].as_str().map(|p| match p {
            "off" => CachePolicy::Off,
            "session" => CachePolicy::Session,
            _ => CachePolicy::Default,
        }),
        cache_scope: str_of(&o["cacheScope"]),
        cache_pacing: o["cachePacing"].as_str().map(|p| {
            if p == "human" {
                CachePacing::Human
            } else {
                CachePacing::Machine
            }
        }),
        history_cache: o["historyCache"].as_bool(),
        shared_tool_count: o["sharedToolCount"]
            .as_u64()
            .map(|n| usize::try_from(n).unwrap()),
        deferred_tools: o["deferredTools"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect(),
        session_id: str_of(&o["sessionId"]),
        user_id: str_of(&o["userId"]),
        endpoint: str_of(&o["endpoint"]),
    }
}

/// The provider a case runs on, at `base` (or its Node base URL).
fn provider(case: &Value, base: Option<&str>) -> Provider {
    let name = case["provider"].as_str().unwrap();
    let (dialect, default_base) = match name {
        "custom-anthropic" => (Dialect::Anthropic, "https://gw.test"),
        "custom-openai" => (Dialect::OpenAi, "https://gw.test"),
        "custom-gemini" => (Dialect::Gemini, "https://gw.test"),
        "litellm" => (Dialect::OpenAi, "http://litellm.test"),
        "ollama" => (Dialect::Ollama, "http://ollama.test"),
        other => Provider::preset(other).unwrap(),
    };
    let mut p = Provider::new(
        name,
        dialect,
        base.unwrap_or(default_base),
        Some("test-key".into()),
    )
    .unwrap()
    .with_anthropic_native(case["env"]["ANTHROPIC_NATIVE_MESSAGES"] != "0");
    if name.starts_with("custom-") {
        let custom = case
            .get("custom")
            .cloned()
            .unwrap_or_else(|| json!({ "auth": { "type": "bearer" } }));
        p = p.with_custom(CustomEndpoint::from_metadata(&custom));
    }
    if let Some(o) = case.get("ollama") {
        p = p.with_ollama(OllamaOptions {
            keep_alive: o["keepAlive"].as_str().unwrap_or("10m").into(),
            context_length: o["contextLength"]
                .as_u64()
                .map(|n| u32::try_from(n).unwrap()),
        });
    }
    p
}

// ── views ───────────────────────────────────────────────────────────────

fn view(c: &Completion) -> Value {
    json!({
        "content": c.content,
        "toolCalls": c.tool_calls.iter().map(|t| json!({ "id": t.id, "name": t.name, "arguments": t.arguments })).collect::<Vec<_>>(),
        "finishReason": c.finish_reason,
        "model": c.model,
        "requestId": c.request_id,
        "reasoningContent": c.reasoning_content,
        "providerRaw": c.provider_raw,
        "usage": { "inputTokens": c.usage.input_tokens, "outputTokens": c.usage.output_tokens, "totalTokens": c.usage.total_tokens, "available": c.usage.available },
    })
}

fn outcome(r: Result<Completion, ClassifiedError>) -> Value {
    match r {
        Ok(c) => view(&c),
        Err(e) => json!({ "error": { "reason": e.reason.as_str(), "message": e.message } }),
    }
}

/// Ollama native call ids embed the turn's clock (`call_<ms>_<n>`); the
/// stamp is masked so only the shape is compared.
fn unstamped(mut v: Value) -> Value {
    for tc in v["toolCalls"].as_array_mut().into_iter().flatten() {
        let id = tc["id"].as_str().unwrap_or_default();
        if let Some((stamp, n)) = id.strip_prefix("call_").and_then(|r| r.split_once('_'))
            && !stamp.is_empty()
            && stamp.bytes().all(|b| b.is_ascii_digit())
        {
            tc["id"] = format!("call_T_{n}").into();
        }
    }
    v
}

/// Node's error without a classification (a raw `SyntaxError`) is compared by message.
fn same_outcome(rust: &Value, node: &Value) -> bool {
    if node["error"]["reason"].is_null() && !node["error"].is_null() {
        return rust["error"]["message"] == node["error"]["message"];
    }
    rust == node
}

/// The fixed result a declared deviation expects: `result` replaces Node's,
/// any other field overrides it.
fn deviation(node: &Value, dev: &Value) -> Value {
    if let Some(result) = dev.get("result") {
        return result.clone();
    }
    let mut expected = node.clone();
    for (k, v) in dev.as_object().unwrap() {
        if k != "issue" {
            expected[k] = v.clone();
        }
    }
    expected
}

/// Node's request with its system messages as one at the front (known issue 93).
fn with_one_system_message(node: &Value) -> Value {
    let mut expected = node.clone();
    let messages = expected["body"]["messages"].as_array_mut().unwrap();
    let texts: Vec<String> = messages
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].as_str().unwrap().to_owned())
        .collect();
    messages.retain(|m| m["role"] != "system");
    messages.insert(
        0,
        json!({ "role": "system", "content": texts.join("\n\n") }),
    );
    expected
}

/// Node's request with the thinking of each tool call, as the request holds it
/// (known issue 94).
fn with_thinking(mut node: Value, req: &Request) -> Value {
    let mut calls = req.messages.iter().filter(|m| !m.tool_calls.is_empty());
    for sent in node["body"]["messages"].as_array_mut().unwrap() {
        if sent.get("tool_calls").is_some()
            && let Some(r) = calls.next().unwrap().reasoning_content.clone()
        {
            sent["reasoning_content"] = r.into();
        }
    }
    node
}

// ── scripted HTTP reply ─────────────────────────────────────────────────

/// Answer every request with `status` and `reply`; returns the base URL.
async fn serve(status: u16, reply: String, content_type: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let head = format!(
                    "HTTP/1.1 {status} Scripted\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    url
}

fn chunk(c: &Value) -> StreamChunk {
    StreamChunk {
        content: str_of(&c["content"]),
        tool_call_delta: c.get("toolCallDelta").map(|d| ToolCallDelta {
            id: d["id"].as_str().unwrap_or_default().into(),
            name: str_of(&d["name"]),
            arguments: str_of(&d["arguments"]),
        }),
        usage: c.get("usage").map(|_| Usage::default()),
        model: str_of(&c["model"]),
        request_id: str_of(&c["requestId"]),
        finish_reason: str_of(&c["finishReason"]),
        reasoning_content: str_of(&c["reasoningContent"]),
        provider_raw: c["providerRaw"].as_object().cloned(),
    }
}

async fn rust_result(case: &Value, fx: &Value) -> Value {
    let req = request(&case["options"], fx);
    let name = case["provider"].as_str().unwrap();
    if case["kind"] == "collect" {
        let chunks = case["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(chunk)
            .collect();
        return outcome(collect(&mut ChunkStream::replay(name, chunks), &req, |_| {}).await);
    }
    let stream = case["stream"] == true;
    let reply = case["reply"].as_str().unwrap().to_owned();
    let native_ollama = name == "ollama" && case.get("ollama").is_some();
    let status = case["status"]
        .as_u64()
        .map_or(200, |s| u16::try_from(s).unwrap());
    let content_type = if status != 200 {
        "application/json"
    } else if native_ollama {
        "application/x-ndjson"
    } else if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    let base = serve(status, reply, content_type).await;
    let p = provider(case, Some(&base));
    if !stream {
        return outcome(p.complete(&req).await);
    }
    let collected = async {
        let mut s = p.stream(&req).await?;
        collect(&mut s, &req, |_| {}).await
    };
    outcome(collected.await)
}

/// The compared headers, by lowercase name; repeated names joined like `Headers.get`.
fn headers_of(prepared: &octipus_models::PreparedRequest, case: &Value) -> Value {
    let kept = ["anthropic-beta", "x-grok-conv-id"]
        .into_iter()
        .map(str::to_owned)
        .chain(
            case["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|h| h.as_str().unwrap().to_lowercase()),
        );
    let mut out = Map::new();
    for name in kept {
        let values: Vec<&str> = prepared
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(&name))
            .map(|(_, v)| v.as_str())
            .collect();
        if !values.is_empty() {
            out.insert(name, values.join(", ").into());
        }
    }
    Value::Object(out)
}

#[tokio::test]
async fn providers_match_node() {
    let fx = fixture();
    let node = node_results();
    let cases = fx["cases"].as_array().unwrap();
    assert_eq!(node.len(), cases.len());
    let mut failures = Vec::new();
    for (case, node) in cases.iter().zip(&node) {
        let name = case["name"].as_str().unwrap();
        assert_eq!(node["name"], name);
        if case["kind"] == "body" {
            let req = request(&case["options"], &fx);
            let p = provider(case, None);
            for (key, stream) in [("whole", false), ("stream", true)] {
                let expected = &node[key];
                let prepared = match p.prepare(&req, stream) {
                    Ok(prepared) => {
                        assert!(
                            expected.get("error").is_none(),
                            "{name} {key}: Node failed: {expected}"
                        );
                        prepared
                    }
                    Err(error) => {
                        let rust = outcome(Err(error));
                        assert!(
                            same_outcome(&rust, expected),
                            "{name} {key}: rust {rust}, node {expected}"
                        );
                        continue;
                    }
                };
                let rust = json!({ "url": prepared.url, "headers": headers_of(&prepared, case), "body": prepared.body });
                let fixed = case.get("rustDeviation").map(|dev| {
                    assert_eq!(dev["systemMessages"], "merged", "{name}");
                    assert_eq!(dev["thinking"], "returned", "{name}");
                    with_thinking(with_one_system_message(expected), &req)
                });
                assert_ne!(
                    fixed.as_ref(),
                    Some(expected),
                    "{name}: Node no longer differs"
                );
                let expected = fixed.as_ref().unwrap_or(expected);
                if &rust != expected {
                    failures.push(format!(
                        "{name} ({key})\n  rust: {rust}\n  node: {expected}"
                    ));
                }
            }
        } else {
            let rust = rust_result(case, &fx).await;
            if let Some(dev) = case.get("rustDeviation") {
                // A Node defect the port fixes (docs/plans/octipus-known-issues.md):
                // Rust must give the fixed result, and Node must still differ, so
                // the deviation is dropped once Node is fixed.
                let expected = deviation(&node["result"], dev);
                assert_ne!(
                    node["result"], expected,
                    "{name}: Node no longer shows known issue {}",
                    dev["issue"]
                );
                if rust != expected {
                    failures.push(format!(
                        "{name} (deviation, issue {})\n  rust: {rust}\n  want: {expected}",
                        dev["issue"]
                    ));
                }
                continue;
            }
            let (rust, node_result) = (unstamped(rust), unstamped(node["result"].clone()));
            if !same_outcome(&rust, &node_result) {
                failures.push(format!(
                    "{name}\n  rust: {rust}\n  node: {}",
                    node["result"]
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
    let deviations = cases
        .iter()
        .filter(|case| case.get("rustDeviation").is_some())
        .count();
    println!(
        "Provider peer: {} fixtures, {} equal, {deviations} declared deviations",
        cases.len(),
        cases.len() - deviations
    );
}

/// Node's `createWithRetentionFallback`: a 400 naming the cache-lifetime field
/// retries once without it, and the model is not sent it again.
#[tokio::test]
async fn openai_retention_is_dropped_after_a_400() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let seen = bodies.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 8192];
            let body = loop {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if let Some(end) = text.find("\r\n\r\n")
                    && let Ok(v) = serde_json::from_str::<Value>(&text[end + 4..])
                {
                    break v;
                }
                assert!(n > 0, "request ended early");
            };
            let mut all = seen.lock().await;
            all.push(body);
            let (status, reply) = if all.len() == 1 {
                (
                    "400 Bad Request",
                    r#"{"error":{"message":"Unsupported parameter: prompt_cache_retention"}}"#,
                )
            } else {
                (
                    "200 OK",
                    r#"{"id":"r","model":"gpt-x","choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}"#,
                )
            };
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                reply.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    let p = Provider::new("openai", Dialect::OpenAi, &url, Some("k".into())).unwrap();
    let mut req = Request {
        model: "gpt-retention-probe".into(),
        messages: vec![Message::user("hi")],
        ..Request::default()
    };
    req.extra_body
        .insert("prompt_cache_retention".into(), "24h".into());
    assert_eq!(p.complete(&req).await.unwrap().content, "ok");
    assert_eq!(p.complete(&req).await.unwrap().content, "ok");
    let all = bodies.lock().await;
    assert_eq!(all.len(), 3, "one retry, then never sent again");
    assert_eq!(all[0]["prompt_cache_retention"], "24h");
    assert!(all[1].get("prompt_cache_retention").is_none());
    assert!(all[2].get("prompt_cache_retention").is_none());
}
