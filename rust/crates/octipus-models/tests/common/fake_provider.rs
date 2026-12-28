//! A scripted model provider for tests: one HTTP server on a free local port
//! that speaks the `OpenAI`, Anthropic and Ollama chat APIs (whole and
//! streamed), their embedding endpoints and their model lists.
//!
//! Replies come from a script, `{ "rules": [{ "match", "reply", "times" }],
//! "models", "embedding": { "dimension", "aliases" } }`:
//!
//! - `match`: `api`, `model`, `lastUser`, `system`, `anyText` (regular
//!   expressions, `.` matches newlines), `tool` (offered), `afterTool`,
//!   `lastCall`. All given conditions must hold; the first matching rule wins.
//! - `reply`: `text`, `toolCalls`, or `status` with `error`; `delayMs`. It
//!   may stop after its first half: `"half": "cut"` breaks the connection
//!   there, `"half": "silent"` sends nothing more.
//! - `times`: how often the rule may be used.
//!
//! A chat no rule matches gets a 500 and is reported in `unmatched`, so an
//! unexpected request never passes silently. `tests/fake_provider_server.rs`
//! holds the server to recorded answers.
#![allow(dead_code)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt as _;
use octipus_models::{Dialect, Provider};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};

const OLLAMA_TIME: &str = "2026-01-01T00:00:00Z";
const INPUT_TOKENS: u32 = 100;
const OUTPUT_TOKENS: u32 = 25;

/// The running server; it stops when dropped.
pub struct FakeProvider {
    pub url: String,
    shared: Arc<Shared>,
    server: tokio::task::JoinHandle<()>,
}

struct Shared {
    script: Value,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// How often each rule was used.
    uses: Vec<u64>,
    log: Vec<Value>,
    unmatched: Vec<Value>,
}

impl FakeProvider {
    pub async fn start(script: Value) -> Self {
        Self::start_on("127.0.0.1:0", script).await
    }

    pub async fn start_on(address: &str, script: Value) -> Self {
        let rules = script["rules"].as_array().map_or(0, Vec::len);
        let shared = Arc::new(Shared {
            script,
            seen: Mutex::new(Seen {
                uses: vec![0; rules],
                ..Seen::default()
            }),
        });
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(answer).with_state(shared.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            shared,
            server,
        }
    }

    /// An `OpenAI` client of this server.
    pub fn provider(&self) -> Provider {
        let base = format!("{}/v1", self.url);
        Provider::new("openai", Dialect::OpenAi, base, Some("k".into())).unwrap()
    }

    /// `{ log, unmatched }` so far.
    pub fn report(&self) -> Value {
        let seen = self.shared.seen.lock().unwrap();
        json!({ "log": seen.log, "unmatched": seen.unmatched })
    }

    /// Stop the server; every request must have matched. Returns the log.
    pub fn finish(self) -> Vec<Value> {
        let report = self.report();
        assert_eq!(
            report["unmatched"],
            json!([]),
            "unmatched requests: {report}"
        );
        report["log"].as_array().unwrap().clone()
    }
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        self.server.abort();
    }
}

// ── the request, as rules see it ───────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Api {
    OpenAi,
    Anthropic,
    Ollama,
    /// `/api/generate`: one prompt, no history, no tools.
    OllamaGenerate,
}

impl Api {
    fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Ollama => "ollama",
            Self::OllamaGenerate => "ollama-generate",
        }
    }
}

struct Chat {
    api: Api,
    model: String,
    stream: bool,
    system: String,
    /// The last user message that is not a tool result.
    last_user: String,
    all_text: String,
    tools: Vec<String>,
    /// The last message is a tool result.
    after_tool: bool,
    /// The tools the latest calling assistant message called.
    last_calls: Vec<String>,
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let texts: Vec<String> = parts
                .iter()
                .map(|p| match p["text"].as_str() {
                    Some(t) => t.to_owned(),
                    None if p["type"] == "tool_result" => text_of(&p["content"]),
                    None => String::new(),
                })
                .collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// The content blocks of `message` with this type.
fn blocks<'a>(message: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    let parts = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    parts.iter().filter(move |b| b["type"] == kind)
}

