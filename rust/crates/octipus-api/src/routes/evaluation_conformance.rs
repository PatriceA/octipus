//! `runConformanceTests` (src/models/testing/conformance.ts, test-fixtures.ts)
//! and `saveConformanceRun`.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use octipus_models::content::Content;
use octipus_models::embed::EmbedContext;
use octipus_models::registry::ModelConfigRow;
use octipus_models::{Completion, Message, Provider, Request, ToolCall, ToolSpec, js};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::{args_of, complete, elapsed_ms, extra_body, provider, slice16, unique, with_png};
use crate::AppState;

const TINY_RED_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==";
const BASIC: &str = "What is 2+2? Answer with just the number.";
const MULTI_FIRST: &str = "My name is TestBot. Please remember it.";
const MULTI_SECOND: &str = "What is my name?";
const FRENCH_SYSTEM: &str = "Always respond in French, no matter what language the user uses.";
const FRENCH_USER: &str = "Hello, how are you today?";
const TOOL_PROMPT: &str = "Please add 5 and 3 using the add_numbers tool.";
const STRUCTURED: &str =
    "List 3 colors as a JSON array of strings. Return only valid JSON, no explanation.";
const VISION: &str = "Describe this image briefly. What color is the pixel?";

/// The tests, in order, with their required capability.
pub(super) const TESTS: [(&str, &str); 12] = [
    ("basic-completion", "chat"),
    ("streaming", "streaming"),
    ("multi-turn", "multiturn"),
    ("system-prompt", "systemRole"),
    ("tool-calling", "tools"),
    ("tool-result-handling", "tools"),
    ("structured-output", "structuredOutput"),
    ("vision", "media"),
    ("image-in-message", "media"),
    ("image-after-tool-result", "media"),
    ("embeddings", "embeddings"),
    ("error-handling", "chat"),
];

fn add_numbers() -> ToolSpec {
    ToolSpec {
        name: "add_numbers".into(),
        description: "Add two numbers together and return the sum.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "a": { "type": "number", "description": "First number" },
                "b": { "type": "number", "description": "Second number" },
            },
            "required": ["a", "b"],
        }),
        strict: false,
    }
}

fn view_image() -> ToolSpec {
    ToolSpec {
        name: "view_image".into(),
        description: "Look at an image file".into(),
        parameters: json!({ "type": "object", "properties": { "source": { "type": "string" } }, "required": ["source"] }),
        strict: false,
    }
}

/// `capabilitiesFromModel`.
fn capabilities(m: &ModelConfigRow) -> Map<String, Value> {
    let topics = m.topics.clone().unwrap_or_default();
    let has = |t: &str| topics.iter().any(|x| x == t);
    let embedding = has("embedding");
    let chat = !embedding && !has("ocr") && !has("vision");
    let structured = m.supports_tools
        && chat
        && (m.provider != "anthropic"
            || js::truthy(&crate::routes::models::admin::capabilities(m)["structuredOutput"]));
    let mut c = Map::new();
    for (k, v) in [
        ("chat", chat),
        ("streaming", m.supports_streaming && chat),
        ("multiturn", chat),
        ("systemRole", chat),
        ("tools", m.supports_tools && chat),
        ("structuredOutput", structured),
        ("media", m.supports_vision),
        ("embeddings", embedding),
    ] {
        c.insert(k.into(), v.into());
    }
    c
}

/// `computeTestTimeout`.
fn test_timeout(m: &ModelConfigRow, base: f64, explicit: bool) -> f64 {
    if explicit {
        return base;
    }
    let id = m.model_id.to_lowercase();
    let re = |p: &str| Regex::new(p).is_ok_and(|r| r.is_match(&id));
    let reasoning = match m.provider.as_str() {
        "grok" => {
            !id.contains("non-reasoning")
                && (id.contains("reasoning")
                    || re(r"^grok-4(\b|-)")
                    || id.starts_with("grok-code")
                    || id.starts_with("grok-3-mini"))
        }
        "deepseek" => re("reasoner|r1|thinking|flash|v4|preview"),
        "mistral" => re("magistral|reasoning"),
        _ => return base,
    };
    base.max(if reasoning { 600_000.0 } else { 180_000.0 })
}

/// One model's context.
struct Ctx<'a> {
    state: &'a AppState,
    row: &'a ModelConfigRow,
    client: &'a Provider,
    caps: Map<String, Value>,
    user: &'a str,
}

