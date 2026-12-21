//! Reading an image with a model: `resolveMedia('see')` for a caller without
//! its own row (src/models/media-resolver.ts) and `completeVision`
//! (src/models/litellm-client.ts), one chat completion with the image as a
//! data URL on the row's provider, or through the `LiteLLM` proxy.
//!
//! What it asks of the rest of the install (the registry's topic and default
//! rows, protection routing, the vault, the environment, the proxy settings
//! and the usage log) is the [`VisionHost`]; none of those services is
//! native yet, so their owner implements it.

use std::future::Future;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::image_lane::{ModelRow, bound_to};
use crate::images::{ImageBackend, ImageWire};
use crate::usage::{self, Usage};

/// `NONE_REASON.see`.
pub const SEE_NONE: &str = "No model on this install can read images: the model doing the work cannot, no model is bound to the Vision lane, and the default model cannot either.";

/// The `LiteLLM` proxy client's settings (`config.litellm`).
#[derive(Debug, Clone)]
pub struct LiteLlmProxy {
    pub url: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
    pub max_retries: u32,
}

/// One `recordProviderUsage` call (`requestType: vision`).
#[derive(Debug, Clone, PartialEq)]
pub struct VisionUsage {
    /// `options.model` (the row's model id).
    pub model: String,
    pub model_config_name: String,
    pub provider: String,
    pub mime_type: String,
    /// The answering model (`response.model ?? options.model`).
    pub response_model: String,
    pub request_id: Option<String>,
    pub usage: Usage,
    pub failed: bool,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub workspace_id: Option<String>,
    pub funding: Option<String>,
}

