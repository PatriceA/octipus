//! The three wire dialects: whole responses and stream events, with each Node
//! provider's reasoning, `providerRaw` and leak handling.
//!
//! Ported from the response halves of `src/models/providers/*-provider.ts`,
//! `custom/anthropic-compat-provider.ts` (Anthropic Messages) and
//! `ollama-provider.ts` (native `/api/chat`). Request bodies live in `body.rs`.

use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use octipus_core::{ClassifiedError, FailoverReason, RawError, RecoveryAction, classify};
use serde_json::{Map, Value, json};

use crate::args::parse_tool_call_arguments;
use crate::leak::{is_deepseek_template_leak, parse_dsml_tool_calls, strip_json_thinking_leak};
use crate::prompt_cache::remember_provider;
use crate::{Completion, Request, StreamChunk, ToolCall, ToolCallDelta, js, usage};

/// `<think>`, `<thinking>` and `<reasoning>` blocks the `LiteLLM` client strips.
static THINK_BLOCK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"<(?:think|thinking|reasoning)>[\s\S]*?</(?:think|thinking|reasoning)>")
        .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});

/// The wire dialect a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// `POST {base}/chat/completions`, SSE when streaming.
    OpenAi,
    /// `POST {base}/messages`, SSE events when streaming.
    Anthropic,
    /// Ollama: `POST {base}/v1/chat/completions` by default, native
    /// `POST {base}/api/chat` (NDJSON) for `think: false`, JSON mode or a
    /// pinned context window.
    Ollama,
    /// Native Gemini (`custom-gemini`): `POST {base}/v1beta/models/{model}:generateContent`,
    /// `:streamGenerateContent?alt=sse` when streaming.
    Gemini,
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

/// `DeepSeek`'s unrecoverable chat-template leak.
fn template_leak_error(message: &str, provider: &str) -> ClassifiedError {
    ClassifiedError::new(
        FailoverReason::ToolCallInvalid,
        RecoveryAction::RetryNow,
        message,
    )
    .with_provider(provider)
}

/// Providers that stream `reasoning_content` and report it with the finish chunk.
fn streams_reasoning(provider: &str) -> bool {
    matches!(
        provider,
        "deepseek" | "moonshot" | "zai" | "meta" | "custom-openai"
    )
}

// ── whole responses ─────────────────────────────────────────────────────

pub(crate) fn completion(
    wire: Dialect,
    provider: &str,
    req: &Request,
    data: &Value,
    latency_ms: u64,
) -> Result<Completion, ClassifiedError> {
    match wire {
        Dialect::OpenAi => openai_completion(provider, req, data, latency_ms),
        Dialect::Anthropic => Ok(anthropic_completion(req, data, latency_ms)),
        Dialect::Ollama => ollama_completion(provider, req, data, latency_ms),
        Dialect::Gemini => crate::gemini_native::completion(req, data, latency_ms),
    }
}

/// Each Node class's words for an answer without choices.
fn no_choices(provider: &str, model: &str) -> String {
    match provider {
        "openrouter" => format!(
            "OpenRouter returned empty response (no choices) for model {model}. The model may be unavailable or overloaded."
        ),
        "gemini" => "Gemini returned no choices".to_owned(),
        "custom-openai" => format!("Custom provider returned no choices for model '{model}'"),
        _ => format!("Provider returned empty response (no choices) for model {model}"),
    }
}

/// The `LiteLLM` client's whole answer text: thinking blocks stripped and
/// trimmed, then a JSON thinking leak (unless JSON mode was asked for).
fn litellm_content(req: &Request, content: &str) -> String {
    let text = js::trim(&THINK_BLOCK.replace_all(content, "")).to_owned();
    if req.response_type() == Some("json_object") {
        text
    } else {
        strip_json_thinking_leak(&text)
    }
}

