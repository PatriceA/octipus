//! The three wire dialects: request bodies, whole responses and stream events.
//!
//! Ported from `src/models/providers/openai-provider.ts` (OpenAI-compatible),
//! `custom/anthropic-compat-provider.ts` (Anthropic Messages) and
//! `ollama-provider.ts` (native `/api/chat`).

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use octipus_core::{ClassifiedError, FailoverReason, RawError, RecoveryAction, classify};
use serde_json::{Map, Value, json};

use crate::args::parse_tool_call_arguments;
use crate::{
    Completion, Message, Request, Role, StreamChunk, ToolCall, ToolCallDelta, ToolChoice, usage,
};

/// The wire dialect a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// `POST {base}/chat/completions`, SSE when streaming.
    OpenAi,
    /// `POST {base}/messages`, SSE events when streaming.
    Anthropic,
    /// `POST {base}/api/chat`, NDJSON when streaming.
    Ollama,
}

impl Dialect {
    pub(crate) const fn path(self) -> &'static str {
        match self {
            Self::OpenAi => "/chat/completions",
            Self::Anthropic => "/messages",
            Self::Ollama => "/api/chat",
        }
    }
}

/// A plain-message failure, classified like Node's `classifyError(new Error(msg))`.
pub(crate) fn fail(message: impl Into<String>, provider: &str) -> ClassifiedError {
    classify(
        &RawError {
            message: message.into(),
            ..RawError::default()
        },
        Some(provider),
    )
}

fn s(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Milliseconds since the epoch: Ollama sends no call ids, Node stamps them.
fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

// ── request bodies ──────────────────────────────────────────────────────

pub(crate) fn body(dialect: Dialect, provider: &str, req: &Request, stream: bool) -> Value {
    match dialect {
        Dialect::OpenAi => openai_body(provider, req, stream),
        Dialect::Anthropic => anthropic_body(req, stream),
        Dialect::Ollama => ollama_body(req, stream),
    }
}

fn openai_tools(req: &Request) -> Value {
    req.tools
        .iter()
        .map(|t| json!({ "type": "function", "function": { "name": t.name, "description": t.description, "parameters": t.parameters } }))
        .collect()
}

const fn choice_str(choice: ToolChoice) -> &'static str {
    match choice {
        ToolChoice::Auto => "auto",
        ToolChoice::None => "none",
        ToolChoice::Required => "required",
    }
}

/// o-series and gpt-5 want `max_completion_tokens` and reject a non-default
/// temperature (gpt-5-chat accepts one). Applies to the `openai` provider only.
fn openai_quirks(model: &str) -> (bool, bool) {
    let lower = model.to_ascii_lowercase();
    let o_series = lower.starts_with('o') && lower[1..].starts_with(|c: char| c.is_ascii_digit());
    let gpt5 = lower.starts_with("gpt-5");
    (
        o_series || gpt5,
        o_series || (gpt5 && !lower.starts_with("gpt-5-chat")),
    )
}