/// The services vision calls read (see the module docs).
pub trait VisionHost: Send + Sync {
    /// `getModelForTopic(lane)`.
    fn topic_row(&self, lane: &str) -> impl Future<Output = Option<ModelRow>> + Send;
    /// `getDefaultModel()`.
    fn default_row(&self) -> impl Future<Output = Option<ModelRow>> + Send;
    /// `localRowInstead(row, sessionId, 'vision', candidates)`: `Ok(None)` keeps
    /// the row, `Err` is the `ProtectionRoutingError` message.
    fn local_row_instead(
        &self,
        row: &ModelRow,
        session_id: Option<&str>,
        user_id: Option<&str>,
    ) -> impl Future<Output = Result<Option<ModelRow>, String>> + Send;
    /// `assertMayLeave(row, sessionId, provider)`.
    fn assert_may_leave(
        &self,
        row: &ModelRow,
        session_id: Option<&str>,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// `getVault().getByName('system', name)`.
    fn secret(&self, name: &str) -> impl Future<Output = Option<String>> + Send;
    /// `process.env[name]`.
    fn env(&self, name: &str) -> Option<String>;
    /// `config.ollama.url`.
    fn ollama_url(&self) -> Option<String>;
    /// A provider's fixed OpenAI-compatible base URL.
    fn base_url(&self, provider: &str) -> Option<String> {
        default_base_url(provider, |n| self.env(n))
    }
    fn litellm(&self) -> LiteLlmProxy;
    /// `recordProviderUsage` (its failures are only logged in Node).
    fn record_usage(&self, record: VisionUsage) -> impl Future<Output = ()> + Send;
}

/// The direct providers vision speaks to: base URL, vault entry and env var.
const PROVIDERS: &[(&str, &str, &str)] = &[
    ("openai", "openai_api_key", "OPENAI_API_KEY"),
    ("anthropic", "anthropic_api_key", "ANTHROPIC_API_KEY"),
    ("gemini", "gemini_api_key", "GEMINI_API_KEY"),
    ("deepseek", "deepseek_api_key", "DEEPSEEK_API_KEY"),
    ("openrouter", "openrouter_api_key", "OPENROUTER_API_KEY"),
    ("mistral", "mistral_api_key", "MISTRAL_API_KEY"),
    ("zai", "zai_api_key", "ZAI_API_KEY"),
    ("moonshot", "moonshot_api_key", "MOONSHOT_API_KEY"),
];

/// `providerEndpoints[provider].baseURL` (Ollama's comes from its URL).
pub fn default_base_url(provider: &str, env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    Some(match provider {
        "openai" => "https://api.openai.com/v1".into(),
        "anthropic" => "https://api.anthropic.com/v1/".into(),
        "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai/".into(),
        "deepseek" => "https://api.deepseek.com/v1".into(),
        "openrouter" => "https://openrouter.ai/api/v1".into(),
        "mistral" => "https://api.mistral.ai/v1".into(),
        "voyage" => "https://api.voyageai.com/v1".into(),
        "zai" => set("ZAI_BASE_URL").unwrap_or_else(|| "https://api.z.ai/api/paas/v4".into()),
        "moonshot" => {
            set("MOONSHOT_BASE_URL").unwrap_or_else(|| "https://api.moonshot.ai/v1".into())
        }
        _ => return None,
    })
}

/// `resolveMedia('see', { sessionId, userId })` for a caller without its own
/// row: the Vision lane's row, else the default model if it reads images
/// (never a CLI row), within the protection level; `Err` is the reason none can.
///
/// # Errors
/// No row may read the image (the `none` resolution's reason).
pub async fn resolve_see<H: VisionHost>(
    host: &H,
    session_id: Option<&str>,
    user_id: Option<&str>,
) -> Result<ModelRow, String> {
    let row = match host
        .topic_row("vision")
        .await
        .filter(|r| bound_to(r, "vision"))
    {
        Some(row) => row,
        None => host
            .default_row()
            .await
            .filter(|r| r.supports_vision && r.provider != "cli")
            .ok_or_else(|| SEE_NONE.to_owned())?,
    };
    let local = host.local_row_instead(&row, session_id, user_id).await?;
    Ok(local.unwrap_or(row))
}

/// One `completeVision` call.
#[derive(Debug, Clone, Default)]
pub struct VisionRequest {
    pub prompt: String,
    pub image_base64: String,
    pub mime_type: Option<String>,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub workspace_id: Option<String>,
    pub funding: Option<String>,
}

/// What the provider answered, before usage is recorded.
struct Answer {
    content: String,
    provider: String,
    response_model: String,
    request_id: Option<String>,
    usage: Usage,
}

/// `completeVision` on `row`: the model's answer, `<think>` blocks removed.
///
/// # Errors
/// The message Node's call throws (protection, key, provider and transport errors).
pub async fn complete_vision<H: VisionHost>(
    host: &H,
    row: &ModelRow,
    req: &VisionRequest,
) -> Result<String, String> {
    let mime = req.mime_type.clone().unwrap_or_else(|| "image/png".into());
    let record = |a: &Answer, failed: bool| VisionUsage {
        model: row.model_id.clone(),
        model_config_name: row.name.clone(),
        provider: a.provider.clone(),
        mime_type: mime.clone(),
        response_model: a.response_model.clone(),
        request_id: a.request_id.clone(),
        usage: a.usage.clone(),
        failed,
        user_id: req.user_id.clone(),
        session_id: req.session_id.clone(),
        agent_id: req.agent_id.clone(),
        workspace_id: req.workspace_id.clone(),
        funding: req.funding.clone(),
    };
    match request(host, row, req, &mime).await {
        Ok(answer) => {
            host.record_usage(record(&answer, false)).await;
            Ok(answer.content)
        }
        Err((message, observed)) => {
            if let Some(answer) = observed {
                host.record_usage(record(&answer, true)).await;
            }
            Err(message)
        }
    }
}

/// `completeVisionRequest`; an error after the response carries what was observed.
async fn request<H: VisionHost>(
    host: &H,
    row: &ModelRow,
    req: &VisionRequest,
    mime: &str,
) -> Result<Answer, (String, Option<Box<Answer>>)> {
    let plain = |m: String| (m, None);
    host.assert_may_leave(row, req.session_id.as_deref())
        .await
        .map_err(plain)?;
    let backend = backend(host, row).await.map_err(plain)?;
    let body = json!({
        "model": row.model_id,
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": req.prompt },
            { "type": "image_url", "image_url": { "url": format!("data:{mime};base64,{}", req.image_base64) } },
        ] }],
        "max_tokens": 4096,
        "stream": false,
    })
    .to_string();
    let key = backend.install_key.clone().unwrap_or_default();
    let http = reqwest::Client::builder()
        .timeout(backend.timeout)
        .redirect(crate::client::same_origin_redirects())
        .build()
        .map_err(|e| plain(e.to_string()))?;
    let auth = format!("Bearer {key}");
    let url = format!(
        "{}/chat/completions",
        backend.base_url.trim_end_matches('/')
    );
    let response = backend
        .sdk_send(|| {
            http.post(&url)
                .header("authorization", &auth)
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(body.clone())
        })
        .await
        .map_err(plain)?;
    let mut answer = Answer {
        content: String::new(),
        provider: row.provider.clone(),
        response_model: response["model"]
            .as_str()
            .unwrap_or(&row.model_id)
            .to_owned(),
        request_id: response["id"].as_str().map(str::to_owned),
        usage: usage::normalize(response.get("usage").filter(|u| !u.is_null())),
    };
    let choices = response["choices"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let message = choices.first().map(|c| &c["message"]);
    let content = if row.provider == "litellm" {
        text(message.and_then(|m| m.get("content")))
    } else {
        if choices.is_empty() {
            let m = format!(
                "Provider returned empty response (no choices) for model {}",
                row.model_id
            );
            return Err((m, Some(Box::new(answer))));
        }
        text(message.and_then(|m| m.get("content")))
            .or_else(|| text(message.and_then(|m| m.get("reasoning"))))
    };
    answer.content = strip_think(content.unwrap_or_default());
    Ok(answer)
}