fn string(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

impl Chat {
    fn new(api: Api, body: &Value) -> Self {
        if api == Api::OllamaGenerate {
            let (system, prompt) = (text_of(&body["system"]), text_of(&body["prompt"]));
            return Self {
                api,
                model: string(&body["model"]),
                stream: body["stream"] != false,
                all_text: format!("{system}\n{prompt}"),
                system,
                last_user: prompt,
                tools: Vec::new(),
                after_tool: false,
                last_calls: Vec::new(),
            };
        }
        let messages = body["messages"].as_array().map_or(&[][..], Vec::as_slice);
        let is_tool_result = |m: &Value| {
            if api == Api::Anthropic {
                m["role"] == "user" && blocks(m, "tool_result").next().is_some()
            } else {
                m["role"] == "tool"
            }
        };
        let mut system = vec![text_of(&body["system"])];
        system.extend(
            messages
                .iter()
                .filter(|m| m["role"] == "system")
                .map(|m| text_of(&m["content"])),
        );
        let mut all_text = system.clone();
        all_text.extend(messages.iter().map(|m| text_of(&m["content"])));
        system.retain(|s| !s.is_empty());
        let last_calls = messages
            .iter()
            .rev()
            .filter(|m| m["role"] == "assistant")
            .find_map(|m| {
                if let Some(calls) = m["tool_calls"].as_array() {
                    let names = calls.iter().map(|c| string(&c["function"]["name"]));
                    return Some(names.collect());
                }
                let names: Vec<String> =
                    blocks(m, "tool_use").map(|b| string(&b["name"])).collect();
                (!names.is_empty()).then_some(names)
            });
        Self {
            api,
            model: string(&body["model"]),
            // Ollama streams unless told not to, the others only when asked.
            stream: if api == Api::Ollama {
                body["stream"] != false
            } else {
                body["stream"] == true
            },
            system: system.join("\n"),
            last_user: messages
                .iter()
                .rev()
                .find(|m| m["role"] == "user" && !is_tool_result(m))
                .map(|m| text_of(&m["content"]))
                .unwrap_or_default(),
            all_text: all_text.join("\n"),
            tools: body["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| string(t["function"].get("name").unwrap_or(&t["name"])))
                .collect(),
            after_tool: messages.last().is_some_and(is_tool_result),
            last_calls: last_calls.unwrap_or_default(),
        }
    }

    fn matches(&self, rule: &Value) -> bool {
        let m = &rule["match"];
        let given = |key: &str| m[key].as_str().filter(|s| !s.is_empty());
        let fits = |key: &str, text: &str| given(key).is_none_or(|p| pattern(p).is_match(text));
        given("api").is_none_or(|a| a == self.api.name())
            && fits("model", &self.model)
            && fits("lastUser", &self.last_user)
            && fits("system", &self.system)
            && fits("anyText", &self.all_text)
            && given("tool").is_none_or(|t| self.tools.iter().any(|x| x == t))
            && m["afterTool"]
                .as_bool()
                .is_none_or(|after| after == self.after_tool)
            && given("lastCall").is_none_or(|t| self.last_calls.iter().any(|x| x == t))
    }

    fn view(&self) -> Value {
        json!({
            "api": self.api.name(), "model": self.model, "stream": self.stream, "system": self.system,
            "lastUser": self.last_user, "allText": self.all_text, "tools": self.tools,
            "afterTool": self.after_tool, "lastCalls": self.last_calls,
        })
    }

    /// The scripted calls as `(id, name, arguments)`. Ids follow from the
    /// content, not from the order of arrival, so parallel requests are stable.
    fn calls<'a>(&self, reply: &'a Value) -> Vec<(String, &'a str, &'a Value)> {
        let calls = reply["toolCalls"].as_array().map_or(&[][..], Vec::as_slice);
        let id = |i: usize, name: &str, args: &Value| {
            let key = format!("{}\0{name}\0{args}\0{i}", self.last_user);
            let hash = Sha1::digest(key);
            hash.iter().take(6).fold("call_".to_owned(), |mut id, b| {
                write!(id, "{b:02x}").unwrap();
                id
            })
        };
        calls
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let (name, args) = (c["name"].as_str().unwrap(), &c["arguments"]);
                (id(i, name, args), name, args)
            })
            .collect()
    }
}

fn pattern(p: &str) -> Regex {
    RegexBuilder::new(p)
        .dot_matches_new_line(true)
        .build()
        .unwrap_or_else(|e| panic!("script pattern {p:?}: {e}"))
}

// ── replies in each dialect ────────────────────────────────────────────

/// The first `n` UTF-16 units of `s` (JavaScript's `slice`), whole characters only.
fn cut(s: &str, n: usize) -> &str {
    let mut units = 0;
    let end = s.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > n
    });
    end.map_or(s, |(at, _)| &s[..at])
}