fn openai_body(provider: &str, req: &Request, stream: bool) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| match m.role {
            Role::Tool => json!({ "role": "tool", "content": m.content, "tool_call_id": m.tool_call_id }),
            Role::Assistant if !m.tool_calls.is_empty() => json!({
                "role": "assistant",
                "content": if m.content.is_empty() { Value::Null } else { Value::from(m.content.as_str()) },
                "tool_calls": m.tool_calls.iter().map(|c| json!({
                    "id": c.id, "type": "function",
                    "function": { "name": c.name, "arguments": c.arguments.to_string() },
                })).collect::<Vec<_>>(),
            }),
            role => json!({ "role": role.as_str(), "content": m.content }),
        })
        .collect();
    let mut b = Map::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("messages".into(), messages.into());
    let (completion_tokens, no_temperature) = if provider == "openai" {
        openai_quirks(&req.model)
    } else {
        (false, false)
    };
    if let Some(t) = req.temperature.filter(|_| !no_temperature) {
        b.insert("temperature".into(), t.into());
    }
    if let Some(n) = req.max_tokens {
        let key = if completion_tokens {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        b.insert(key.into(), n.into());
    }
    if !req.tools.is_empty() {
        b.insert("tools".into(), openai_tools(req));
        b.insert(
            "tool_choice".into(),
            choice_str(req.tool_choice.unwrap_or(ToolChoice::Auto)).into(),
        );
    }
    b.insert("stream".into(), stream.into());
    if stream {
        b.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    Value::Object(b)
}

/// Node's `toAnthropicMessages`: system text joined, tool results as
/// `tool_result` blocks on a user turn, same-role turns merged, empty turns
/// dropped, and a leading tool-calling assistant turn given a user anchor.
fn anthropic_messages(messages: &[Message]) -> (Vec<&str>, Vec<Value>) {
    let mut systems = Vec::new();
    let mut out: Vec<(&'static str, Vec<Value>)> = Vec::new();
    let mut push = |role: &'static str, blocks: Vec<Value>| {
        if blocks.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((prev, prev_blocks)) if *prev == role => prev_blocks.extend(blocks),
            _ => out.push((role, blocks)),
        }
    };
    for m in messages {
        match m.role {
            Role::System => {
                if !m.content.trim().is_empty() {
                    systems.push(m.content.as_str());
                }
            }
            Role::Tool => push(
                "user",
                vec![
                    json!({ "type": "tool_result", "tool_use_id": m.tool_call_id.as_deref().filter(|id| !id.is_empty()).unwrap_or("call_0"), "content": m.content }),
                ],
            ),
            Role::Assistant if !m.tool_calls.is_empty() => {
                let mut blocks = Vec::new();
                if !m.content.trim().is_empty() {
                    blocks.push(json!({ "type": "text", "text": m.content }));
                }
                for (i, c) in m.tool_calls.iter().enumerate() {
                    let id = if c.id.is_empty() {
                        format!("call_{i}")
                    } else {
                        c.id.clone()
                    };
                    let input = if c.arguments.is_null() {
                        json!({})
                    } else {
                        c.arguments.clone()
                    };
                    blocks.push(
                        json!({ "type": "tool_use", "id": id, "name": c.name, "input": input }),
                    );
                }
                push("assistant", blocks);
            }
            role => {
                if !m.content.trim().is_empty() {
                    let role = if role == Role::Assistant {
                        "assistant"
                    } else {
                        "user"
                    };
                    push(role, vec![json!({ "type": "text", "text": m.content })]);
                }
            }
        }
    }
    let leading_call = out.first().is_some_and(|(role, blocks)| {
        *role == "assistant" && blocks.iter().any(|b| b["type"] == "tool_use")
    });
    if leading_call {
        out.insert(0, ("user", vec![json!({ "type": "text", "text": "[Continue from the compacted conversation context.]" })]));
    }
    let out = out
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();
    (systems, out)
}

fn anthropic_body(req: &Request, stream: bool) -> Value {
    let (systems, messages) = anthropic_messages(&req.messages);
    let mut b = Map::new();
    b.insert("model".into(), req.model.clone().into());
    b.insert("max_tokens".into(), req.max_tokens.unwrap_or(4096).into());
    if !systems.is_empty() {
        b.insert("system".into(), systems.join("\n\n").into());
    }
    b.insert("messages".into(), messages.into());
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters }))
            .collect();
        b.insert("tools".into(), tools.into());
        // claude-request.ts: a forced call is a 400 on Claude, so `required` becomes `auto`.
        let choice = if req.tool_choice == Some(ToolChoice::None) {
            "none"
        } else {
            "auto"
        };
        b.insert("tool_choice".into(), json!({ "type": choice }));
    }
    // claude-request.ts: no sampling parameters on Claude, so temperature is never sent.
    b.insert("stream".into(), stream.into());
    Value::Object(b)
}

fn ollama_body(req: &Request, stream: bool) -> Value {
    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| match m.role {
            Role::Tool => {
                let mut v = json!({ "role": "tool", "content": m.content });
                if let Some(name) = &m.name {
                    v["tool_name"] = name.clone().into();
                }
                v
            }
            Role::Assistant if !m.tool_calls.is_empty() => json!({
                "role": "assistant",
                "content": m.content,
                "tool_calls": m.tool_calls.iter()
                    .map(|c| json!({ "function": { "name": c.name, "arguments": c.arguments } }))
                    .collect::<Vec<_>>(),
            }),
            role => json!({ "role": role.as_str(), "content": m.content }),
        })
        .collect();
    let mut options = Map::new();
    if let Some(t) = req.temperature {
        options.insert("temperature".into(), t.into());
    }
    if let Some(n) = req.max_tokens {
        options.insert("num_predict".into(), n.into());
    }
    let mut b =
        json!({ "model": req.model, "messages": messages, "stream": stream, "options": options });
    if !req.tools.is_empty() {
        b["tools"] = openai_tools(req);
    }
    b
}

