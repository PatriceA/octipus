//! Native Google Gemini wire (`generateContent` / `streamGenerateContent`)
//! of the `custom-gemini` provider: the request envelope of
//! `providers/custom/gemini-envelope.ts` and the response and SSE parsing of
//! `providers/custom/gemini-compat-provider.ts`.

use std::sync::LazyLock;

use octipus_core::ClassifiedError;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::body::gemini_schema;
use crate::transform::sanitize_gemini_history;
use crate::wire::fail;
use crate::{Completion, Message, Request, Role, StreamChunk, ToolCall, ToolChoice, js};

type Obj = Map<String, Value>;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

static GEMINI_3: LazyLock<Regex> = LazyLock::new(|| regex(r"gemini-3(?:\.\d+)?"));
static GEMINI_3_PRO: LazyLock<Regex> = LazyLock::new(|| regex(r"gemini-3(?:\.\d+)?-pro"));
static GEMMA_4: LazyLock<Regex> = LazyLock::new(|| regex(r"gemma-?4"));

/// `geminiThinkingConfig`: per-tier thinking settings (Gemini 3 rejects
/// `thinkingBudget: 0`; 2.5 flash-lite keeps a floor of 512).
fn thinking_config(model: &str, disable: bool) -> Option<Value> {
    let id = model.to_lowercase();
    let flash_lite = id.contains("flash-lite");
    if disable {
        return Some(if GEMINI_3_PRO.is_match(&id) {
            json!({ "thinkingLevel": "LOW" })
        } else if GEMINI_3.is_match(&id) || GEMMA_4.is_match(&id) {
            json!({ "thinkingLevel": "MINIMAL" })
        } else {
            json!({ "thinkingBudget": 0 })
        });
    }
    (flash_lite && id.contains("2.5")).then(|| json!({ "thinkingBudget": 512 }))
}

/// `parseToolContent`: `functionResponse.response` must be an object.
fn tool_content(content: &str) -> Value {
    if content.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(content).map(js::normalize) {
        Ok(v @ Value::Object(_)) => v,
        Ok(v) => json!({ "result": v }),
        Err(_) => json!({ "result": content }),
    }
}

/// `buildGeminiContents`, consecutive same-role entries folded into one.
fn contents(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for m in messages {
        let entry = match m.role {
            Role::System => continue,
            Role::Tool => json!({ "role": "user", "parts": [{ "functionResponse": {
                "name": m.name.as_deref().filter(|n| !n.is_empty()).unwrap_or("unknown"),
                "response": tool_content(&m.content),
            } }] }),
            Role::Assistant if !m.tool_calls.is_empty() => {
                // Replayed verbatim: Gemini 3 thought signatures ride on the parts.
                match m.provider_raw.as_ref().and_then(|r| r.get("content")) {
                    Some(raw) if js::truthy(raw) => raw.clone(),
                    _ => {
                        let mut parts = Vec::new();
                        if !js::trim(&m.content).is_empty() {
                            parts.push(json!({ "text": m.content }));
                        }
                        for c in &m.tool_calls {
                            parts.push(
                                json!({ "functionCall": { "name": c.name, "args": c.arguments } }),
                            );
                        }
                        json!({ "role": "model", "parts": parts })
                    }
                }
            }
            role => {
                let mut parts = Vec::new();
                if !m.content.is_empty() || role == Role::Assistant {
                    parts.push(json!({ "text": m.content }));
                }
                if role == Role::User {
                    for media in &m.media {
                        if let Some(data) = media.data.as_deref().filter(|d| !d.is_empty()) {
                            parts.push(json!({ "inline_data": { "mime_type": media.mime_type, "data": data } }));
                        }
                    }
                }
                let role = if role == Role::Assistant {
                    "model"
                } else {
                    "user"
                };
                json!({ "role": role, "parts": parts })
            }
        };
        match out.last_mut() {
            Some(prev) if prev.get("role") == entry.get("role") => {
                let mut parts = prev["parts"].as_array().cloned().unwrap_or_default();
                parts.extend(entry["parts"].as_array().cloned().unwrap_or_default());
                prev["parts"] = parts.into();
            }
            _ => out.push(entry),
        }
    }
    out
}

/// The first truthy value, as JavaScript's `a || b || c`.
fn first_truthy<'a>(values: impl IntoIterator<Item = Option<&'a Value>>) -> Option<Value> {
    values
        .into_iter()
        .flatten()
        .find(|v| js::truthy(v))
        .cloned()
}

/// Extra-body fields the envelope maps; the rest is merged as native Gemini fields.
const MAPPED: [&str; 7] = [
    "responseSchema",
    "response_schema",
    "responseMimeType",
    "response_mime_type",
    "think",
    "disableThinking",
    "thinkingConfig",
];