fn halves(s: &str) -> (&str, &str) {
    s.split_at(cut(s, s.encode_utf16().count() / 2).len())
}

/// `text` in two pieces, split at a space, so that clients must join deltas.
fn pieces(reply: &Value) -> Vec<&str> {
    let text = reply["text"].as_str().unwrap_or_default();
    let from = halves(text).0.len();
    match text[from..].find(' ') {
        Some(at) if from + at > 0 => vec![&text[..from + at], &text[from + at..]],
        _ if text.is_empty() => Vec::new(),
        _ => vec![text],
    }
}

fn openai_usage() -> Value {
    json!({ "prompt_tokens": INPUT_TOKENS, "completion_tokens": OUTPUT_TOKENS, "total_tokens": INPUT_TOKENS + OUTPUT_TOKENS })
}

fn openai(chat: &Chat, reply: &Value) -> Value {
    let calls: Vec<Value> = chat
        .calls(reply)
        .into_iter()
        .map(|(id, name, args)| {
            json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args.to_string() } })
        })
        .collect();
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut message = json!({ "role": "assistant", "content": reply["text"] });
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
    }
    json!({
        "id": "chatcmpl-fake", "object": "chat.completion", "created": 1, "model": chat.model,
        "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
        "usage": openai_usage(),
    })
}

fn openai_stream(chat: &Chat, reply: &Value) -> Vec<String> {
    let event = |delta: Value, finish: Option<&str>| {
        json!({
            "id": "chatcmpl-fake", "object": "chat.completion.chunk", "created": 1, "model": chat.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        })
    };
    let mut out = vec![event(json!({ "role": "assistant", "content": "" }), None)];
    out.extend(
        pieces(reply)
            .into_iter()
            .map(|p| event(json!({ "content": p }), None)),
    );
    let calls = chat.calls(reply);
    for (i, (id, name, args)) in calls.iter().enumerate() {
        let args = args.to_string();
        let (a, b) = halves(&args);
        out.push(event(
            json!({ "tool_calls": [{ "index": i, "id": id, "type": "function", "function": { "name": name, "arguments": a } }] }),
            None,
        ));
        out.push(event(
            json!({ "tool_calls": [{ "index": i, "function": { "arguments": b } }] }),
            None,
        ));
    }
    let finish = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut last = event(json!({}), Some(finish));
    last["usage"] = openai_usage();
    out.push(last);
    let mut lines: Vec<String> = out.iter().map(|e| format!("data: {e}\n\n")).collect();
    lines.push("data: [DONE]\n\n".into());
    lines
}

fn anthropic(chat: &Chat, reply: &Value) -> Value {
    let mut content = Vec::new();
    if let Some(text) = reply["text"].as_str().filter(|t| !t.is_empty()) {
        content.push(json!({ "type": "text", "text": text }));
    }
    let calls = chat.calls(reply);
    let stop = if calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    content.extend(calls.into_iter().map(|(id, name, args)| {
        json!({ "type": "tool_use", "id": id.replace("call_", "toolu_"), "name": name, "input": args })
    }));
    json!({
        "id": "msg_fake", "type": "message", "role": "assistant", "model": chat.model, "content": content,
        "stop_reason": stop, "stop_sequence": null,
        "usage": { "input_tokens": INPUT_TOKENS, "output_tokens": OUTPUT_TOKENS },
    })
}