// ── whole responses ─────────────────────────────────────────────────────

pub(crate) fn completion(
    dialect: Dialect,
    provider: &str,
    req: &Request,
    data: &Value,
    latency_ms: u64,
) -> Result<Completion, ClassifiedError> {
    match dialect {
        Dialect::OpenAi => openai_completion(provider, req, data, latency_ms),
        Dialect::Anthropic => Ok(anthropic_completion(req, data, latency_ms)),
        Dialect::Ollama => ollama_completion(provider, req, data, latency_ms),
    }
}

fn openai_completion(
    provider: &str,
    req: &Request,
    data: &Value,
    latency_ms: u64,
) -> Result<Completion, ClassifiedError> {
    let Some(choice) = data["choices"].as_array().and_then(|c| c.first()) else {
        return Err(fail(
            format!(
                "Provider returned empty response (no choices) for model {}",
                req.model
            ),
            provider,
        ));
    };
    let message = &choice["message"];
    let mut tool_calls = Vec::new();
    for tc in message["tool_calls"].as_array().into_iter().flatten() {
        let kind = tc["type"].as_str().unwrap_or("function");
        if kind != "function" {
            return Err(fail(
                format!("Unexpected tool call type from {provider}: {kind}"),
                provider,
            ));
        }
        let name = tc["function"]["name"].as_str().unwrap_or_default();
        let arguments = match &tc["function"]["arguments"] {
            Value::String(raw) => parse_tool_call_arguments(raw, name, provider)?,
            Value::Null => json!({}),
            other => other.clone(),
        };
        tool_calls.push(ToolCall {
            id: s(tc.get("id")).unwrap_or_default(),
            name: name.to_owned(),
            arguments,
        });
    }
    Ok(Completion {
        content: message["content"].as_str().unwrap_or_default().to_owned(),
        tool_calls,
        finish_reason: s(choice.get("finish_reason")).unwrap_or_else(|| "stop".into()),
        usage: usage::normalize(data.get("usage")),
        model: s(data.get("model")).unwrap_or_else(|| req.model.clone()),
        request_id: s(data.get("id")),
        latency_ms,
    })
}

fn map_stop_reason(reason: Option<&str>) -> String {
    match reason {
        None | Some("end_turn" | "stop_sequence" | "") => "stop",
        Some("max_tokens") => "length",
        Some("tool_use") => "tool_calls",
        Some(other) => other,
    }
    .to_owned()
}

fn anthropic_completion(req: &Request, data: &Value, latency_ms: u64) -> Completion {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for block in data["content"].as_array().into_iter().flatten() {
        match (block["type"].as_str(), block["name"].as_str()) {
            (Some("text"), _) => content.push_str(block["text"].as_str().unwrap_or_default()),
            (Some("tool_use"), Some(name)) if !name.is_empty() => {
                let id = s(block.get("id")).unwrap_or_else(|| format!("call_{}", tool_calls.len()));
                let arguments = if block["input"].is_object() {
                    block["input"].clone()
                } else {
                    json!({})
                };
                tool_calls.push(ToolCall {
                    id,
                    name: name.to_owned(),
                    arguments,
                });
            }
            _ => {}
        }
    }
    Completion {
        content,
        tool_calls,
        finish_reason: map_stop_reason(data["stop_reason"].as_str()),
        usage: usage::anthropic(data.get("usage")),
        model: s(data.get("model")).unwrap_or_else(|| req.model.clone()),
        request_id: s(data.get("id")),
        latency_ms,
    }
}

fn ollama_completion(
    provider: &str,
    req: &Request,
    data: &Value,
    latency_ms: u64,
) -> Result<Completion, ClassifiedError> {
    let Some(message) = data.get("message").filter(|m| m.is_object()) else {
        return Err(fail("Ollama native API returned no message", provider));
    };
    let turn = stamp();
    let tool_calls = message["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, tc)| ToolCall {
            id: format!("call_{turn}_{i}"),
            name: tc["function"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            arguments: tc["function"]["arguments"].clone(),
        })
        .collect();
    Ok(Completion {
        content: message["content"].as_str().unwrap_or_default().to_owned(),
        tool_calls,
        finish_reason: s(data.get("done_reason")).unwrap_or_else(|| "stop".into()),
        usage: usage::ollama(data),
        model: s(data.get("model")).unwrap_or_else(|| req.model.clone()),
        request_id: None,
        latency_ms,
    })
}

// ── stream events ───────────────────────────────────────────────────────

