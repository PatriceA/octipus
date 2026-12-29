//! Embeddings: `LiteLLMClient.embed` (src/models/litellm-client.ts) and the
//! `embed` of the direct providers it routes to (`openai`, `gemini`,
//! `mistral`, `zai`, `ollama`, `voyage`, local engine), or the `LiteLLM` proxy.
//!
//! The model is the caller's, else the row bound to the `embedding` topic;
//! its provider is the row's (`ProviderRouter.resolveProvider`). No fallback:
//! a provider without embeddings, or a failed call, is an error with its real
//! cause. The call's `cost_log` row is `recordProviderUsage` with request
//! type `embedding` (install funding unless a personal row pays).
//!
//! What it asks of the rest of the install (the registry's rows, protection
//! routing, the vault, the environment, the proxy settings and the usage
//! log) is the [`EmbedHost`], as for [`crate::vision`].
//!
//! Deviations (recorded in the item handoff): a model with no row, or a row
//! whose provider the router does not register, is resolved in Node by the
//! name heuristic of `ProviderRouter.getProvider`; that heuristic is not
//! ported, so it is refused here.

use std::future::Future;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::content::Content;
use crate::cost::{Funding, UsageOptions};
use crate::image_lane::ModelRow;
use crate::images::{ImageBackend, ImageWire};
use crate::usage::{self, Usage};
use crate::vision::{LiteLlmProxy, default_base_url};

/// The error when neither the caller nor the `embedding` topic names a model.
pub const NO_EMBEDDING_MODEL: &str =
    "No embedding model configured. Bind a model to the 'embedding' topic in the Models page.";

/// The error when the row a caller named has a provider the router lacks.
pub const PROVIDER_UNAVAILABLE: &str = "Configured embedding provider is unavailable";

/// `SYSTEM_USAGE_USER`: the `cost_log.user_id` of an unattributed call.
pub const SYSTEM_USAGE_USER: &str = "00000000-0000-0000-0000-000000000000";

/// The providers `ProviderRouter` registers, `litellm` aside (registered
/// last, only when its proxy is configured).
const ROUTER: &[&str] = &[
    "cli",
    "ollama",
    "openai",
    "anthropic",
    "gemini",
    "grok",
    "vertex",
    "deepseek",
    "mistral",
    "zai",
    "moonshot",
    "meta",
    "openrouter",
    "voyage",
    "local-audio",
    "local-engine",
    "typesafe",
    "custom-openai",
    "custom-anthropic",
    "custom-gemini",
];

/// Router providers that implement `embed`.
const EMBED_CAPABLE: &[&str] = &[
    "ollama",
    "openai",
    "gemini",
    "mistral",
    "zai",
    "voyage",
    "local-engine",
];

/// Who the call is billed to (Node's `ProviderUsageContext`, plus the
/// ambient sponsor of a sponsored turn).
#[derive(Debug, Clone, Default)]
pub struct EmbedContext {
    /// What the texts are: their level decides which rows may see them.
    pub content: Content,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub workspace_id: Option<String>,
    /// The exact row to use (`model_config.name`).
    pub model_config_name: Option<String>,
    pub accounting_metadata: Option<Map<String, Value>>,
    pub funding: Option<Funding>,
    /// `currentSponsor()?.userId`.
    pub sponsor_user_id: Option<String>,
}

/// One `recordProviderUsage` call: the arguments of `logUsageWithCost`.
#[derive(Debug, Clone)]
pub struct EmbedUsage {
    pub user_id: String,
    /// `modelConfigName ?? model`.
    pub model_name: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Only rows of this provider price the call.
    pub provider: String,
    /// No row name: price by install model id.
    pub lookup_by_model_id: bool,
    pub options: UsageOptions,
}