/// `CustomGeminiCompatProvider.buildRequest`: `buildStandardEnvelope`, then
/// the extra body less the fields it already mapped.
pub(crate) fn body(req: &Request, _stream: bool) -> Obj {
    let messages = sanitize_gemini_history(&req.messages);
    let extra = &req.extra_body;
    let mut b = Obj::new();
    b.insert("contents".into(), contents(&messages).into());
    let systems: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == Role::System && !js::trim(&m.content).is_empty())
        .map(|m| m.content.as_str())
        .collect();
    if !systems.is_empty() {
        b.insert(
            "systemInstruction".into(),
            json!({ "parts": [{ "text": systems.join("\n\n") }] }),
        );
    }
    let mut config = Obj::new();
    if let Some(t) = req.temperature {
        config.insert("temperature".into(), js::number(t));
    }
    if let Some(n) = req.max_tokens {
        config.insert("maxOutputTokens".into(), n.into());
    }
    if let Some(p) = req.top_p {
        config.insert("topP".into(), js::number(p));
    }
    if let Some(stop) = req.stop.clone().filter(|s| !s.is_empty()) {
        config.insert("stopSequences".into(), stop.into());
    }
    let kind = req.response_type();
    let json_mime = (req.response_format.is_some() && kind != Some("text"))
        .then(|| Value::from("application/json"));
    if let Some(mime) = first_truthy([
        json_mime.as_ref(),
        extra.get("responseMimeType"),
        extra.get("response_mime_type"),
    ]) {
        config.insert("responseMimeType".into(), mime);
    }
    let schema = req
        .response_format
        .as_ref()
        .filter(|_| kind == Some("json_schema"))
        .and_then(|f| f["json_schema"].get("schema"));
    if let Some(schema) = first_truthy([
        schema,
        extra.get("responseSchema"),
        extra.get("response_schema"),
    ]) {
        config.insert("responseSchema".into(), schema);
    }
    let disable = extra.get("think") == Some(&Value::Bool(false))
        || extra.get("disableThinking") == Some(&Value::Bool(true))
        || extra
            .get("thinkingConfig")
            .and_then(|c| c.get("thinkingBudget"))
            .and_then(Value::as_f64)
            == Some(0.0);
    if let Some(thinking) = thinking_config(&req.model, disable) {
        config.insert("thinkingConfig".into(), thinking);
    }
    if !config.is_empty() {
        b.insert("generationConfig".into(), config.into());
    }
    if !req.tools.is_empty() {
        let declarations: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({ "name": t.name, "description": t.description, "parameters": gemini_schema(&t.parameters) }))
            .collect();
        b.insert(
            "tools".into(),
            json!([{ "functionDeclarations": declarations }]),
        );
        let mode = match req.tool_choice {
            Some(ToolChoice::Required) => "ANY",
            Some(ToolChoice::None) => "NONE",
            _ => "AUTO",
        };
        b.insert(
            "toolConfig".into(),
            json!({ "functionCallingConfig": { "mode": mode } }),
        );
    }
    for (k, v) in extra {
        if !MAPPED.contains(&k.as_str()) {
            b.insert(k.clone(), v.clone());
        }
    }
    b
}