/// Per-stream decoder state. `event` takes one SSE `data` payload (`OpenAI`,
/// Anthropic) or one NDJSON line (Ollama).
pub(crate) enum Decoder {
    OpenAi {
        calls: HashMap<u64, String>,
        done: bool,
    },
    Anthropic {
        tools: HashMap<u64, String>,
        finish: Option<String>,
        usage: Map<String, Value>,
        has_usage: bool,
        model: String,
        request_id: Option<String>,
    },
    Ollama {
        turn: u128,
        next_call: usize,
        done: bool,
    },
}

impl Decoder {
    pub(crate) fn new(dialect: Dialect) -> Self {
        match dialect {
            Dialect::OpenAi => Self::OpenAi {
                calls: HashMap::new(),
                done: false,
            },
            Dialect::Anthropic => Self::Anthropic {
                tools: HashMap::new(),
                finish: None,
                usage: Map::new(),
                has_usage: false,
                model: String::new(),
                request_id: None,
            },
            Dialect::Ollama => Self::Ollama {
                turn: stamp(),
                next_call: 0,
                done: false,
            },
        }
    }

    /// The terminal marker arrived; anything after it is ignored.
    pub(crate) const fn done(&self) -> bool {
        matches!(
            self,
            Self::OpenAi { done: true, .. } | Self::Ollama { done: true, .. }
        )
    }

    pub(crate) fn event(
        &mut self,
        payload: &str,
        provider: &str,
    ) -> Result<Vec<StreamChunk>, ClassifiedError> {
        match self {
            Self::OpenAi { calls, done } => openai_event(calls, done, payload, provider),
            Self::Anthropic { .. } => self.anthropic_event(payload, provider),
            Self::Ollama {
                turn,
                next_call,
                done,
            } => ollama_event(*turn, next_call, done, payload, provider),
        }
    }

    /// Chunks owed when the body ends: Anthropic reports usage and the stop
    /// reason only once it has seen `message_delta`.
    pub(crate) fn finish(&mut self) -> Vec<StreamChunk> {
        let Self::Anthropic {
            finish,
            usage,
            has_usage,
            model,
            request_id,
            ..
        } = self
        else {
            return Vec::new();
        };
        let Some(finish_reason) = finish.take() else {
            return Vec::new();
        };
        let raw = has_usage.then(|| Value::Object(std::mem::take(usage)));
        vec![StreamChunk {
            finish_reason: Some(finish_reason),
            usage: Some(usage::anthropic(raw.as_ref())),
            model: Some(model.clone()),
            request_id: request_id.clone(),
            ..StreamChunk::default()
        }]
    }