fn anthropic_stream(chat: &Chat, reply: &Value) -> Vec<String> {
    let whole = anthropic(chat, reply);
    let mut start = whole.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"]["output_tokens"] = json!(0);
    let mut out = vec![json!({ "type": "message_start", "message": start })];
    for (index, block) in whole["content"].as_array().unwrap().iter().enumerate() {
        let mut opening = block.clone();
        let deltas: Vec<Value> = if block["type"] == "text" {
            opening["text"] = json!("");
            pieces(reply)
                .into_iter()
                .map(|p| json!({ "type": "text_delta", "text": p }))
                .collect()
        } else {
            opening["input"] = json!({});
            let args = block["input"].to_string();
            let (a, b) = halves(&args);
            [a, b]
                .map(|p| json!({ "type": "input_json_delta", "partial_json": p }))
                .into()
        };
        out.push(
            json!({ "type": "content_block_start", "index": index, "content_block": opening }),
        );
        out.extend(
            deltas
                .into_iter()
                .map(|d| json!({ "type": "content_block_delta", "index": index, "delta": d })),
        );
        out.push(json!({ "type": "content_block_stop", "index": index }));
    }
    out.push(json!({
        "type": "message_delta", "delta": { "stop_reason": whole["stop_reason"], "stop_sequence": null },
        "usage": { "output_tokens": OUTPUT_TOKENS },
    }));
    out.push(json!({ "type": "message_stop" }));
    out.iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

/// One Ollama object: `field` carries the text (`message` or `response`).
fn ollama_line(chat: &Chat, field: &str, value: &Value, done: bool) -> Value {
    let mut line = json!({ "model": chat.model, "created_at": OLLAMA_TIME, field: value });
    if done {
        let stats = json!({
            "done": true, "done_reason": "stop", "total_duration": 1, "load_duration": 1,
            "prompt_eval_count": INPUT_TOKENS, "prompt_eval_duration": 1,
            "eval_count": OUTPUT_TOKENS, "eval_duration": 1,
        });
        let Value::Object(stats) = stats else {
            unreachable!()
        };
        line.as_object_mut().unwrap().extend(stats);
    } else {
        line["done"] = json!(false);
    }
    line
}

fn ollama(chat: &Chat, reply: &Value, content: &str) -> Value {
    if chat.api == Api::OllamaGenerate {
        return ollama_line(chat, "response", &json!(content), true);
    }
    let mut message = json!({ "role": "assistant", "content": content });
    let calls: Vec<Value> = chat
        .calls(reply)
        .into_iter()
        .map(|(_, name, args)| json!({ "function": { "name": name, "arguments": args } }))
        .collect();
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
    }
    ollama_line(chat, "message", &message, true)
}

fn ollama_stream(chat: &Chat, reply: &Value) -> Vec<String> {
    let mut lines: Vec<Value> = pieces(reply)
        .into_iter()
        .map(|p| {
            if chat.api == Api::OllamaGenerate {
                ollama_line(chat, "response", &json!(p), false)
            } else {
                let message = json!({ "role": "assistant", "content": p });
                ollama_line(chat, "message", &message, false)
            }
        })
        .collect();
    lines.push(ollama(chat, reply, ""));
    lines.iter().map(|l| format!("{l}\n")).collect()
}

// ── embeddings: hashed bags of words, similar when texts share words ───

const STOPWORDS: &str = " the and for are was were what who how why when where which with this that from have \
     has had our your you they them their there about can could would should does did not but all \
     any into out over its his her she him per also just than then some tell please ";

fn embed(text: &str, options: &Value) -> Vec<f64> {
    let dimension = options["dimension"].as_u64().unwrap_or(512);
    let mut terms = BTreeSet::new();
    for word in pattern(r"[\p{L}\p{N}]+").find_iter(&text.to_lowercase()) {
        let word = word.as_str();
        if word.encode_utf16().count() >= 3 && !STOPWORDS.contains(&format!(" {word} ")) {
            let concept = options["aliases"][word].as_str().unwrap_or(word);
            // UTF-16 units: five of them can end inside a character.
            terms.insert(concept.encode_utf16().take(5).collect::<Vec<u16>>());
        }
    }
    if terms.is_empty() {
        terms.insert("\0empty".encode_utf16().collect());
    }
    let mut vector = vec![0.0; usize::try_from(dimension).unwrap()];
    for term in terms {
        // FNV-1a over UTF-16 units.
        let hash = term.iter().fold(0x811c_9dc5_u32, |h, unit| {
            (h ^ u32::from(*unit)).wrapping_mul(0x0100_0193)
        });
        vector[usize::try_from(u64::from(hash) % dimension).unwrap()] += 1.0;
    }
    let norm = vector.iter().map(|x: &f64| x * x).sum::<f64>().sqrt();
    vector.iter().map(|x| x / norm).collect()
}

/// `input` as a list of texts: one string or many.
fn inputs(body: &Value) -> Vec<String> {
    match &body["input"] {
        Value::Array(texts) => texts.iter().map(string).collect(),
        one => vec![string(one)],
    }
}

// ── the server ─────────────────────────────────────────────────────────

fn send(status: u16, body: &Value) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// A reply that is not streamed.
fn whole(body: &Value, half: Option<&str>) -> Response {
    if half.is_none() {
        return send(200, body);
    }
    let text = body.to_string();
    let (a, b) = halves(&text);
    stream("application/json", vec![a.to_owned(), b.to_owned()], half)
}