impl Ctx<'_> {
    /// `ctx.complete`: the row's model, `think: true`, the caller.
    async fn complete(&self, mut req: Request) -> Result<Completion, String> {
        req.model = self.row.model_id.clone();
        req.extra_body = extra_body(self.row, true);
        req.user_id = Some(self.user.to_owned());
        complete(
            self.state,
            self.client,
            self.row,
            &req,
            Some(self.user),
            None,
        )
        .await
    }
}

fn req(messages: Vec<Message>, max: u32) -> Request {
    Request {
        messages,
        temperature: Some(0.0),
        max_tokens: Some(max),
        ..Request::default()
    }
}

static FOUR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b4\b").unwrap_or_else(|_| unreachable!()));
static FRENCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(bonjour|salut|je|suis|bien|merci|comment|allez|vous|est|les|des|une|que|pas|oui|non|avec|pour|dans|mon|très|ça|tout|cette)(?-u:\b)")
        .unwrap_or_else(|_| unreachable!())
});
static CODE_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"```(?:json)?\s*([\s\S]*?)```").unwrap_or_else(|_| unreachable!())
});

/// `Number(x)` for a tool argument.
fn number(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js::string_to_number(s).unwrap_or(f64::NAN),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Null) => 0.0,
        _ => f64::NAN,
    }
}

/// A number as a JavaScript template prints it (`NaN` included).
fn js_num(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else {
        js::number_to_string(n)
    }
}

/// `validateToolCall`.
#[allow(clippy::float_cmp)]
fn validate_tool_call(calls: &[ToolCall]) -> Result<(), String> {
    let Some(tc) = calls.first() else {
        return Err("No tool calls returned".into());
    };
    if tc.name != "add_numbers" {
        return Err(format!(
            "Expected tool \"add_numbers\", got \"{}\"",
            tc.name
        ));
    }
    let args = args_of(tc);
    let (a, b) = (number(args.get("a")), number(args.get("b")));
    if a != 5.0 || b != 3.0 {
        return Err(format!(
            "Expected args {{a:5, b:3}}, got {{a:{}, b:{}}}",
            js_num(a),
            js_num(b)
        ));
    }
    Ok(())
}

/// `validateJSON`.
// ponytail: the failure text carries serde's parse message, not V8's.
fn validate_json(content: &str) -> Result<(), String> {
    match serde_json::from_str::<Value>(js::trim(content)) {
        Ok(_) => Ok(()),
        Err(e) => {
            if let Some(c) = CODE_BLOCK.captures(content)
                && serde_json::from_str::<Value>(js::trim(&c[1])).is_ok()
            {
                return Ok(());
            }
            Err(format!(
                "Invalid JSON: {e}. Content: \"{}\"",
                slice16(content, 200)
            ))
        }
    }
}

fn expect(pass: bool, what: &str, content: &str) -> Result<(), String> {
    if pass {
        Ok(())
    } else {
        Err(format!(
            "Expected {what}, got: \"{}\"",
            slice16(content, 200)
        ))
    }
}