    fn anthropic_event(
        &mut self,
        payload: &str,
        provider: &str,
    ) -> Result<Vec<StreamChunk>, ClassifiedError> {
        let Self::Anthropic {
            tools,
            finish,
            usage,
            has_usage,
            model,
            request_id,
        } = self
        else {
            return Ok(Vec::new());
        };
        // Node skips an SSE payload that is not JSON.
        let Ok(data) = serde_json::from_str::<Value>(payload) else {
            return Ok(Vec::new());
        };
        let index = data["index"].as_u64();
        match data["type"].as_str() {
            Some("message_start") => {
                if let Some(u) = data["message"]["usage"].as_object() {
                    usage.clone_from(u);
                    *has_usage = true;
                }
                model.clone_from(&s(data["message"].get("model")).unwrap_or_default());
                *request_id = s(data["message"].get("id"));
            }
            Some("content_block_start") => {
                let block = &data["content_block"];
                if let (Some("tool_use"), Some(index)) = (block["type"].as_str(), index) {
                    let id = s(block.get("id")).unwrap_or_else(|| format!("call_{index}"));
                    let name = block["name"].as_str().map(str::to_owned);
                    tools.insert(index, id.clone());
                    return Ok(vec![delta(id, name, Some(String::new()))]);
                }
            }
            Some("content_block_delta") => {
                let d = &data["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = s(d.get("text")) {
                            return Ok(vec![StreamChunk {
                                content: Some(text),
                                ..StreamChunk::default()
                            }]);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(id) = index.and_then(|i| tools.get(&i)) {
                            let part = d["partial_json"].as_str().unwrap_or_default().to_owned();
                            return Ok(vec![delta(id.clone(), None, Some(part))]);
                        }
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                if let Some(u) = data["usage"].as_object() {
                    usage.extend(u.clone());
                    *has_usage = true;
                }
                if let Some(reason) = s(data["delta"].get("stop_reason")) {
                    *finish = Some(map_stop_reason(Some(&reason)));
                }
            }
            Some("error") => {
                // Node's literal message (anthropic-compat-provider.ts).
                let message = data["error"]["message"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .unwrap_or("unknown");
                return Err(ClassifiedError::new(
                    FailoverReason::Unknown,
                    RecoveryAction::RetryNow,
                    format!("custom-anthropic stream error: {message}"),
                )
                .with_provider(provider));
            }
            _ => {}
        }
        Ok(Vec::new())
    }
}

fn delta(id: String, name: Option<String>, arguments: Option<String>) -> StreamChunk {
    StreamChunk {
        tool_call_delta: Some(ToolCallDelta {
            id,
            name,
            arguments,
        }),
        ..StreamChunk::default()
    }
}

fn openai_event(
    calls: &mut HashMap<u64, String>,
    done: &mut bool,
    payload: &str,
    provider: &str,
) -> Result<Vec<StreamChunk>, ClassifiedError> {
    if payload == "[DONE]" {
        *done = true;
        return Ok(Vec::new());
    }
    let data: Value = serde_json::from_str(payload)
        .map_err(|e| fail(format!("Stream sent invalid JSON: {e}"), provider))?;
    // The OpenAI SDK throws an `error` object sent mid-stream as an APIError without status.
    if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
        let message = err["message"]
            .as_str()
            .map_or_else(|| err.to_string(), str::to_owned);
        let code = err["code"].as_str().unwrap_or_default().to_owned();
        return Err(classify(
            &RawError {
                message,
                code,
                ..RawError::default()
            },
            Some(provider),
        ));
    }
    let mut out = Vec::new();
    if data.get("usage").is_some_and(|u| !u.is_null()) {
        out.push(StreamChunk {
            usage: Some(usage::normalize(data.get("usage"))),
            request_id: s(data.get("id")),
            model: s(data.get("model")),
            ..StreamChunk::default()
        });
    }
    let choice = &data["choices"][0];
    if let Some(text) = s(choice["delta"].get("content")) {
        out.push(StreamChunk {
            content: Some(text),
            ..StreamChunk::default()
        });
    }
    for tc in choice["delta"]["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let index = tc["index"].as_u64().unwrap_or(0);
        let id = calls.entry(index).or_default();
        if let Some(new_id) = s(tc.get("id")) {
            *id = new_id;
        }
        out.push(delta(
            id.clone(),
            s(tc["function"].get("name")),
            s(tc["function"].get("arguments")),
        ));
    }
    if let Some(reason) = s(choice.get("finish_reason")) {
        out.push(StreamChunk {
            finish_reason: Some(reason),
            ..StreamChunk::default()
        });
    }
    Ok(out)
}

fn ollama_event(
    turn: u128,
    next_call: &mut usize,
    done: &mut bool,
    line: &str,
    provider: &str,
) -> Result<Vec<StreamChunk>, ClassifiedError> {
    if line.trim().is_empty() {
        return Ok(Vec::new());
    }
    let data: Value = serde_json::from_str(line).map_err(|e| {
        fail(
            format!("Ollama native stream sent invalid JSON: {e}"),
            provider,
        )
    })?;
    if let Some(message) = s(data.get("error")) {
        return Err(classify(
            &RawError {
                message,
                status: Some(500),
                ..RawError::default()
            },
            Some(provider),
        ));
    }
    let mut out = Vec::new();
    // Node yields content, or thinking when there is no content (not ported: reasoning).
    if let Some(text) = s(data["message"].get("content")) {
        out.push(StreamChunk {
            content: Some(text),
            ..StreamChunk::default()
        });
    }
    for tc in data["message"]["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let args = match &tc["function"]["arguments"] {
            Value::String(raw) => raw.clone(),
            Value::Null => "{}".to_owned(),
            other => other.to_string(),
        };
        let id = format!("call_{turn}_{next_call}");
        *next_call += 1;
        out.push(delta(id, s(tc["function"].get("name")), Some(args)));
    }
    if data["done"].as_bool() == Some(true) {
        *done = true;
        out.push(StreamChunk {
            usage: Some(usage::ollama(&data)),
            model: s(data.get("model")),
            ..StreamChunk::default()
        });
        out.push(StreamChunk {
            finish_reason: Some(s(data.get("done_reason")).unwrap_or_else(|| "stop".into())),
            ..StreamChunk::default()
        });
    }
    Ok(out)
}