/// The client `completeVisionRequest` builds for the row's provider: its
/// base URL, key (row's vault entry, the provider's entry, its env var) and headers.
async fn backend<H: VisionHost>(host: &H, row: &ModelRow) -> Result<ImageBackend, String> {
    let provider = row.provider.as_str();
    let endpoint = row.endpoint.as_deref().filter(|e| !e.is_empty());
    let secret = async |name: Option<&str>| match name.filter(|n| !n.is_empty()) {
        Some(n) => host.secret(n).await.filter(|s| !s.is_empty()),
        None => None,
    };
    if provider == "litellm" {
        let proxy = host.litellm();
        let key = proxy
            .api_key
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| "sk-litellm".into());
        return Ok(sdk(&proxy.url, key, proxy.timeout, proxy.max_retries));
    }
    if provider == "ollama" {
        let key = secret(row.api_key_ref.as_deref())
            .await
            .unwrap_or_else(|| "ollama".into());
        let base = endpoint
            .map(str::to_owned)
            .or_else(|| host.ollama_url().filter(|u| !u.is_empty()))
            .unwrap_or_else(|| "http://localhost:11434".into());
        return Ok(sdk(&format!("{base}/v1"), key, Duration::from_mins(2), 2));
    }
    let Some(&(_, vault_name, env_var)) = PROVIDERS.iter().find(|p| p.0 == provider) else {
        return Err(format!("Unsupported provider for vision: {provider}"));
    };
    let key = match secret(row.api_key_ref.as_deref()).await {
        Some(k) => Some(k),
        None => secret(Some(vault_name)).await,
    }
    .or_else(|| host.env(env_var).filter(|k| !k.is_empty()))
    .ok_or_else(|| format!("No API key for {provider}"))?;
    let base = match endpoint {
        Some(e) => format!("{e}/v1"),
        None => host.base_url(provider).unwrap_or_default(),
    };
    let mut b = sdk(&base, key, Duration::from_mins(2), 2);
    if provider == "openrouter" {
        b.headers = vec![
            ("HTTP-Referer".into(), "https://octipus.cc".into()),
            ("X-Title".into(), "Octipus".into()),
        ];
    }
    Ok(b)
}

fn sdk(base_url: &str, key: String, timeout: Duration, max_retries: u32) -> ImageBackend {
    ImageBackend {
        wire: ImageWire::OpenAiImages,
        base_url: base_url.to_owned(),
        install_key: Some(key),
        missing_key: None,
        ignore_row_key: false,
        timeout,
        max_retries,
        headers: Vec::new(),
    }
}

/// A non-empty string value (JavaScript `||` over a message field).
fn text(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// `<think>…</think>` blocks removed (then trimmed), when there are any.
fn strip_think(content: &str) -> String {
    if !content.contains("<think>") {
        return content.to_owned();
    }
    let re = regex::Regex::new(r"(?s)<think>.*?</think>").ok();
    re.map_or_else(
        || content.to_owned(),
        |re| re.replace_all(content, "").trim().to_owned(),
    )
}

/// Node's `CompletionResult['usage']` as JSON (key order as `normalizeUsage`).
#[must_use]
pub fn usage_json(u: &Usage) -> Value {
    let mut m = Map::new();
    m.insert("inputTokens".into(), u.input_tokens.into());
    m.insert("outputTokens".into(), u.output_tokens.into());
    m.insert("totalTokens".into(), u.total_tokens.into());
    m.insert("available".into(), u.available.into());
    if let Some(r) = u.cache_read_tokens {
        m.insert("cacheReadTokens".into(), r.into());
    }
    m.insert("cacheCreationTokens".into(), u.cache_creation_tokens.into());
    m.insert("reasoningTokens".into(), u.reasoning_tokens.into());
    if let Some(c) = u.reported_cost {
        m.insert("reportedCost".into(), c.into());
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn think_blocks_go_and_the_rest_is_trimmed() {
        assert_eq!(
            strip_think("<think>a\nb</think> red <think>x</think>"),
            "red"
        );
        assert_eq!(strip_think("  plain  "), "  plain  ");
    }

    #[test]
    fn base_urls_follow_node_and_env_overrides() {
        let none = |_: &str| None;
        assert_eq!(
            default_base_url("mistral", none).as_deref(),
            Some("https://api.mistral.ai/v1")
        );
        assert_eq!(default_base_url("groq", none), None);
        let zai = |n: &str| (n == "ZAI_BASE_URL").then(|| "http://z".to_owned());
        assert_eq!(default_base_url("zai", zai).as_deref(), Some("http://z"));
    }
}