fn openai_completion(
    provider: &str,
    req: &Request,
    data: &Value,
    latency_ms: u64,
) -> Result<Completion, ClassifiedError> {
    if provider == "openrouter" {
        remember_provider(
            crate::body::openrouter_sticky_key(req).as_deref(),
            data["provider"].as_str(),
        );
    }
    let Some(choice) = data["choices"].as_array().and_then(|c| c.first()) else {
        return Err(fail(no_choices(provider, &req.model), provider));
    };
    let message = &choice["message"];
    let mut content = message["content"].as_str().unwrap_or_default().to_owned();
    if provider == "litellm" {
        content = litellm_content(req, &content);
    }
    let calls = message["tool_calls"].as_array().filter(|c| !c.is_empty());
    let reasoning_content = match provider {
        "deepseek" | "mistral" | "litellm" | "custom-openai" => s(message.get("reasoning_content")),
        "moonshot" | "zai" | "meta" => message["reasoning_content"].as_str().map(str::to_owned),
        "ollama" => message["reasoning"]
            .as_str()
            .filter(|r| !js::trim(r).is_empty())
            .map(str::to_owned),
        _ => None,
    };
    let provider_raw = match provider {
        "openrouter" => {
            let mut raw = Map::new();
            raw.insert(
                "openrouterModel".into(),
                data.get("model")
                    .filter(|m| !m.is_null())
                    .cloned()
                    .unwrap_or_else(|| req.model.clone().into()),
            );
            for key in ["reasoning_details", "reasoning"] {
                if let Some(v) = message.get(key) {
                    raw.insert(key.into(), v.clone());
                }
            }
            Some(raw)
        }
        "gemini" if calls.is_some() => message.as_object().cloned(),
        _ => None,
    };
    let mut result = Completion {
        content,
        tool_calls: Vec::new(),
        finish_reason: s(choice.get("finish_reason")).unwrap_or_else(|| "stop".into()),
        usage: usage::normalize(data.get("usage")),
        model: s(data.get("model")).unwrap_or_else(|| req.model.clone()),
        request_id: s(data.get("id")),
        latency_ms,
        reasoning_content,
        provider_raw,
    };
    if matches!(provider, "deepseek" | "litellm")
        && calls.is_none()
        && is_deepseek_template_leak(&result.content)
    {
        let recovered = parse_dsml_tool_calls(&result.content);
        if recovered.is_empty() {
            return Err(template_leak_error(
                if provider == "litellm" {
                    "DeepSeek chat-template leak via litellm: tool-call markup emitted as content, unrecoverable"
                } else {
                    "DeepSeek chat-template leak: tool-call markup emitted as content, unrecoverable"
                },
                provider,
            ));
        }
        result.tool_calls = recovered;
        result.content = String::new();
        return Ok(result);
    }
    for tc in calls.into_iter().flatten() {
        let kind = tc["type"].as_str().unwrap_or("function");
        if kind != "function" && provider != "gemini" {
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
        result.tool_calls.push(ToolCall {
            id: s(tc.get("id")).unwrap_or_default(),
            name: name.to_owned(),
            arguments,
        });
    }
    Ok(result)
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

/// Node's `parseAnthropicResponse`; the blocks travel on as `anthropicContent`
/// so signed thinking replays byte for byte.
fn anthropic_completion(req: &Request, data: &Value, latency_ms: u64) -> Completion {
    let blocks = data["content"].as_array().cloned().unwrap_or_default();
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for block in &blocks {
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
    let mut raw = Map::new();
    raw.insert("anthropicContent".into(), Value::Array(blocks));
    Completion {
        content,
        tool_calls,
        finish_reason: map_stop_reason(data["stop_reason"].as_str()),
        usage: usage::anthropic(data.get("usage")),
        model: s(data.get("model")).unwrap_or_else(|| req.model.clone()),
        request_id: s(data.get("id")),
        latency_ms,
        reasoning_content: None,
        provider_raw: Some(raw),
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
    // Node's native whole path does not surface `thinking`.
    Ok(Completion {
        content: message["content"].as_str().unwrap_or_default().to_owned(),
        tool_calls,
        finish_reason: s(data.get("done_reason")).unwrap_or_else(|| "stop".into()),
        usage: usage::ollama(data),
        model: s(data.get("model")).unwrap_or_else(|| req.model.clone()),
        request_id: None,
        latency_ms,
        reasoning_content: None,
        provider_raw: None,
    })
}

// ── stream events ───────────────────────────────────────────────────────

/// One streamed tool call being assembled (`toolCallBuffers`).
#[derive(Default)]
struct CallBuffer {
    id: String,
    name: String,
    arguments: String,
    /// Gemini's `thought_signature`.
    signature: Option<Value>,
}

/// OpenAI-compatible stream state, per provider class.
pub(crate) struct OpenAiStream {
    provider: String,
    model: String,
    sticky: Option<String>,
    /// By `index`, in first-seen order.
    calls: Vec<(u64, CallBuffer)>,
    done: bool,
    /// `LiteLLM`: `<think>` blocks dropped from the streamed text.
    think: Option<ThinkFilter>,
    /// `DeepSeek`: the content so far, checked for a template leak at the end.
    content: String,
    reasoning: String,
    /// `OpenRouter` `reasoning_details`, merged by index/id.
    details: Vec<(String, Map<String, Value>)>,
    /// Gemini: the raw tool calls of the turn, for `providerRaw`.
    raw_calls: Vec<Value>,
}

/// `createThinkStreamFilter`: drops `<think>…</think>` from streamed text,
/// tags split across chunks included. An unclosed block is released as text
/// at the end, never swallowed.
#[derive(Debug, Default)]
pub(crate) struct ThinkFilter {
    carry: String,
    inside: bool,
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

impl ThinkFilter {
    fn push(&mut self, text: &str) -> String {
        self.carry.push_str(text);
        let mut out = String::new();
        loop {
            if self.inside {
                let Some(close) = self.carry.find(THINK_CLOSE) else {
                    break;
                };
                self.carry.drain(..close + THINK_CLOSE.len());
                self.inside = false;
                continue;
            }
            let Some(open) = self.carry.find(THINK_OPEN) else {
                // Hold back a tail that may be the start of an open tag (ASCII, so byte-safe).
                let keep = (1..THINK_OPEN.len().min(self.carry.len() + 1))
                    .rev()
                    .find(|&n| {
                        self.carry.is_char_boundary(self.carry.len() - n)
                            && THINK_OPEN.starts_with(&self.carry[self.carry.len() - n..])
                    })
                    .unwrap_or(0);
                out.extend(self.carry.drain(..self.carry.len() - keep));
                break;
            };
            out.push_str(&self.carry[..open]);
            self.carry.drain(..open + THINK_OPEN.len());
            self.inside = true;
        }
        out
    }

    fn flush(&mut self) -> String {
        if self.inside {
            tracing::warn!("stream ended inside an unclosed <think> block; emitting it as content");
        }
        self.inside = false;
        std::mem::take(&mut self.carry)
    }
}

/// Anthropic Messages stream state (`parseAnthropicSseStream`).
pub(crate) struct AnthropicStream {
    tools: HashMap<u64, (String, String)>,
    /// Content blocks by index, as they will be replayed.
    raw: BTreeMap<u64, Map<String, Value>>,
    tool_json: HashMap<u64, String>,
    finish: Option<String>,
    usage: Option<Map<String, Value>>,
    model: String,
    request_id: Option<String>,
}

/// Per-stream decoder state. `event` takes one SSE `data` payload (`OpenAI`,
/// Anthropic) or one NDJSON line (Ollama).
pub(crate) enum Decoder {
    OpenAi(Box<OpenAiStream>),
    Anthropic(Box<AnthropicStream>),
    Gemini(Box<crate::gemini_native::GeminiStream>),
    Ollama {
        turn: u128,
        next_call: usize,
        done: bool,
    },
}

impl Decoder {
    pub(crate) fn new(wire: Dialect, provider: &str, req: &Request) -> Self {
        match wire {
            Dialect::OpenAi => Self::OpenAi(Box::new(OpenAiStream {
                provider: provider.to_owned(),
                model: req.model.clone(),
                sticky: (provider == "openrouter")
                    .then(|| crate::body::openrouter_sticky_key(req))
                    .flatten(),
                calls: Vec::new(),
                done: false,
                think: (provider == "litellm").then(ThinkFilter::default),
                content: String::new(),
                reasoning: String::new(),
                details: Vec::new(),
                raw_calls: Vec::new(),
            })),
            Dialect::Anthropic => Self::Anthropic(Box::new(AnthropicStream {
                tools: HashMap::new(),
                raw: BTreeMap::new(),
                tool_json: HashMap::new(),
                finish: None,
                usage: None,
                model: String::new(),
                request_id: None,
            })),
            Dialect::Gemini => Self::Gemini(Box::default()),
            Dialect::Ollama => Self::Ollama {
                turn: stamp(),
                next_call: 0,
                done: false,
            },
        }
    }

    /// The terminal marker arrived; anything after it is ignored.
    pub(crate) fn done(&self) -> bool {
        match self {
            Self::OpenAi(st) => st.done,
            Self::Ollama { done, .. } => *done,
            Self::Anthropic(_) | Self::Gemini(_) => false,
        }
    }

    pub(crate) fn event(
        &mut self,
        payload: &str,
        provider: &str,
    ) -> Result<Vec<StreamChunk>, ClassifiedError> {
        match self {
            Self::OpenAi(st) => st.event(payload),
            Self::Anthropic(st) => st.event(payload, provider),
            Self::Gemini(st) => Ok(st.event(payload)),
            Self::Ollama {
                turn,
                next_call,
                done,
            } => ollama_event(*turn, next_call, done, payload, provider),
        }
    }

    /// Chunks owed when the body ends: Anthropic reports usage, the stop
    /// reason and the replayable blocks only once it has seen `message_delta`.
    /// Gemini sends its terminal chunk then; the `LiteLLM` think filter
    /// releases what it still holds when no finish reason came.
    pub(crate) fn finish(&mut self) -> Vec<StreamChunk> {
        let st = match self {
            Self::Anthropic(st) => st,
            Self::Gemini(st) => return st.finish(),
            Self::OpenAi(st) => return st.flush_think().into_iter().collect(),
            Self::Ollama { .. } => return Vec::new(),
        };
        let Some(finish_reason) = st.finish.take() else {
            return Vec::new();
        };
        let raw_usage = st.usage.take().map(Value::Object);
        let mut raw = Map::new();
        raw.insert(
            "anthropicContent".into(),
            Value::Array(
                std::mem::take(&mut st.raw)
                    .into_values()
                    .map(Value::Object)
                    .collect(),
            ),
        );
        vec![StreamChunk {
            finish_reason: Some(finish_reason),
            usage: Some(usage::anthropic(raw_usage.as_ref())),
            model: Some(st.model.clone()),
            request_id: st.request_id.clone(),
            provider_raw: Some(raw),
            ..StreamChunk::default()
        }]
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

impl AnthropicStream {
    fn event(
        &mut self,
        payload: &str,
        provider: &str,
    ) -> Result<Vec<StreamChunk>, ClassifiedError> {
        // Node skips an SSE payload that is not JSON.
        let Ok(data) = serde_json::from_str::<Value>(payload) else {
            return Ok(Vec::new());
        };
        let index = data["index"].as_u64();
        match data["type"].as_str() {
            Some("message_start") => {
                self.usage = data["message"]["usage"].as_object().cloned();
                data["message"]["model"]
                    .as_str()
                    .unwrap_or_default()
                    .clone_into(&mut self.model);
                self.request_id = s(data["message"].get("id"));
            }
            Some("content_block_start") => {
                let block = &data["content_block"];
                if let (Some(i), Some(b)) = (index, block.as_object()) {
                    self.raw.insert(i, b.clone());
                }
                if let (Some("tool_use"), Some(index)) = (block["type"].as_str(), index) {
                    let id = s(block.get("id")).unwrap_or_else(|| format!("call_{index}"));
                    let name = block["name"].as_str().map(str::to_owned);
                    self.tools
                        .insert(index, (id.clone(), name.clone().unwrap_or_default()));
                    return Ok(vec![delta(id, name, Some(String::new()))]);
                }
            }
            Some("content_block_delta") => return Ok(self.block_delta(index, &data["delta"])),
            Some("content_block_stop") => {
                // Node `JSON.parse`s the input here and throws on the empty input a
                // zero-argument call streams (known issue 13). Parsed like any tool
                // argument string instead: empty is `{}`, a cut-off one is repaired.
                if let Some(i) = index
                    && let Some(json) = self.tool_json.get(&i)
                {
                    let name = self.tools.get(&i).map_or("", |(_, n)| n.as_str());
                    let input = parse_tool_call_arguments(json, name, provider)?;
                    if let Some(raw) = self.raw.get_mut(&i) {
                        raw.insert("input".into(), input);
                    }
                }
            }
            Some("message_delta") => {
                let mut merged = self.usage.take().unwrap_or_default();
                if let Some(u) = data["usage"].as_object() {
                    merged.extend(u.clone());
                }
                self.usage = Some(merged);
                if let Some(reason) = s(data["delta"].get("stop_reason")) {
                    self.finish = Some(map_stop_reason(Some(&reason)));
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

    /// `content_block_delta`: grow the replayable block, surface text and tool input.
    fn block_delta(&mut self, index: Option<u64>, d: &Value) -> Vec<StreamChunk> {
        {
            let kind = d["type"].as_str();
            if let Some(raw) = index.and_then(|i| self.raw.get_mut(&i)) {
                let mut append = |field: &str, key: &str| {
                    let prev = raw.get(field).and_then(Value::as_str).unwrap_or_default();
                    let next = format!("{prev}{}", d[key].as_str().unwrap_or_default());
                    raw.insert(field.into(), next.into());
                };
                match kind {
                    Some("text_delta") => append("text", "text"),
                    Some("thinking_delta") => append("thinking", "thinking"),
                    Some("signature_delta") => append("signature", "signature"),
                    Some("input_json_delta") => {
                        if let Some(i) = index {
                            self.tool_json
                                .entry(i)
                                .or_default()
                                .push_str(d["partial_json"].as_str().unwrap_or_default());
                        }
                    }
                    _ => {}
                }
            }
            match kind {
                Some("text_delta") => {
                    if let Some(text) = s(d.get("text")) {
                        return vec![StreamChunk {
                            content: Some(text),
                            ..StreamChunk::default()
                        }];
                    }
                }
                Some("input_json_delta") => {
                    if let Some((id, name)) = index.and_then(|i| self.tools.get(&i)) {
                        let part = d["partial_json"].as_str().unwrap_or_default().to_owned();
                        return vec![delta(id.clone(), Some(name.clone()), Some(part))];
                    }
                }
                _ => {}
            }
        }
        Vec::new()
    }
}

/// `OpenRouter`'s `reasoning_details` merge: same index (or id) concatenates
/// the text fields.
fn merge_details(details: &mut Vec<(String, Map<String, Value>)>, incoming: &[Value]) {
    for detail in incoming.iter().filter_map(Value::as_object) {
        let key = match (detail.get("index"), detail.get("id")) {
            (Some(Value::Number(n)), _) => format!("index:{n}"),
            (_, Some(Value::String(id))) => format!("id:{id}"),
            _ => format!("anonymous:{}", details.len()),
        };
        let prior = details.iter().position(|(k, _)| *k == key);
        let mut merged = prior.map(|i| details[i].1.clone()).unwrap_or_default();
        let before = merged.clone();
        merged.extend(detail.clone());
        for field in ["text", "data", "summary", "signature"] {
            if let (Some(Value::String(a)), Some(Value::String(b))) =
                (before.get(field), detail.get(field))
            {
                merged.insert(field.into(), format!("{a}{b}").into());
            }
        }
        match prior {
            Some(i) => details[i].1 = merged,
            None => details.push((key, merged)),
        }
    }
}

impl OpenAiStream {
    fn event(&mut self, payload: &str) -> Result<Vec<StreamChunk>, ClassifiedError> {
        let provider = &self.provider.clone();
        if payload == "[DONE]" {
            self.done = true;
            return Ok(Vec::new());
        }
        let data: Value = serde_json::from_str(payload)
            .map_err(|e| fail(format!("Stream sent invalid JSON: {e}"), provider))?;
        if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
            return Err(stream_error(provider, err));
        }
        if provider == "openrouter" {
            remember_provider(self.sticky.as_deref(), data["provider"].as_str());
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
        let d = &choice["delta"];
        if provider == "openrouter" {
            out.extend(self.openrouter_reasoning(&data));
        }
        if streams_reasoning(provider)
            && let Some(r) = d["reasoning_content"].as_str()
        {
            self.reasoning.push_str(r);
        }
        if let Some(text) = s(d.get("content")) {
            if provider == "deepseek" {
                self.content.push_str(&text);
            }
            let text = match &mut self.think {
                Some(filter) => filter.push(&text),
                None => text,
            };
            if !text.is_empty() {
                out.push(StreamChunk {
                    content: Some(text),
                    ..StreamChunk::default()
                });
            }
        } else if provider == "ollama"
            && let Some(r) = s(d.get("reasoning"))
        {
            out.push(StreamChunk {
                reasoning_content: Some(r),
                ..StreamChunk::default()
            });
        }
        for tc in d["tool_calls"].as_array().into_iter().flatten() {
            let index = tc["index"].as_u64().unwrap_or(0);
            let at = self
                .calls
                .iter()
                .position(|(i, _)| *i == index)
                .unwrap_or_else(|| {
                    self.calls.push((index, CallBuffer::default()));
                    self.calls.len() - 1
                });
            let buf = &mut self.calls[at].1;
            if let Some(id) = s(tc.get("id")) {
                buf.id = id;
            }
            let name = s(tc["function"].get("name"));
            let args = s(tc["function"].get("arguments"));
            if let Some(n) = &name {
                buf.name.clone_from(n);
            }
            if let Some(a) = &args {
                buf.arguments.push_str(a);
            }
            if let Some(sig) = tc
                .get("thought_signature")
                .or_else(|| tc["function"].get("thought_signature"))
                .filter(|v| !v.is_null())
            {
                buf.signature = Some(sig.clone());
            }
            out.push(delta(buf.id.clone(), name, args));
        }
        if let Some(reason) = s(choice.get("finish_reason")) {
            out.extend(self.finish_chunks(reason));
        }
        Ok(out)
    }

    /// `OpenRouter`'s reasoning so far, as a `providerRaw` chunk when this event carried some.
    fn openrouter_reasoning(&mut self, data: &Value) -> Option<StreamChunk> {
        let d = &data["choices"][0]["delta"];
        let details = d["reasoning_details"].as_array().filter(|a| !a.is_empty());
        merge_details(&mut self.details, details.map_or(&[][..], Vec::as_slice));
        let plain = s(d.get("reasoning"));
        if let Some(p) = &plain {
            self.reasoning.push_str(p);
        }
        if details.is_none() && plain.is_none() {
            return None;
        }
        let mut raw = Map::new();
        raw.insert(
            "openrouterModel".into(),
            data.get("model")
                .filter(|m| !m.is_null())
                .cloned()
                .unwrap_or_else(|| self.model.clone().into()),
        );
        raw.insert(
            "reasoning_details".into(),
            self.details
                .iter()
                .map(|(_, m)| Value::Object(m.clone()))
                .collect(),
        );
        if !self.reasoning.is_empty() {
            raw.insert("reasoning".into(), self.reasoning.clone().into());
        }
        Some(StreamChunk {
            provider_raw: Some(raw),
            ..StreamChunk::default()
        })
    }

    /// What the think filter still holds, as a text chunk.
    pub(crate) fn flush_think(&mut self) -> Option<StreamChunk> {
        let text = self.think.as_mut()?.flush();
        (!text.is_empty()).then(|| StreamChunk {
            content: Some(text),
            ..StreamChunk::default()
        })
    }

    fn finish_chunks(&mut self, reason: String) -> Vec<StreamChunk> {
        let mut out: Vec<StreamChunk> = self.flush_think().into_iter().collect();
        let mut finish = StreamChunk {
            finish_reason: Some(reason),
            ..StreamChunk::default()
        };
        match self.provider.as_str() {
            "deepseek" => {
                if is_deepseek_template_leak(&self.content) {
                    for c in parse_dsml_tool_calls(&self.content) {
                        out.push(delta(
                            c.id,
                            Some(c.name),
                            Some(js::arguments_text(&c.arguments)),
                        ));
                    }
                }
                if !js::trim(&self.reasoning).is_empty() {
                    finish.reasoning_content = Some(self.reasoning.clone());
                }
            }
            "moonshot" | "zai" | "meta" | "custom-openai" => {
                finish.reasoning_content = Some(self.reasoning.clone()).filter(|r| !r.is_empty());
            }
            "gemini" if !self.calls.is_empty() => {
                for (_, b) in &self.calls {
                    let mut raw = json!({ "id": b.id, "type": "function", "function": { "name": b.name, "arguments": b.arguments } });
                    if let Some(sig) = &b.signature {
                        raw["thought_signature"] = sig.clone();
                    }
                    self.raw_calls.push(raw);
                }
                let mut raw = Map::new();
                raw.insert("role".into(), "assistant".into());
                raw.insert("tool_calls".into(), Value::Array(self.raw_calls.clone()));
                finish.provider_raw = Some(raw);
            }
            _ => {}
        }
        out.push(finish);
        out
    }
}

/// An `error` object mid-stream: `OpenRouter` sends its status as `code`; the
/// `OpenAI` SDK throws the others as an `APIError` without status.
fn stream_error(provider: &str, err: &Value) -> ClassifiedError {
    if provider == "openrouter" {
        let status = err["code"].as_u64().and_then(|c| u16::try_from(c).ok());
        let message = err["message"]
            .as_str()
            .unwrap_or("OpenRouter stream failed");
        return classify(
            &RawError {
                message: message.to_owned(),
                status,
                ..RawError::default()
            },
            Some(provider),
        );
    }
    let message = err["message"]
        .as_str()
        .map_or_else(|| err.to_string(), str::to_owned);
    let code = err["code"].as_str().unwrap_or_default().to_owned();
    classify(
        &RawError {
            message,
            code,
            ..RawError::default()
        },
        Some(provider),
    )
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
    // Node yields content, or thinking when there is no content.
    if let Some(text) = s(data["message"].get("content")) {
        out.push(StreamChunk {
            content: Some(text),
            ..StreamChunk::default()
        });
    } else if let Some(thinking) = s(data["message"].get("thinking")) {
        out.push(StreamChunk {
            reasoning_content: Some(thinking),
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
            other => js::arguments_text(other),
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