fn stream(content_type: &str, mut parts: Vec<String>, half: Option<&str>) -> Response {
    if half.is_some() {
        parts.truncate(parts.len() / 2);
    }
    let parts = futures_util::stream::iter(parts).map(|p| Ok(Bytes::from(p)));
    let body = match half {
        None => Body::from_stream(parts),
        Some("silent") => Body::from_stream(parts.chain(futures_util::stream::pending())),
        Some(_) => {
            // Time for the parts to leave before the connection breaks.
            let broken = futures_util::stream::once(async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Err(std::io::Error::other("cut"))
            });
            Body::from_stream(parts.chain(broken))
        }
    };
    Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap()
}

/// Dates in a prompt vary in length and would move the log's cut.
fn mask_clocks(s: &str) -> String {
    let http = pattern(
        r"\b(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT\b",
    );
    let long = pattern(
        r"\b(Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday), [A-Z][a-z]+ \d{1,2}, \d{4} \d{1,2}:\d{2}( \([A-Za-z/_+-]+\))?",
    );
    let s = http.replace_all(s, "<http-date>");
    long.replace_all(&s, "<long-date>").into_owned()
}

impl Shared {
    fn log(&self, api: &str, path: &str, model: &Value) {
        let entry = json!({ "api": api, "path": path, "model": string(model), "rule": null });
        self.seen.lock().unwrap().log.push(entry);
    }

    fn invalid(&self, status: u16, path: &str, reason: &str, message: &str) -> Response {
        eprintln!("[fake provider] UNMATCHED {reason}");
        let mut seen = self.seen.lock().unwrap();
        seen.unmatched
            .push(json!({ "path": path, "view": { "lastUser": reason } }));
        seen.log.push(json!({ "api": "invalid", "path": path, "model": "", "rule": null, "lastUser": reason }));
        send(status, &json!({ "error": message }))
    }

    fn get(&self, path: &str) -> Option<Response> {
        let names: Vec<&str> = match self.script["models"].as_array() {
            Some(names) => names.iter().filter_map(Value::as_str).collect(),
            None => vec!["fake-model"],
        };
        let list = |f: &dyn Fn(&str) -> Value| -> Value { names.iter().map(|n| f(n)).collect() };
        let body = if path.ends_with("/health/liveliness") {
            self.log("health", path, &Value::Null);
            json!({ "status": "ok" })
        } else if path.ends_with("/model/info") {
            self.log("models", path, &Value::Null);
            json!({ "data": list(&|id| json!({ "model_name": id, "litellm_params": { "model": format!("openai/{id}") } })) })
        } else if path.ends_with("/models") {
            self.log("models", path, &Value::Null);
            json!({ "object": "list", "data": list(&|id| json!({ "id": id, "object": "model", "created": 1, "owned_by": "conformance" })) })
        } else {
            match path {
                "/" => json!({ "status": "fake provider ok" }),
                "/api/version" => json!({ "version": "0.0.0-conformance" }),
                "/api/tags" => json!({ "models": list(&|name| json!({
                    "name": name, "model": name, "modified_at": OLLAMA_TIME, "size": 1, "digest": "fake",
                    "details": { "parameter_size": "8B", "family": "fake" },
                })) }),
                "/searxng/search" => json!({ "results": [{
                    "title": "Conformance result", "url": "https://example.invalid/",
                    "content": "Fixed search snippet.", "engine": "conformance",
                }] }),
                _ => return None,
            }
        };
        Some(send(200, &body))
    }