/// The services an embedding call reads (see the module docs).
pub trait EmbedHost: Send + Sync {
    /// `getModelForTopic(topic)`.
    fn topic_row(&self, topic: &str) -> impl Future<Output = Option<ModelRow>> + Send;
    /// `getModel(name)`.
    fn row(&self, name: &str) -> impl Future<Output = Option<ModelRow>> + Send;
    /// `getModelByModelId(modelId)` (install rows first); a failed lookup is
    /// `None`, as Node's `.catch(() => null)`.
    fn row_by_model_id(&self, model_id: &str) -> impl Future<Output = Option<ModelRow>> + Send;
    /// `assertMayLeave(row, content, via)`: `Err` is the refusal message.
    fn assert_may_leave(
        &self,
        row: &ModelRow,
        content: &Content,
        via: &str,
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
    /// `config.ollama.requestTimeout`.
    fn ollama_timeout(&self) -> Duration {
        Duration::from_mins(5)
    }
    /// `config.litellm`; `None` when no proxy URL is configured (the router
    /// then has no `litellm` provider).
    fn litellm(&self) -> Option<LiteLlmProxy>;
    /// The install's local embedding supervisor, when hosted in this process.
    ///
    /// # Errors
    /// The host has no supervisor or cannot resolve its data directory.
    fn local_engine(&self) -> Result<std::sync::Arc<crate::local_engine::LocalEngine>, String> {
        Err("No local embedding supervisor is configured".into())
    }
    /// `recordProviderUsage` (its failures are only logged in Node).
    fn record_usage(&self, usage: EmbedUsage) -> impl Future<Output = ()> + Send;
}

/// `embed(texts, model, context)`: one vector per text.
///
/// # Errors
/// The message Node's call throws: no model, provider unavailable or without
/// embeddings, protection refusal, missing key, provider and transport errors.
pub async fn embed<H: EmbedHost>(
    host: &H,
    texts: &[String],
    model: Option<&str>,
    ctx: &EmbedContext,
) -> Result<Vec<Vec<f64>>, String> {
    let model = match model.filter(|m| !m.is_empty()) {
        Some(m) => m.to_owned(),
        None => host
            .topic_row("embedding")
            .await
            .map(|r| r.model_id)
            .filter(|m| !m.is_empty())
            .ok_or_else(|| NO_EMBEDDING_MODEL.to_owned())?,
    };
    let litellm = host.litellm();
    let registered = |p: &str| ROUTER.contains(&p) || (p == "litellm" && litellm.is_some());

    let selected = match ctx.model_config_name.as_deref() {
        Some(name) => host.row(name).await,
        None => None,
    };
    let row = match selected {
        Some(row) => {
            if !registered(&row.provider) {
                return Err(PROVIDER_UNAVAILABLE.into());
            }
            row
        }
        None => match host.row_by_model_id(&model).await {
            Some(row) if registered(&row.provider) => row,
            // ponytail: Node's name heuristic (`getProvider`) is not ported;
            // port it when embedding models without a usable row are needed.
            _ => {
                return Err(format!(
                    "No registered provider for embedding model '{model}': \
                     its row is missing or names a provider this install does not run"
                ));
            }
        },
    };
    let provider = row.provider.clone();
    host.assert_may_leave(&row, &ctx.content, &provider).await?;

    if provider == "litellm" {
        // `registered` checked the proxy exists.
        let proxy = litellm.ok_or_else(|| PROVIDER_UNAVAILABLE.to_owned())?;
        let key = proxy
            .api_key
            .clone()
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| "sk-litellm".into());
        let backend = sdk(&proxy.url, key, proxy.timeout, proxy.max_retries);
        let response = request(&backend, texts, &model).await?;
        record(host, ctx, &row, &model, &provider, &response).await;
        return vectors_by_index(&response["data"], texts.len(), &model);
    }
    if provider == "local-engine" {
        return embed_local(host, &row, texts, &model, ctx).await;
    }
    if provider == "voyage" {
        let key = embedding_key(host, "VOYAGE_API_KEY", "voyage_api_key").await
            .ok_or("Voyage API key not configured. Set VOYAGE_API_KEY env var or add voyage_api_key in Secrets.")?;
        let base = host
            .base_url(&provider)
            .ok_or("Voyage base URL not configured")?;
        let backend = sdk(&base, key, Duration::from_secs(30), 2);
        let response = request_body(
            &backend,
            json!({"model":model,"input":texts,"input_type":"document"}),
        )
        .await?;
        let data = response
            .get("data")
            .filter(|data| data.is_array())
            .ok_or("Voyage returned no embeddings data")?;
        let tokens = response["usage"]["total_tokens"]
            .as_u64()
            .unwrap_or_default();
        let usage =
            json!({"usage":{"prompt_tokens":tokens,"completion_tokens":0,"total_tokens":tokens}});
        record(host, ctx, &row, &model, &provider, &usage).await;
        return in_list_order(data);
    }
    if !EMBED_CAPABLE.contains(&provider.as_str()) {
        return Err(format!(
            "Provider '{provider}' bound to model '{model}' does not implement embeddings. \
             Re-register the model under a provider with embed support (ollama, openai, voyage) or change the model."
        ));
    }
    let backend = direct(host, &row).await?;
    let response = request(&backend, texts, &model).await?;
    record(host, ctx, &row, &model, &provider, &response).await;
    in_list_order(&response["data"])
}