/// One test's run.
async fn run_test(ctx: &Ctx<'_>, name: &str) -> Result<(), String> {
    match name {
        "basic-completion" => {
            let r = ctx.complete(req(vec![Message::user(BASIC)], 256)).await?;
            expect(FOUR.is_match(&r.content), "\"4\" in response", &r.content)
        }
        "streaming" => streaming(ctx).await,
        "multi-turn" => {
            let first = ctx
                .complete(req(vec![Message::user(MULTI_FIRST)], 512))
                .await?;
            let r = ctx
                .complete(req(
                    vec![
                        Message::user(MULTI_FIRST),
                        Message::assistant(first.content, vec![]),
                        Message::user(MULTI_SECOND),
                    ],
                    512,
                ))
                .await?;
            expect(
                r.content.to_lowercase().contains("testbot"),
                "\"TestBot\" in response",
                &r.content,
            )
        }
        "system-prompt" => {
            let r = ctx
                .complete(req(
                    vec![Message::system(FRENCH_SYSTEM), Message::user(FRENCH_USER)],
                    256,
                ))
                .await?;
            expect(FRENCH.is_match(&r.content), "French response", &r.content)
        }
        "tool-calling" => {
            let mut q = req(vec![Message::user(TOOL_PROMPT)], 256);
            q.tools = vec![add_numbers()];
            validate_tool_call(&ctx.complete(q).await?.tool_calls)
        }
        "tool-result-handling" => tool_result_handling(ctx).await,
        "structured-output" => {
            let anthropic = ctx.row.provider == "anthropic";
            let prompt = if anthropic {
                "Return an object with a colors array containing three color names."
            } else {
                STRUCTURED
            };
            let mut q = req(vec![Message::user(prompt)], 256);
            q.response_format = Some(if anthropic {
                json!({ "type": "json_schema", "json_schema": { "name": "result", "schema": {
                    "type": "object", "properties": { "colors": { "type": "array", "items": { "type": "string" } } },
                    "required": ["colors"], "additionalProperties": false } } })
            } else {
                json!({ "type": "json_object" })
            });
            validate_json(&ctx.complete(q).await?.content)
        }
        // ponytail: `completeVision` is the image-in-message call without a
        // temperature; Node's vision client builds the same request shape.
        "vision" => {
            let mut q = req(vec![with_png(VISION, TINY_RED_PNG)], 256);
            q.temperature = None;
            let r = ctx.complete(q).await?;
            if js::trim(&r.content).is_empty() {
                return Err("Vision response is empty".into());
            }
            Ok(())
        }
        "image-in-message" => {
            let r = ctx
                .complete(req(vec![with_png(VISION, TINY_RED_PNG)], 256))
                .await?;
            if js::trim(&r.content).is_empty() {
                return Err("No answer to a message with an image".into());
            }
            Ok(())
        }
        "image-after-tool-result" => image_after_tool_result(ctx).await,
        "embeddings" => embeddings(ctx).await,
        "error-handling" => {
            let q = Request {
                model: "nonexistent-model-xyz-12345".into(),
                messages: vec![Message::user("test")],
                max_tokens: Some(16),
                ..Request::default()
            };
            match ctx.client.complete(&q).await {
                Err(_) => Ok(()),
                Ok(_) => Err("Expected error for invalid model name, but request succeeded".into()),
            }
        }
        _ => Ok(()),
    }
}

/// `streaming`: several chunks, a finish reason, some text.
async fn streaming(ctx: &Ctx<'_>) -> Result<(), String> {
    let mut q = req(
        vec![Message::user("Count from 1 to 5, one number per line.")],
        512,
    );
    q.model = ctx.row.model_id.clone();
    q.extra_body = extra_body(ctx.row, true);
    q.user_id = Some(ctx.user.to_owned());
    let mut s = ctx.client.stream(&q).await.map_err(|e| e.message)?;
    let (mut n, mut finish, mut content) = (0, false, String::new());
    while let Some(c) = s.next().await {
        let c = c.map_err(|e| e.message)?;
        n += 1;
        finish |= c.finish_reason.is_some_and(|f| !f.is_empty());
        content.push_str(c.content.as_deref().unwrap_or_default());
    }
    if n < 2 {
        return Err(format!("Expected multiple chunks, got {n}"));
    }
    if !finish {
        return Err("No chunk with finishReason received".into());
    }
    if js::utf16_len(&content) < 3 {
        return Err(format!("Stream content too short: \"{content}\""));
    }
    Ok(())
}

/// A real tool round trip ends in an answer with "8".
async fn tool_result_handling(ctx: &Ctx<'_>) -> Result<(), String> {
    let ask = "What is 5 + 3? Use the add_numbers tool.";
    let mut q = req(vec![Message::user(ask)], 256);
    q.tools = vec![add_numbers()];
    let step1 = ctx.complete(q).await?;
    let Some(tc) = step1.tool_calls.first().cloned() else {
        return Err("Model did not produce a tool call in step 1".into());
    };
    let mut assistant = Message::assistant(step1.content.clone(), step1.tool_calls.clone());
    assistant.reasoning_content = step1.reasoning_content.clone().filter(|r| !r.is_empty());
    let mut tool = Message::tool_result(&tc, json!({ "result": 8 }).to_string());
    tool.name = None;
    let mut q = req(vec![Message::user(ask), assistant, tool], 512);
    q.tools = vec![add_numbers()];
    let r = ctx.complete(q).await?;
    if r.content.is_empty() {
        return Err("No text response after tool result".into());
    }
    if !r.content.contains('8') {
        return Err(format!(
            "Expected \"8\" in response after tool result, got: \"{}\"",
            slice16(&r.content, 200)
        ));
    }
    Ok(())
}