/// [`body`] for the `gemini` provider, whose history and settings are those of
/// its compatible endpoint: used while a request carries a PDF.
pub(crate) fn document_body(req: &Request) -> Obj {
    let mut req = req.clone();
    for m in &mut req.messages {
        if let Some(raw) = &m.provider_raw
            && !raw.get("content").is_some_and(|c| c["parts"].is_array())
        {
            m.provider_raw = compat_turn(m, raw);
        }
    }
    let extra = std::mem::take(&mut req.extra_body);
    let mut b = body(&req, false);
    if let Some(cached) = extra
        .get("extra_body")
        .and_then(|e| e["google"].get("cached_content"))
    {
        b.insert("cachedContent".into(), cached.clone());
    }
    if let Some(effort) = extra.get("reasoning_effort").and_then(Value::as_str) {
        let config = b.entry("generationConfig").or_insert_with(|| json!({}));
        config["thinkingConfig"] = effort_config(&req.model, effort);
    }
    // Thought signatures belong on the part, beside the call.
    for part in b["contents"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter_map(|c| c["parts"].as_array_mut())
        .flatten()
    {
        let signature = part
            .get_mut("functionCall")
            .and_then(Value::as_object_mut)
            .and_then(|call| call.shift_remove("thoughtSignature"));
        if let Some(signature) = signature {
            part["thoughtSignature"] = signature;
        }
    }
    b
}

/// The compatible endpoint's `reasoning_effort` as the native setting it maps to.
fn effort_config(model: &str, effort: &str) -> Value {
    if model.to_lowercase().contains("2.5") {
        let budget = match effort {
            "none" => 0,
            "minimal" | "low" => 1024,
            "medium" => 8192,
            _ => 24576,
        };
        json!({ "thinkingBudget": budget })
    } else {
        let level = if effort == "none" { "minimal" } else { effort };
        json!({ "thinkingLevel": level })
    }
}

/// The native form of a tool-call turn the compatible endpoint answered, with
/// its thought signatures: Gemini 3 refuses a call without them.
fn compat_turn(m: &Message, raw: &Obj) -> Option<Obj> {
    if m.tool_calls.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !js::trim(&m.content).is_empty() {
        parts.push(json!({ "text": m.content }));
    }
    for (i, c) in m.tool_calls.iter().enumerate() {
        let mut part = json!({ "functionCall": { "name": c.name, "args": c.arguments } });
        let signature = raw.get("tool_calls").and_then(|calls| {
            [
                &calls[i]["thought_signature"],
                &calls[i]["extra_content"]["google"]["thought_signature"],
            ]
            .into_iter()
            .find(|s| js::truthy(s))
        });
        if let Some(signature) = signature {
            part["thoughtSignature"] = signature.clone();
        }
        parts.push(part);
    }
    let mut out = Obj::new();
    out.insert("content".into(), json!({ "role": "model", "parts": parts }));
    Some(out)
}

/// `mapFinishReason`.
fn finish_reason(reason: Option<&str>) -> String {
    match reason {
        None | Some("") => "stop".into(),
        Some(r) => match r.to_uppercase().as_str() {
            "STOP" => "stop".into(),
            "MAX_TOKENS" => "length".into(),
            "SAFETY" | "RECITATION" => "content_filter".into(),
            _ => r.to_lowercase(),
        },
    }
}

/// `geminiUsage`: thinking tokens count as output.
fn usage(u: Option<&Value>) -> crate::Usage {
    let u = u.filter(|u| !u.is_null());
    let n = |key: &str| u.and_then(|u| u.get(key)).and_then(Value::as_u64);
    let input = n("promptTokenCount").unwrap_or(0);
    let output = n("candidatesTokenCount").unwrap_or(0) + n("thoughtsTokenCount").unwrap_or(0);
    crate::Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: n("totalTokenCount").unwrap_or(input + output),
        cache_read_tokens: n("cachedContentTokenCount"),
        reasoning_tokens: n("thoughtsTokenCount").unwrap_or(0),
        available: u.is_some(),
        ..crate::Usage::default()
    }
}

fn arguments(args: &Value, name: &str) -> Result<Value, ClassifiedError> {
    Ok(match args {
        Value::String(raw) => crate::parse_tool_call_arguments(raw, name, "custom-gemini")?,
        Value::Null => json!({}),
        other => other.clone(),
    })
}

/// `parseResponse` of a whole `generateContent` answer.
pub(crate) fn completion(
    req: &Request,
    data: &Value,
    latency_ms: u64,
) -> Result<Completion, ClassifiedError> {
    let Some(candidate) = data["candidates"].as_array().and_then(|c| c.first()) else {
        return Err(fail(
            "custom-gemini returned no candidates",
            "custom-gemini",
        ));
    };
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut unnamed = 0;
    for part in candidate["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(t) = part["text"].as_str() {
            text.push_str(t);
        }
        let call = &part["functionCall"];
        if call.is_object() {
            let name = call["name"].as_str().unwrap_or_default();
            tool_calls.push(ToolCall {
                id: call["id"].as_str().filter(|id| !id.is_empty()).map_or_else(
                    || {
                        unnamed += 1;
                        format!("call_{}", unnamed - 1)
                    },
                    str::to_owned,
                ),
                name: name.to_owned(),
                arguments: arguments(&call["args"], name)?,
            });
        }
    }
    let provider_raw = (!tool_calls.is_empty())
        .then(|| candidate.get("content").filter(|c| js::truthy(c)))
        .flatten()
        .map(|c| {
            let mut raw = Map::new();
            raw.insert("content".into(), c.clone());
            raw
        });
    Ok(Completion {
        content: text,
        // Gemini reports STOP on tool-call turns too.
        finish_reason: if tool_calls.is_empty() {
            finish_reason(candidate["finishReason"].as_str())
        } else {
            "tool_calls".into()
        },
        tool_calls,
        usage: usage(data.get("usageMetadata")),
        model: data["modelVersion"]
            .as_str()
            .filter(|m| !m.is_empty())
            .map_or_else(|| req.model.clone(), str::to_owned),
        request_id: None,
        latency_ms,
        reasoning_content: None,
        provider_raw,
    })
}

/// `parseGeminiSseStream` state.
#[derive(Debug, Default)]
pub(crate) struct GeminiStream {
    seen: Vec<String>,
    raw_calls: Vec<Value>,
    finish: Option<String>,
    usage: Option<Value>,
}