/// The client a direct provider's `embed` builds.
async fn direct<H: EmbedHost>(host: &H, row: &ModelRow) -> Result<ImageBackend, String> {
    let provider = row.provider.as_str();
    if provider == "ollama" {
        let base = row
            .endpoint
            .clone()
            .filter(|e| !e.is_empty())
            .or_else(|| host.ollama_url().filter(|u| !u.is_empty()))
            .ok_or_else(|| "Ollama URL not configured".to_owned())?;
        return Ok(sdk(
            &format!("{base}/v1"),
            "ollama".into(),
            host.ollama_timeout(),
            2,
        ));
    }
    let (vault, env, label) = match provider {
        "openai" => ("openai_api_key", "OPENAI_API_KEY", "OpenAI"),
        "gemini" => ("gemini_api_key", "GEMINI_API_KEY", "Gemini"),
        "mistral" => ("mistral_api_key", "MISTRAL_API_KEY", "Mistral"),
        "zai" => ("zai_api_key", "ZAI_API_KEY", "z.ai"),
        // Voyage has a different request protocol.
        other => {
            return Err(format!(
                "Embeddings through provider '{other}' are not ported to the Rust backend yet"
            ));
        }
    };
    // `getApiKey`: the env var first, then the vault (the row's key is not used).
    let key = embedding_key(host, env, vault).await.ok_or_else(|| {
        format!("{label} API key not available. Set {env} or store it in the vault.")
    })?;
    let base = host.base_url(provider).unwrap_or_default();
    Ok(sdk(&base, key, Duration::from_mins(2), 2))
}

async fn embedding_key<H: EmbedHost>(host: &H, env: &str, vault: &str) -> Option<String> {
    match host.env(env).filter(|value| !value.is_empty()) {
        Some(key) => Some(key),
        None => host.secret(vault).await.filter(|value| !value.is_empty()),
    }
}

async fn embed_local<H: EmbedHost>(
    host: &H,
    row: &ModelRow,
    texts: &[String],
    model: &str,
    ctx: &EmbedContext,
) -> Result<Vec<Vec<f64>>, String> {
    let response = local_request(&host.local_engine()?, texts, model).await?;
    let mut data = response["data"].as_array().cloned().unwrap_or_default();
    data.sort_by_key(|row| row["index"].as_i64().unwrap_or_default());
    if data.len() != texts.len() {
        return Err(format!(
            "The local embedding engine returned {} vectors for {} texts.",
            data.len(),
            texts.len()
        ));
    }
    let tokens = response["usage"]["prompt_tokens"]
        .as_u64()
        .or_else(|| response["usage"]["total_tokens"].as_u64())
        .unwrap_or_default();
    let usage = json!({"usage":{"prompt_tokens":tokens,"completion_tokens":0,"total_tokens":tokens,"cost":0}});
    record(host, ctx, row, model, "local-engine", &usage).await;
    in_list_order(&Value::Array(data))
}

async fn local_request(
    engine: &std::sync::Arc<crate::local_engine::LocalEngine>,
    texts: &[String],
    model: &str,
) -> Result<Value, String> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_mins(2))
        .build()
        .map_err(|error| error.to_string())?;
    engine
        .use_engine(model, |running| async move {
            let response = http
                .post(format!("http://127.0.0.1:{}/v1/embeddings", running.port))
                .bearer_auth(running.api_key)
                .json(&json!({"input":texts,"model":model}))
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.map_err(|error| error.to_string())?;
                let detail =
                    String::from_utf16_lossy(&body.encode_utf16().take(300).collect::<Vec<_>>());
                return Err(format!(
                    "The local embedding engine answered HTTP {}: {detail}",
                    status.as_u16()
                ));
            }
            response.json().await.map_err(|error| error.to_string())
        })
        .await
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

/// `client.embeddings.create({ model, input, encoding_format: 'float' })`.
async fn request(backend: &ImageBackend, texts: &[String], model: &str) -> Result<Value, String> {
    request_body(
        backend,
        json!({ "model": model, "input": texts, "encoding_format": "float" }),
    )
    .await
}

