//! Every dialect against the conformance fake provider
//! (conformance/src/fake-provider.ts, run by tests/fake-provider-peer.ts):
//! provider x {complete, stream} x {text, tool call, tool round trip,
//! parallel calls, text + call, HTTP errors}. Needs the repository's
//! `node_modules`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/node_reference.rs"]
mod node_reference;
use node_reference::{in_node_reference, node_reference};
use std::path::Path;
use std::process::Stdio;

use octipus_models::{
    ClassifiedError, Completion, Dialect, FailoverReason as F, Message, OllamaOptions, Provider,
    Request, ToolCall, ToolSpec, collect,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};

const HELLO: &str = "Hello there, from the fake provider.";
const SUNNY: &str = "It is sunny in Berlin.";
/// The (status, provider error message, expected reason) table of scripted HTTP errors.
const ERRORS: &[(u16, &str, F)] = &[
    (429, "Rate limit reached for requests", F::RateLimit),
    (401, "Invalid API key provided", F::AuthFailed),
    (403, "forbidden", F::AuthFailed),
    (402, "payment required", F::QuotaExhausted),
    (
        400,
        "This model's maximum context length is 8192 tokens",
        F::ContextTooBig,
    ),
    (404, "model not found", F::AbortFatal),
    (500, "boom", F::ProviderDown),
    (503, "unavailable", F::ProviderDown),
];

fn script() -> Value {
    let weather = json!({ "name": "get_weather", "arguments": { "city": "Berlin", "days": 3, "units": { "temp": "C" } } });
    let mut rules = vec![
        json!({ "match": { "lastUser": "^say hello$" }, "reply": { "text": HELLO } }),
        json!({ "match": { "lastUser": "^weather$", "tool": "get_weather", "afterTool": false }, "reply": { "toolCalls": [weather] } }),
        json!({ "match": { "afterTool": true, "lastCall": "get_weather" }, "reply": { "text": SUNNY } }),
        json!({ "match": { "lastUser": "^two tools$" }, "reply": { "toolCalls": [
            { "name": "get_weather", "arguments": { "city": "Paris" } },
            { "name": "get_time", "arguments": { "zone": "UTC" } },
        ] } }),
        json!({ "match": { "lastUser": "^check first$", "system": "^You are terse\\.$" }, "reply": { "text": "Let me check.", "toolCalls": [weather] } }),
    ];
    for (status, error, _) in ERRORS {
        rules.push(json!({ "match": { "lastUser": format!("^err {status}$") }, "reply": { "status": status, "error": error } }));
    }
    json!({ "rules": rules })
}

struct Fake {
    child: Child,
    url: String,
}