impl GeminiStream {
    /// One `data:` payload; a payload that is not JSON is skipped, as in Node.
    pub(crate) fn event(&mut self, payload: &str) -> Vec<StreamChunk> {
        let Ok(data) = serde_json::from_str::<Value>(payload.trim()) else {
            return Vec::new();
        };
        if let Some(u) = data.get("usageMetadata").filter(|u| !u.is_null()) {
            self.usage = Some(u.clone());
        }
        let candidate = &data["candidates"][0];
        let mut out = Vec::new();
        // Node numbers id-less calls from the count before this event.
        let mut next = self.seen.len();
        for part in candidate["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(t) = part["text"].as_str().filter(|t| !t.is_empty()) {
                out.push(StreamChunk {
                    content: Some(t.to_owned()),
                    ..StreamChunk::default()
                });
            }
            let call = &part["functionCall"];
            if !call.is_object() {
                continue;
            }
            let id = call["id"].as_str().filter(|id| !id.is_empty()).map_or_else(
                || {
                    next += 1;
                    format!("call_{}", next - 1)
                },
                str::to_owned,
            );
            if self.seen.contains(&id) {
                continue;
            }
            self.seen.push(id.clone());
            let args = if js::truthy(&call["args"]) {
                call["args"].clone()
            } else {
                json!({})
            };
            let mut raw = Obj::new();
            raw.insert("name".into(), call["name"].clone());
            raw.insert("args".into(), args.clone());
            if let Some(cid) = call["id"].as_str().filter(|i| !i.is_empty()) {
                raw.insert("id".into(), cid.into());
            }
            if let Some(sig) = call
                .get("thoughtSignature")
                .or_else(|| part.get("thoughtSignature"))
                .filter(|s| !s.is_null())
            {
                raw.insert("thoughtSignature".into(), sig.clone());
            }
            self.raw_calls.push(json!({ "functionCall": raw }));
            out.push(StreamChunk {
                tool_call_delta: Some(crate::ToolCallDelta {
                    id,
                    name: call["name"].as_str().map(str::to_owned),
                    arguments: Some(js::arguments_text(&args)),
                }),
                ..StreamChunk::default()
            });
        }
        if let Some(r) = candidate["finishReason"].as_str().filter(|r| !r.is_empty()) {
            self.finish = Some(finish_reason(Some(r)));
        }
        out
    }

    /// The terminal chunk, once the body ended.
    pub(crate) fn finish(&mut self) -> Vec<StreamChunk> {
        let usage = Some(usage(self.usage.as_ref()));
        if !self.raw_calls.is_empty() {
            let mut raw = Map::new();
            raw.insert(
                "content".into(),
                json!({ "role": "model", "parts": std::mem::take(&mut self.raw_calls) }),
            );
            return vec![StreamChunk {
                usage,
                finish_reason: Some("tool_calls".into()),
                provider_raw: Some(raw),
                ..StreamChunk::default()
            }];
        }
        self.finish
            .take()
            .map(|reason| StreamChunk {
                finish_reason: Some(reason),
                usage,
                ..StreamChunk::default()
            })
            .into_iter()
            .collect()
    }
}

/// `extractErrorMessage` of the custom providers: `error.message`, then
/// `message`, then the first 300 characters (UTF-16 units) of the body. Gemini
/// errors may arrive as a one-element array.
pub(crate) fn error_message(text: &str, array: bool) -> String {
    let head = || text[..js::utf16_to_byte(text, 300)].to_owned();
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return head();
    };
    let obj = match &parsed {
        Value::Array(a) if array => a.first().unwrap_or(&Value::Null),
        other => other,
    };
    [&obj["error"]["message"], &obj["message"]]
        .into_iter()
        .find(|v| js::truthy(v))
        .map_or_else(head, |m| {
            m.as_str().map_or_else(|| m.to_string(), str::to_owned)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thinking_tiers() {
        assert_eq!(
            thinking_config("gemini-3-pro-preview", true),
            Some(json!({ "thinkingLevel": "LOW" }))
        );
        assert_eq!(
            thinking_config("gemini-3.1-flash", true),
            Some(json!({ "thinkingLevel": "MINIMAL" }))
        );
        assert_eq!(
            thinking_config("gemini-2.5-flash", true),
            Some(json!({ "thinkingBudget": 0 }))
        );
        assert_eq!(
            thinking_config("gemini-2.5-flash-lite", false),
            Some(json!({ "thinkingBudget": 512 }))
        );
        assert_eq!(thinking_config("gemini-2.5-pro", false), None);
    }

    #[test]
    fn error_messages() {
        assert_eq!(
            error_message(r#"[{"error":{"message":"quota"}}]"#, true),
            "quota"
        );
        assert_eq!(error_message(r#"{"message":"m"}"#, false), "m");
        assert_eq!(error_message("plain", false), "plain");
        assert_eq!(error_message("", false), "");
    }
}