async fn request_body(backend: &ImageBackend, payload: Value) -> Result<Value, String> {
    let http = reqwest::Client::builder()
        .timeout(backend.timeout)
        .redirect(crate::client::same_origin_redirects())
        .build()
        .map_err(|e| e.to_string())?;
    let body = payload.to_string();
    let auth = format!(
        "Bearer {}",
        backend.install_key.as_deref().unwrap_or_default()
    );
    let url = format!("{}/embeddings", backend.base_url.trim_end_matches('/'));
    backend
        .sdk_send(|| {
            http.post(&url)
                .header("authorization", &auth)
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(body.clone())
        })
        .await
}

/// `recordProviderUsage({ model, messages: [], requestType: 'embedding' }, provider, { model, usage })`
/// inside the call's usage context.
async fn record<H: EmbedHost>(
    host: &H,
    ctx: &EmbedContext,
    row: &ModelRow,
    model: &str,
    provider: &str,
    response: &Value,
) {
    let usage = usage::normalize(response.get("usage").filter(|u| !u.is_null()));
    let funding = funding(host, ctx, row).await;
    host.record_usage(usage_call(ctx, model, provider, &usage, funding))
        .await;
}

/// `fundingOf` for an install request type: `install`, unless the named row
/// is a personal one (its owner's own key, or a sponsor's).
async fn funding<H: EmbedHost>(host: &H, ctx: &EmbedContext, selected: &ModelRow) -> Funding {
    let Some(name) = ctx.model_config_name.as_deref() else {
        return Funding::Install;
    };
    let owner = if selected.name == name {
        selected.owner_user_id.clone()
    } else {
        host.row(name).await.and_then(|r| r.owner_user_id)
    };
    match owner {
        Some(owner) if ctx.sponsor_user_id.as_deref() == Some(owner.as_str()) => Funding::Sponsor,
        Some(owner) if ctx.user_id.as_deref() == Some(owner.as_str()) => Funding::Own,
        Some(_) => Funding::Sponsor,
        None => Funding::Install,
    }
}

/// The `logUsageWithCost` arguments `recordProviderUsage` passes.
fn usage_call(
    ctx: &EmbedContext,
    model: &str,
    provider: &str,
    usage: &Usage,
    funding: Funding,
) -> EmbedUsage {
    let attributed = ctx
        .user_id
        .as_deref()
        .filter(|u| crate::registry::is_uuid(u));
    let mut metadata = ctx.accounting_metadata.clone().unwrap_or_default();
    metadata.insert("provider".into(), provider.into());
    metadata.insert("actualModel".into(), model.into());
    // `requestId: undefined` is dropped by JSON.
    metadata.remove("requestId");
    metadata.insert("reasoningTokens".into(), usage.reasoning_tokens.into());
    metadata.insert("incomplete".into(), false.into());
    metadata.insert("unattributed".into(), attributed.is_none().into());
    EmbedUsage {
        user_id: attributed.unwrap_or(SYSTEM_USAGE_USER).to_owned(),
        model_name: ctx
            .model_config_name
            .clone()
            .unwrap_or_else(|| model.to_owned()),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        provider: provider.to_owned(),
        lookup_by_model_id: ctx.model_config_name.is_none(),
        options: UsageOptions {
            session_id: ctx.session_id.clone(),
            agent_id: ctx.agent_id.clone(),
            request_type: Some("embedding".into()),
            metadata: Some(metadata),
            cached_input_tokens: usage.cache_read_tokens,
            cache_creation_tokens: Some(usage.cache_creation_tokens),
            reported_cost: usage.reported_cost.map(crate::js::number),
            usage_available: Some(usage.available),
            workspace_id: ctx.workspace_id.clone(),
            funding: Some(funding),
        },
    }
}

/// A direct provider's `response.data.map((d) => d.embedding)`.
fn in_list_order(data: &Value) -> Result<Vec<Vec<f64>>, String> {
    let Some(items) = data.as_array() else {
        return Err("Cannot read properties of undefined (reading 'map')".into());
    };
    items.iter().map(|d| vector(&d["embedding"])).collect()
}

fn vector(v: &Value) -> Result<Vec<f64>, String> {
    v.as_array()
        .and_then(|a| a.iter().map(Value::as_f64).collect())
        .ok_or_else(|| "Embedding response holds a vector that is not a list of numbers".into())
}