    async fn post(&self, path: &str, body: &Value) -> Option<Response> {
        let embed = |text: &String| embed(text, &self.script["embedding"]);
        let model = &body["model"];
        let api = match path {
            "/api/chat" => Api::Ollama,
            "/api/generate" => Api::OllamaGenerate,
            "/api/show" => {
                return Some(send(
                    200,
                    &json!({
                        "details": { "parameter_size": "8B", "family": "fake" },
                        "model_info": { "general.context_length": 32768 },
                        "capabilities": ["completion", "tools"],
                    }),
                ));
            }
            "/api/embeddings" => {
                self.log("embeddings", path, model);
                let vector = embed(&string(&body["prompt"]));
                return Some(send(200, &json!({ "embedding": vector })));
            }
            "/api/embed" => {
                self.log("embeddings", path, model);
                let vectors: Vec<_> = inputs(body).iter().map(embed).collect();
                return Some(send(200, &json!({ "model": model, "embeddings": vectors })));
            }
            p if p.ends_with("/embeddings") => {
                self.log("embeddings", path, model);
                let texts = inputs(body);
                let data: Vec<Value> = texts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| json!({ "object": "embedding", "index": i, "embedding": embed(t) }))
                    .collect();
                let mut answer = Map::from_iter([("object".to_owned(), json!("list"))]);
                if !model.is_null() {
                    answer.insert("model".into(), model.clone());
                }
                answer.insert("data".into(), data.into());
                answer.insert(
                    "usage".into(),
                    json!({ "prompt_tokens": texts.len(), "total_tokens": texts.len() }),
                );
                return Some(send(200, &answer.into()));
            }
            p if p.ends_with("/chat/completions") => Api::OpenAi,
            p if p.ends_with("/messages") => Api::Anthropic,
            _ => return None,
        };
        Some(self.chat(path, &Chat::new(api, body)).await)
    }

    /// The reply of the first rule that matches and is not used up.
    fn take(&self, path: &str, chat: &Chat) -> Option<&Value> {
        let rules = self.script["rules"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut seen = self.seen.lock().unwrap();
        let rule = rules.iter().enumerate().position(|(i, r)| {
            r["times"].as_u64().is_none_or(|n| seen.uses[i] < n) && chat.matches(r)
        });
        seen.log.push(json!({
            "api": chat.api.name(), "path": path, "model": chat.model, "rule": rule,
            "lastUser": cut(&mask_clocks(&chat.last_user), 160),
            "afterTool": chat.after_tool, "tools": chat.tools.len(),
        }));
        if let Some(i) = rule {
            seen.uses[i] += 1;
            return Some(&rules[i]["reply"]);
        }
        eprintln!("[fake provider] UNMATCHED {path} {}", chat.view());
        seen.unmatched
            .push(json!({ "path": path, "view": chat.view() }));
        None
    }

    async fn chat(&self, path: &str, chat: &Chat) -> Response {
        let Some(reply) = self.take(path, chat) else {
            let message = format!(
                "conformance fake provider: no scripted reply for {} request (lastUser: {})",
                chat.api.name(),
                cut(&chat.last_user, 80)
            );
            return send(
                500,
                &json!({ "error": { "type": "conformance_unmatched", "message": message } }),
            );
        };
        if let Some(ms) = reply["delayMs"].as_u64() {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        if let Some(status) = reply["status"].as_u64() {
            let message = reply["error"].as_str().unwrap_or("scripted error");
            return send(
                u16::try_from(status).unwrap(),
                &json!({ "error": { "type": "scripted_error", "message": message } }),
            );
        }
        let text = reply["text"].as_str().unwrap_or_default();
        let half = reply["half"].as_str();
        match (chat.api, chat.stream) {
            (Api::OllamaGenerate, _) if !chat.calls(reply).is_empty() => send(
                400,
                &json!({ "error": "fake provider: /api/generate cannot return tool calls" }),
            ),
            (Api::OpenAi, false) => whole(&openai(chat, reply), half),
            (Api::OpenAi, true) => stream("text/event-stream", openai_stream(chat, reply), half),
            (Api::Anthropic, false) => whole(&anthropic(chat, reply), half),
            (Api::Anthropic, true) => {
                stream("text/event-stream", anthropic_stream(chat, reply), half)
            }
            (_, false) => whole(&ollama(chat, reply, text), half),
            (_, true) => stream("application/x-ndjson", ollama_stream(chat, reply), half),
        }
    }
}

async fn answer(State(shared): State<Arc<Shared>>, request: Request) -> Response {
    let (method, path) = (request.method().clone(), request.uri().path().to_owned());
    let known = match method {
        Method::GET => shared.get(&path),
        // A health probe: any answer means reachable.
        Method::HEAD => Some(send(200, &json!({}))),
        Method::POST => {
            let raw = to_bytes(request.into_body(), usize::MAX).await.unwrap();
            let raw = String::from_utf8_lossy(&raw);
            let body = if raw.is_empty() {
                Ok(json!({}))
            } else {
                serde_json::from_str(&raw)
            };
            let Ok(body) = body else {
                let reason = format!("request body is not JSON: {}", cut(&raw, 200));
                return shared.invalid(400, &path, &reason, &reason);
            };
            shared.post(&path, &body).await
        }
        _ => None,
    };
    known.unwrap_or_else(|| {
        let reason = format!("unknown route {method} {path}");
        shared.invalid(404, &path, &reason, &format!("fake provider: {reason}"))
    })
}