/// An image after a tool result is accepted.
async fn image_after_tool_result(ctx: &Ctx<'_>) -> Result<(), String> {
    if !js::truthy(&ctx.caps["tools"]) {
        return Ok(());
    }
    let call = ToolCall {
        id: "call_view_1".into(),
        name: "view_image".into(),
        arguments: json!({ "source": "test.png" }),
    };
    let mut tool = Message::tool_result(
        &call,
        json!({ "status": "Image loaded — you can see it now." }).to_string(),
    );
    tool.name = None;
    let mut q = req(
        vec![
            Message::user("Look at the image file test.png and tell me its main colour."),
            Message::assistant("", vec![call]),
            tool,
            with_png("[The image you asked to see, shown below.]", TINY_RED_PNG),
        ],
        256,
    );
    q.tools = vec![view_image()];
    let r = ctx.complete(q).await?;
    if js::trim(&r.content).is_empty() && r.tool_calls.is_empty() {
        return Err("No answer after an image following a tool result".into());
    }
    Ok(())
}

/// Two texts embed to numeric vectors.
async fn embeddings(ctx: &Ctx<'_>) -> Result<(), String> {
    let host = crate::install_host::InstallHost::load(ctx.state).await?;
    let texts = ["Hello world".to_owned(), "Test embedding".to_owned()];
    let v = octipus_models::embed::embed(
        &host,
        &texts,
        Some(&ctx.row.model_id),
        &EmbedContext {
            content: Content::unprotected(),
            ..EmbedContext::default()
        },
    )
    .await?;
    match v.first() {
        None => Err("No embeddings returned".into()),
        Some(f) if f.is_empty() => Err("Embedding vector has 0 dimensions".into()),
        Some(f) if f.iter().any(|x| x.is_nan()) => {
            Err("Embedding vector contains non-numeric values".into())
        }
        Some(_) => Ok(()),
    }
}

fn result(m: &ModelConfigRow, test: &str, status: &str) -> Map<String, Value> {
    let mut r = Map::new();
    r.insert("model".into(), json!(m.model_id));
    r.insert("provider".into(), json!(m.provider));
    r.insert("test".into(), json!(test));
    r.insert("status".into(), json!(status));
    r
}

/// Every selected test of `m` with the same status and `details`.
fn all(
    out: &mut Vec<Value>,
    m: &ModelConfigRow,
    tests: Option<&[String]>,
    status: &str,
    details: &str,
) {
    for (t, _) in TESTS {
        if tests.is_some_and(|s| !s.iter().any(|x| x == t)) {
            continue;
        }
        let mut r = result(m, t, status);
        r.insert("details".into(), json!(details));
        out.push(Value::Object(r));
    }
}

/// Whether this process has a provider of that name (the router's list).
fn known_provider(name: &str) -> bool {
    // vertex, custom-gemini and an endpoint-less ollama row are built by
    // `provider_for`'s probe fallback.
    matches!(
        name,
        "custom-openai" | "custom-anthropic" | "custom-gemini" | "litellm" | "vertex"
    ) || Provider::preset(name).is_some()
}