/// `vectorsByIndex`: one vector per input at the position its `index`
/// names; a wrong count or indices that are not exactly `0..n-1` are refused,
/// no index at all is list order.
fn vectors_by_index(data: &Value, inputs: usize, model: &str) -> Result<Vec<Vec<f64>>, String> {
    let invalid = |what: String| format!("Embedding response from {model} {what}");
    let items = data.as_array().map_or(&[][..], Vec::as_slice);
    if items.len() != inputs {
        return Err(invalid(format!(
            "has {} vectors for {inputs} inputs",
            items.len()
        )));
    }
    if items.iter().all(|d| d.get("index").is_none()) {
        return in_list_order(data);
    }
    let mut out: Vec<Option<Vec<f64>>> = vec![None; inputs];
    for d in items {
        let index = d.get("index");
        // JSON has one number type in Node: 1.0 and -0.0 are integer
        // indices too. Bounds are checked before converting to usize.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let slot = index
            .and_then(Value::as_f64)
            .filter(|i| i.is_finite() && i.fract() == 0.0 && *i >= 0.0 && *i < inputs as f64)
            .map(|i| i as usize)
            .filter(|i| *i < inputs && out[*i].is_none());
        let Some(i) = slot else {
            // `String(i)`.
            let shown = match index {
                None => "undefined".to_owned(),
                Some(Value::String(s)) => s.clone(),
                Some(v) => crate::js::stringify(v),
            };
            return Err(invalid(format!(
                "has a missing, repeated or out-of-range index ({shown})"
            )));
        };
        out[i] = Some(vector(&d["embedding"])?);
    }
    Ok(out.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_indices_accept_json_decimal_and_negative_zero() {
        let data: Value = serde_json::from_str(
            r#"[{"index":1.0,"embedding":[2]},{"index":-0.0,"embedding":[1]}]"#,
        )
        .unwrap();
        assert_eq!(
            vectors_by_index(&data, 2, "m"),
            Ok(vec![vec![1.0], vec![2.0]])
        );
    }

    #[test]
    fn empty_inputs_and_invalid_indices_have_exact_boundaries() {
        assert_eq!(vectors_by_index(&json!([]), 0, "m"), Ok(vec![]));
        for (index, shown) in [
            (json!(-1), "-1"),
            (json!(1), "1"),
            (json!(0.5), "0.5"),
            (json!("0"), "0"),
            (Value::Null, "null"),
            (json!(true), "true"),
            (json!(9_007_199_254_740_991_u64), "9007199254740991"),
        ] {
            assert_eq!(
                vectors_by_index(&json!([{ "index": index, "embedding": [1] }]), 1, "m"),
                Err(format!(
                    "Embedding response from m has a missing, repeated or out-of-range index ({shown})"
                )),
            );
        }
    }

    #[test]
    fn direct_replies_keep_list_order_and_reject_non_numeric_vectors() {
        assert_eq!(
            in_list_order(&json!([
                { "index": 1, "embedding": [2, -3.5] },
                { "index": 0, "embedding": [] },
            ])),
            Ok(vec![vec![2.0, -3.5], vec![]]),
        );
        for data in [
            json!([{}]),
            json!([{ "embedding": null }]),
            json!([{ "embedding": ["1"] }]),
        ] {
            assert_eq!(
                in_list_order(&data),
                Err("Embedding response holds a vector that is not a list of numbers".into())
            );
        }
        assert_eq!(
            in_list_order(&Value::Null),
            Err("Cannot read properties of undefined (reading 'map')".into())
        );
    }

    #[test]
    fn vectors_land_at_their_index_and_bad_replies_are_refused() {
        let data = json!([
            { "index": 1, "embedding": [2.0] },
            { "index": 0, "embedding": [1.0] },
        ]);
        assert_eq!(
            vectors_by_index(&data, 2, "m"),
            Ok(vec![vec![1.0], vec![2.0]])
        );
        assert_eq!(
            vectors_by_index(&data, 3, "m"),
            Err("Embedding response from m has 2 vectors for 3 inputs".into())
        );
        let repeated =
            json!([{ "index": 0, "embedding": [1.0] }, { "index": 0, "embedding": [2.0] }]);
        assert_eq!(
            vectors_by_index(&repeated, 2, "m"),
            Err(
                "Embedding response from m has a missing, repeated or out-of-range index (0)"
                    .into()
            )
        );
        let missing = json!([{ "index": 0, "embedding": [1.0] }, { "embedding": [2.0] }]);
        assert_eq!(
            vectors_by_index(&missing, 2, "m"),
            Err(
                "Embedding response from m has a missing, repeated or out-of-range index (undefined)"
                    .into()
            )
        );
        let unindexed = json!([{ "embedding": [1.0] }, { "embedding": [2.0] }]);
        assert_eq!(
            vectors_by_index(&unindexed, 2, "m"),
            Ok(vec![vec![1.0], vec![2.0]])
        );
    }
}