impl Fake {
    async fn start() -> Self {
        let root = node_reference();
        let mut child = Command::new(root.join("node_modules/.bin/tsx"))
            .arg(in_node_reference(
                &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-provider-peer.ts"),
            ))
            .arg(script().to_string())
            .env("TSX_TSCONFIG_PATH", root.join("tsconfig.json"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("the repository's node_modules (tsx) is required");
        let mut first = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut first)
            .await
            .unwrap();
        Self {
            url: first.trim().to_owned(),
            child,
        }
    }

    /// Close the peer; every request must have matched a scripted rule.
    async fn finish(mut self) -> Value {
        drop(self.child.stdin.take());
        let mut out = String::new();
        self.child
            .stdout
            .as_mut()
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        assert!(self.child.wait().await.unwrap().success());
        let report: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
        assert_eq!(
            report["unmatched"],
            json!([]),
            "unmatched requests: {report}"
        );
        report
    }
}

fn tools() -> Vec<ToolSpec> {
    ["get_weather", "get_time"]
        .iter()
        .map(|name| ToolSpec {
            name: (*name).into(),
            description: format!("{name} tool"),
            parameters: json!({ "type": "object", "properties": {} }),
            strict: false,
        })
        .collect()
}

fn request(messages: Vec<Message>) -> Request {
    Request {
        model: "fake-model".into(),
        messages,
        tools: tools(),
        max_tokens: Some(256),
        ..Request::default()
    }
}

/// Run `req` whole or streamed; streamed text must arrive in more than one delta.
async fn run(p: &Provider, req: &Request, stream: bool) -> Result<Completion, ClassifiedError> {
    if !stream {
        return p.complete(req).await;
    }
    let mut deltas = Vec::new();
    let c = collect(&mut p.stream(req).await?, req, |d| {
        deltas.push(d.to_owned());
    })
    .await?;
    assert_eq!(deltas.concat(), c.content);
    if !c.content.is_empty() {
        assert!(
            deltas.len() >= 2,
            "{} streamed in one piece: {deltas:?}",
            p.name()
        );
    }
    Ok(c)
}

fn assert_usage(p: &Provider, c: &Completion) {
    let u = &c.usage;
    assert_eq!(
        (u.input_tokens, u.output_tokens, u.total_tokens, u.available),
        (100, 25, 125, true),
        "{}",
        p.name()
    );
    assert_eq!(c.model, "fake-model");
}

fn assert_id(p: &Provider, call: &ToolCall) {
    let prefix = match p.dialect() {
        Dialect::Anthropic => "toolu_",
        Dialect::OpenAi | Dialect::Ollama | Dialect::Gemini => "call_",
    };
    assert!(call.id.starts_with(prefix), "{}: {}", p.name(), call.id);
}

/// HTTP errors, classified the same way whole or streamed.
async fn assert_errors(p: &Provider, wire: Dialect, stream: bool) {
    let ctx = format!("{} stream={stream}", p.name());
    for (status, error, reason) in ERRORS {
        let err = run(
            p,
            &request(vec![Message::user(format!("err {status}"))]),
            stream,
        )
        .await
        .unwrap_err();
        assert_eq!(
            (err.reason, err.status),
            (*reason, Some(*status)),
            "{ctx}: {err:?}"
        );
        assert_eq!(err.provider_hint.as_deref(), Some(p.name()));
        // Node's whole Gemini and OpenRouter calls word some errors their own way.
        let expected = match (wire, p.name(), status) {
            (Dialect::OpenAi, "gemini", _) if !stream => (*error).to_owned(),
            (Dialect::OpenAi, "openrouter", 429) if !stream => {
                format!("OpenRouter rate limit: {error}")
            }
            (Dialect::OpenAi, "openrouter", 402) if !stream => format!(
                "OpenRouter credit exhausted: {error}. Add credits at https://openrouter.ai/settings/credits"
            ),
            (Dialect::OpenAi, ..) => format!("{status} {error}"),
            (Dialect::Anthropic | Dialect::Ollama | Dialect::Gemini, ..) => {
                format!(r#"{{"error":{{"type":"scripted_error","message":"{error}"}}}}"#)
            }
        };
        assert_eq!(err.message, expected, "{ctx}");
    }
}

/// Retries Node's `OpenAI` SDK adds to each of the three retryable scripted
/// errors (429, 500, 503; no `Retry-After`): `maxRetries` on the `OpenAI`
/// wire, none for the whole Gemini call and the native wires, which retry
/// only a 429 that names a `Retry-After`.
fn sdk_retries(name: &str, wire: Dialect, stream: bool) -> usize {
    match wire {
        Dialect::OpenAi if name == "gemini" && !stream => 0,
        Dialect::OpenAi if name == "litellm" => 1,
        Dialect::OpenAi => 2,
        _ => 0,
    }
}

/// The fake provider's name for the API a wire speaks.
fn fake_api(wire: Dialect) -> &'static str {
    match wire {
        Dialect::OpenAi => "openai",
        Dialect::Anthropic => "anthropic",
        Dialect::Ollama => "ollama",
        Dialect::Gemini => unreachable!("native Gemini is not in the fake provider matrix"),
    }
}

async fn matrix(name: &str, dialect: Dialect) {
    matrix_on(name, dialect, dialect).await;
}

fn provider_on(name: &str, dialect: Dialect, wire: Dialect, base: String) -> Provider {
    let p = Provider::new(name, dialect, base, Some("test-key".into())).unwrap();
    if dialect == Dialect::Ollama && wire == Dialect::Ollama {
        return p.with_ollama(OllamaOptions {
            context_length: Some(1_000_000),
            ..OllamaOptions::default()
        });
    }
    p
}

/// `wire` is the dialect actually spoken: Ollama answers on `/v1` (`OpenAI`)
/// unless a pinned context window sends it to native `/api/chat`.
async fn matrix_on(name: &str, dialect: Dialect, wire: Dialect) {
    let fake = Fake::start().await;
    let base = match dialect {
        Dialect::Ollama => fake.url.clone(),
        Dialect::OpenAi | Dialect::Anthropic | Dialect::Gemini => format!("{}/v1", fake.url),
    };
    let p = provider_on(name, dialect, wire, base);
    let tool_finish = if wire == Dialect::Ollama {
        "stop"
    } else {
        "tool_calls"
    };
    let mut ids = Vec::new();

    for stream in [false, true] {
        let ctx = format!("{name} stream={stream}");
        // text
        let c = run(&p, &request(vec![Message::user("say hello")]), stream)
            .await
            .unwrap();
        assert_eq!(
            (c.content.as_str(), c.finish_reason.as_str()),
            (HELLO, "stop"),
            "{ctx}"
        );
        assert!(c.tool_calls.is_empty(), "{ctx}");
        assert_usage(&p, &c);

        // tool call, then the round trip through a tool result
        let ask = Message::user("weather");
        let c = run(&p, &request(vec![ask.clone()]), stream).await.unwrap();
        assert_eq!(c.finish_reason, tool_finish, "{ctx}");
        assert_eq!(c.tool_calls.len(), 1, "{ctx}");
        let call = c.tool_calls[0].clone();
        assert_eq!(call.name, "get_weather");
        assert_eq!(
            call.arguments,
            json!({ "city": "Berlin", "days": 3, "units": { "temp": "C" } }),
            "{ctx}"
        );
        assert_id(&p, &call);
        ids.push(call.id.clone());
        assert_usage(&p, &c);
        let history = vec![
            ask,
            Message::assistant("", vec![call.clone()]),
            Message::tool_result(&call, "sunny, 24C"),
        ];
        let c = run(&p, &request(history), stream).await.unwrap();
        assert_eq!(
            (c.content.as_str(), c.tool_calls.len()),
            (SUNNY, 0),
            "{ctx}"
        );

        // parallel calls keep their order and their own arguments
        let c = run(&p, &request(vec![Message::user("two tools")]), stream)
            .await
            .unwrap();
        let got: Vec<_> = c
            .tool_calls
            .iter()
            .map(|t| (t.name.as_str(), t.arguments.clone()))
            .collect();
        assert_eq!(
            got,
            [
                ("get_weather", json!({ "city": "Paris" })),
                ("get_time", json!({ "zone": "UTC" }))
            ],
            "{ctx}"
        );
        assert_ne!(c.tool_calls[0].id, c.tool_calls[1].id);

        // text and a call in one turn; the system prompt reaches the provider
        let c = run(
            &p,
            &request(vec![
                Message::system("You are terse."),
                Message::user("check first"),
            ]),
            stream,
        )
        .await
        .unwrap();
        assert_eq!(
            (c.content.as_str(), c.tool_calls.len()),
            ("Let me check.", 1),
            "{ctx}"
        );

        assert_errors(&p, wire, stream).await;
    }
    // Fake call ids derive from content: whole and streamed calls agree (Ollama sends none; ids are ours).
    if wire != Dialect::Ollama {
        assert_eq!(ids[0], ids[1], "{name}");
    }

    let report = fake.finish().await;
    let api = fake_api(wire);
    let log = report["log"].as_array().unwrap();
    let requests: usize = [false, true]
        .into_iter()
        .map(|stream| 5 + ERRORS.len() + 3 * sdk_retries(p.name(), wire, stream))
        .sum();
    assert_eq!(log.len(), requests, "{report}");
    assert!(
        log.iter().all(|e| e["api"] == api && !e["rule"].is_null()),
        "{report}"
    );
}

#[tokio::test]
async fn openai() {
    matrix("openai", Dialect::OpenAi).await;
}

#[tokio::test]
async fn gemini_openai_compatible() {
    matrix("gemini", Dialect::OpenAi).await;
}

#[tokio::test]
async fn deepseek_openai_compatible() {
    matrix("deepseek", Dialect::OpenAi).await;
}

#[tokio::test]
async fn remaining_openai_compatible_presets() {
    for name in ["mistral", "grok", "openrouter", "moonshot", "zai", "meta"] {
        assert_eq!(Provider::preset(name).unwrap().0, Dialect::OpenAi);
        matrix(name, Dialect::OpenAi).await;
    }
}

#[tokio::test]
async fn anthropic() {
    matrix("anthropic", Dialect::Anthropic).await;
}

#[tokio::test]
async fn ollama() {
    matrix_on("ollama", Dialect::Ollama, Dialect::OpenAi).await;
}

#[tokio::test]
async fn ollama_native_with_pinned_context() {
    matrix_on("ollama", Dialect::Ollama, Dialect::Ollama).await;
}