/// `runConformanceTests(client, models, providers, { tests, timeout, userId })`.
pub(super) async fn run(
    state: &Arc<AppState>,
    models: &[ModelConfigRow],
    tests: Option<&[String]>,
    timeout: Option<f64>,
    user: &str,
) -> Value {
    let base = timeout.unwrap_or(30_000.0);
    let start = Instant::now();
    let mut out: Vec<Value> = vec![];
    for m in models {
        if m.provider == "cli" {
            all(
                &mut out,
                m,
                tests,
                "skipped",
                &format!("Provider \"{}\" is in skip list", m.provider),
            );
            continue;
        }
        if !known_provider(&m.provider) {
            all(
                &mut out,
                m,
                tests,
                "skipped",
                &format!("No provider instance for \"{}\"", m.provider),
            );
            continue;
        }
        if m.provider == "openrouter" && !m.model_id.contains('/') {
            all(
                &mut out,
                m,
                tests,
                "failed",
                &format!(
                    "OpenRouter modelId must use \"provider/model\" format (e.g. \"openai/gpt-4o\"), but got \"{}\". Update the model's modelId in the registry.",
                    m.model_id
                ),
            );
            continue;
        }
        let caps = capabilities(m);
        // A provider that cannot be built (no key, no endpoint) fails each
        // test with that reason, as its calls do in Node.
        let client = provider(state, m).await;
        for (t, cap) in TESTS {
            if tests.is_some_and(|s| !s.iter().any(|x| x == t)) {
                continue;
            }
            if !js::truthy(&caps[cap]) {
                let mut r = result(m, t, "skipped");
                r.insert(
                    "details".into(),
                    json!(format!("Requires capability \"{cap}\" which is false")),
                );
                out.push(Value::Object(r));
                continue;
            }
            let limit = test_timeout(m, base, timeout.is_some());
            tracing::info!("  [{}] {t} ...", m.name);
            let began = Instant::now();
            let outcome = match &client {
                Err(e) => Err(e.clone()),
                Ok(c) => {
                    let ctx = Ctx {
                        state,
                        row: m,
                        client: c,
                        caps: caps.clone(),
                        user,
                    };
                    let wait = Duration::from_secs_f64((limit / 1000.0).max(0.0));
                    match tokio::time::timeout(wait, run_test(&ctx, t)).await {
                        Ok(r) => r,
                        Err(_) => Err(format!(
                            "Test timed out after {}ms",
                            js::number_to_string(limit)
                        )),
                    }
                }
            };
            let ms = elapsed_ms(began);
            let mut r = result(m, t, if outcome.is_ok() { "passed" } else { "failed" });
            r.insert("latencyMs".into(), json!(ms));
            if let Err(e) = outcome {
                tracing::info!("  [{}] {t} FAILED ({ms}ms): {e}", m.name);
                r.insert("error".into(), json!(e));
            } else {
                tracing::info!("  [{}] {t} PASSED ({ms}ms)", m.name);
            }
            out.push(Value::Object(r));
        }
    }
    let count = |s: &str| out.iter().filter(|r| r["status"] == s).count();
    let summary = json!({
        "total": out.len(), "passed": count("passed"), "failed": count("failed"),
        "skipped": count("skipped"), "durationMs": elapsed_ms(start),
    });
    json!({
        "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "results": out,
        "summary": summary,
    })
}

/// `saveConformanceRun`: the new row's id.
pub(super) async fn save(state: &AppState, user: &str, report: &Value) -> Result<String, String> {
    let results = report["results"].as_array().cloned().unwrap_or_default();
    let models = unique(
        results
            .iter()
            .map(|r| r["model"].as_str().unwrap_or_default().to_owned()),
    );
    let s = &report["summary"];
    let summary = json!({ "passed": s["passed"], "failed": s["failed"], "skipped": s["skipped"], "totalMs": s["durationMs"] });
    let id: String = sqlx::query_scalar(
        "INSERT INTO conformance_runs (user_id, models, results, summary)
         VALUES ($1::uuid, $2::jsonb, $3::jsonb, $4::jsonb) RETURNING id::text",
    )
    .bind(user)
    .bind(json!(models).to_string())
    .bind(Value::Array(results).to_string())
    .bind(summary.to_string())
    .fetch_one(state.db().map_err(|e| e.to_string())?)
    .await
    .map_err(|e| e.to_string())?;
    tracing::info!(run_id = %id, user_id = user, models = models.len(), "Conformance run saved");
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators_follow_the_fixtures() {
        let call = |a: Value, b: Value| ToolCall {
            id: "1".into(),
            name: "add_numbers".into(),
            arguments: json!({ "a": a, "b": b }),
        };
        assert!(validate_tool_call(&[call(json!(5), json!("3"))]).is_ok());
        assert_eq!(
            validate_tool_call(&[call(json!("x"), json!(3))]).unwrap_err(),
            "Expected args {a:5, b:3}, got {a:NaN, b:3}"
        );
        assert_eq!(
            validate_tool_call(&[]).unwrap_err(),
            "No tool calls returned"
        );
        assert!(validate_json("```json\n[\"a\"]\n```").is_ok());
        assert!(FRENCH.is_match("Bonjour, ça va"));
        assert!(!FRENCH.is_match("Hello there"));
        assert!(FOUR.is_match("4"));
        assert!(!FOUR.is_match("44"));
    }
}
