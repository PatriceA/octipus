//! The live provider listings of the `models` tag
//! (src/services/provider-service.ts): Ollama tags, `DeepSeek`'s model list,
//! `LiteLLM`'s model info, the `OpenRouter` search and custom-endpoint
//! discovery. Admin only, as in Node.

use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use octipus_models::js;
use octipus_models::ssrf::{Request, fetch_guarded, system_resolve};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::{denied, query_value};
use crate::AppState;
use crate::pipeline::{Failure, Principal, Reply};
use crate::routes::notes::body_object;

/// Bun's `fetch` failure texts.
const CONNECT: &str = "Unable to connect. Is the computer able to access the url?";
const TIMED_OUT: &str = "The operation timed out.";

pub(super) fn fetch_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        TIMED_OUT.into()
    } else if e.is_connect() {
        CONNECT.into()
    } else {
        e.to_string()
    }
}

fn http() -> Result<reqwest::Client, Failure> {
    reqwest::Client::builder()
        .build()
        .map_err(|e| Failure::internal(e.to_string()))
}

/// The install's settings and system secrets these listings read.
pub(super) struct Install<'a> {
    pub(super) state: &'a AppState,
}

impl Install<'_> {
    pub(super) async fn setting(&self, key: &str) -> Result<Option<String>, Failure> {
        let c = crate::routes::settings::ctx(self.state).await?;
        Ok(c.get(key)
            .await?
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_owned))
    }

    /// `vault.getByName(owner, name)`; a failed read is no secret.
    pub(super) async fn secret(&self, owner: &str, name: &str) -> Option<String> {
        let native = self.state.native.as_ref()?;
        let keys = native.vault_keys().await.ok()?;
        crate::routes::vault::get_by_name(&native.db, &keys, owner, name)
            .await
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
    }

    fn env(var: &str) -> Option<String> {
        std::env::var(var).ok().filter(|v| !v.is_empty())
    }

    /// `litellmTarget(config)`.
    pub(super) async fn litellm(&self) -> Result<(String, String), Failure> {
        let base = self
            .setting("litellm.proxyUrl")
            .await?
            .unwrap_or_else(|| "http://localhost:4000".into());
        let key = match Self::env("LITELLM_API_KEY") {
            Some(k) => Some(k),
            None => self.secret("system", "litellm_api_key").await,
        }
        .or_else(|| Self::env("LITELLM_MASTER_KEY"))
        .unwrap_or_default();
        Ok((base, key))
    }
}

/// `GET /api/models/providers/ollama/models` (`listOllamaModels`).
pub(crate) async fn ollama(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let Some(url) = (Install { state: &state }).setting("ollama.url").await? else {
        return Ok(Reply::ok(json!({ "error": "Ollama URL not configured" })));
    };
    let res = http()?
        .get(format!("{url}/api/tags"))
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let res = match res {
        Ok(r) => r,
        Err(e) => {
            return Ok(Reply::ok(
                json!({ "error": format!("Cannot reach Ollama: {}", fetch_error(&e)) }),
            ));
        }
    };
    if !res.status().is_success() {
        return Ok(Reply::ok(
            json!({ "error": format!("Ollama unreachable ({})", res.status().as_u16()) }),
        ));
    }
    let data: Value = match res.json().await {
        Ok(d) => d,
        Err(e) => {
            return Ok(Reply::ok(
                json!({ "error": format!("Cannot reach Ollama: {e}") }),
            ));
        }
    };
    let models: Vec<Value> = data["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|m| {
                    // `undefined` members drop out of the JSON.
                    let mut o = Map::new();
                    for (from, to) in [
                        ("name", "name"),
                        ("size", "size"),
                        ("modified_at", "modifiedAt"),
                    ] {
                        if let Some(v) = m.get(from) {
                            o.insert(to.into(), v.clone());
                        }
                    }
                    Value::Object(o)
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Reply::ok(json!({ "models": models })))
}

fn re(pattern: &str) -> Regex {
    // Startup: constant patterns.
    #[allow(clippy::expect_used)]
    Regex::new(pattern).expect("constant regex")
}

static EMBEDDING: LazyLock<Regex> = LazyLock::new(|| re("embedding"));
static NON_REASONING: LazyLock<Regex> = LazyLock::new(|| re("non-reasoning"));
static REASONING: LazyLock<Regex> =
    LazyLock::new(|| re(r"\bo\d+(-mini|-pro)?\b|\breason|\bthinking\b"));
static CHEAP: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(-mini|-haiku|-lite|-nano|-small|-tiny|-fast|-flash-lite|\b8b\b|haiku\b)")
});
static FLAGSHIP: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(\bopus|frontier|ultra|\bpro\b|\bgpt-5\b|gpt-5\.|gpt-5-|gpt-4\.5|claude-opus|gemini-\d+(\.\d+)?-pro|\bgrok-\d)",
    )
});
static BALANCED: LazyLock<Regex> =
    LazyLock::new(|| re(r"(sonnet|gpt-4o|gemini-\d+(\.\d+)?-flash|\bmedium\b)"));

/// `inferTier(id)` (src/models/providers/discovery/curation.ts).
pub(crate) fn infer_tier(id: &str, label: Option<&str>) -> &'static str {
    let s = format!("{id} {}", label.unwrap_or_default()).to_lowercase();
    let s = s.trim();
    if EMBEDDING.is_match(s) {
        "embedding"
    } else if NON_REASONING.is_match(s) {
        "cheap"
    } else if REASONING.is_match(s) {
        "reasoning"
    } else if CHEAP.is_match(s) {
        "cheap"
    } else if FLAGSHIP.is_match(s) {
        "flagship"
    } else if BALANCED.is_match(s) {
        "balanced"
    } else {
        "other"
    }
}

/// The `OpenAI` SDK's `models.list()` ids, or its error text.
async fn openai_list(base: &str, key: &str) -> Result<Vec<String>, String> {
    let res = reqwest::Client::new()
        .get(format!("{base}/models"))
        .bearer_auth(key)
        .timeout(Duration::from_mins(10))
        .send()
        .await;
    match res {
        Err(e) if e.is_connect() => Err("Connection error.".into()),
        Err(e) if e.is_timeout() => Err("Request timed out.".into()),
        Err(e) => Err(e.to_string()),
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.map_err(|e| e.to_string())?;
            Ok(body["data"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m["id"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default())
        }
        Ok(r) => {
            let status = r.status().as_u16();
            let body: Value = r.json().await.unwrap_or(Value::Null);
            let msg = body["error"]["message"]
                .as_str()
                .map_or_else(|| "status code (no body)".to_owned(), str::to_owned);
            Err(format!("{status} {msg}"))
        }
    }
}

/// `GET /api/models/providers/deepseek/models` (`listDeepSeekModels`).
pub(crate) async fn deepseek(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let install = Install { state: &state };
    let key = match Install::env("DEEPSEEK_API_KEY") {
        Some(k) => Some(k),
        None => install.secret("system", "deepseek_api_key").await,
    };
    let (ids, error) = match key {
        None => (vec![], Some("DeepSeek API key not configured".to_owned())),
        Some(k) => match openai_list("https://api.deepseek.com/v1", &k).await {
            Ok(ids) => (ids, None),
            Err(e) => (vec![], Some(e)),
        },
    };
    let models: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "id": id, "label": id, "tier": infer_tier(id, None), "live": true }))
        .collect();
    let mut out = json!({ "models": models, "live": !ids.is_empty() });
    if let Some(e) = error {
        out["error"] = e.into();
    }
    Ok(Reply::ok(out))
}

/// `GET /api/models/providers/litellm/models` (`listLiteLLMModels`).
pub(crate) async fn litellm(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let (base, key) = (Install { state: &state }).litellm().await?;
    let mut req = http()?
        .get(format!("{base}/model/info"))
        .timeout(Duration::from_secs(5));
    if !key.is_empty() {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    let res = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(err = %e, litellm_base = %base, "Cannot reach LiteLLM for model list");
            return Ok(Reply::ok(
                json!({ "error": format!("Cannot reach LiteLLM: {}", fetch_error(&e)) }),
            ));
        }
    };
    if !res.status().is_success() {
        let status = res.status().as_u16();
        tracing::error!(status, litellm_base = %base, has_key = !key.is_empty(), "LiteLLM model list rejected");
        return Ok(Reply::ok(
            json!({ "error": format!("LiteLLM unreachable ({status})") }),
        ));
    }
    let data: Value = match res.json().await {
        Ok(d) => d,
        Err(e) => {
            return Ok(Reply::ok(
                json!({ "error": format!("Cannot reach LiteLLM: {e}") }),
            ));
        }
    };
    let models: Vec<Value> = data["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|m| {
                    let lm = m["litellm_params"]["model"].as_str().unwrap_or_default();
                    let provider = lm.split_once('/').map_or("unknown", |(p, _)| p);
                    let mut o = Map::new();
                    if let Some(id) = m.get("model_name") {
                        o.insert("id".into(), id.clone());
                    }
                    o.insert("provider".into(), provider.into());
                    o.insert("litellmModel".into(), lm.into());
                    Value::Object(o)
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Reply::ok(json!({ "models": models })))
}

/// `openRouterModelCache`: the live list, five minutes.
type Cached = Option<(Vec<Value>, Instant)>;
static OPENROUTER_CACHE: LazyLock<Mutex<Cached>> = LazyLock::new(|| Mutex::new(None));
const OPENROUTER_TTL: Duration = Duration::from_mins(5);

async fn openrouter_models(key: &str) -> Result<Vec<Value>, String> {
    if let Some((data, at)) = OPENROUTER_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        && at.elapsed() < OPENROUTER_TTL
    {
        return Ok(data.clone());
    }
    let res = reqwest::Client::new()
        .get("https://openrouter.ai/api/v1/models")
        .bearer_auth(key)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| fetch_error(&e))?;
    if !res.status().is_success() {
        return Err(format!("OpenRouter API returned {}", res.status().as_u16()));
    }
    let body: Value = res.json().await.map_err(|e| e.to_string())?;
    let data = body["data"].as_array().cloned().unwrap_or_default();
    *OPENROUTER_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some((data.clone(), Instant::now()));
    Ok(data)
}

static FLOAT_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[+-]?(?:Infinity|(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)"));

/// `parseFloat(s)`.
fn parse_float(s: &str) -> f64 {
    let s = js::trim(s);
    FLOAT_PREFIX.find(s).map_or(f64::NAN, |m| {
        let t = m.as_str();
        match t.trim_start_matches(['+', '-']) {
            "Infinity" if t.starts_with('-') => f64::NEG_INFINITY,
            "Infinity" => f64::INFINITY,
            _ => t.parse().unwrap_or(f64::NAN),
        }
    })
}

/// `+(x * 1e6).toFixed(2)`.
fn per_million(price: f64) -> Value {
    js::number(format!("{:.2}", price * 1_000_000.0).parse().unwrap_or(0.0))
}

/// `mapOpenRouterModel`.
fn map_openrouter(m: &Value) -> Value {
    let price = |k: &str| {
        m["pricing"][k]
            .as_str()
            .filter(|s| !s.is_empty())
            .map_or(0.0, parse_float)
    };
    let modality = |side: &str, what: &str| {
        m["architecture"][side]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x == what))
    };
    let mut o = Map::new();
    o.insert("id".into(), m["id"].clone());
    if let Some(n) = m.get("name") {
        o.insert("label".into(), n.clone());
    }
    let cw = &m["context_length"];
    o.insert(
        "contextWindow".into(),
        if js::truthy(cw) { cw.clone() } else { 0.into() },
    );
    let max_out = &m["top_provider"]["max_completion_tokens"];
    if js::truthy(max_out) {
        o.insert("maxOutputTokens".into(), max_out.clone());
    }
    o.insert("costPerInputToken".into(), per_million(price("prompt")));
    o.insert(
        "costPerOutputToken".into(),
        per_million(price("completion")),
    );
    o.insert(
        "supportsVision".into(),
        modality("input_modalities", "image").into(),
    );
    o.insert(
        "supportsTools".into(),
        modality("output_modalities", "text").into(),
    );
    Value::Object(o)
}

/// `GET /api/models/providers/openrouter/search?q&limit`.
pub(crate) async fn openrouter_search(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    RawQuery(q): RawQuery,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let q = q.as_deref();
    // `Math.min(Math.max(parseInt(limit || '20') || 20, 1), 50)`.
    let limit = query_value(q, "limit")
        .filter(|l| !l.is_empty())
        .and_then(|l| js::parse_int(&l))
        .filter(|n| *n != 0.0)
        .unwrap_or(20.0)
        .clamp(1.0, 50.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped
    let limit = limit as usize;
    let query = js::trim(&query_value(q, "q").unwrap_or_default()).to_lowercase();
    let install = Install { state: &state };
    let key = match Install::env("OPENROUTER_API_KEY") {
        Some(k) => Some(k),
        None => install.secret("system", "openrouter_api_key").await,
    };
    let Some(key) = key else {
        return Ok(Reply::ok(json!({
            "configured": false,
            "error": "OpenRouter API key not configured. Add it on the Secrets page or set OPENROUTER_API_KEY.",
            "models": [],
        })));
    };
    match openrouter_models(&key).await {
        Ok(all) => {
            let lower = |v: &Value| v.as_str().unwrap_or_default().to_lowercase();
            let filtered: Vec<&Value> = all
                .iter()
                .filter(|m| {
                    query.is_empty()
                        || lower(&m["id"]).contains(&query)
                        || lower(&m["name"]).contains(&query)
                })
                .collect();
            let models: Vec<Value> = filtered
                .iter()
                .take(limit)
                .map(|m| map_openrouter(m))
                .collect();
            // Node: `cached` is false within a second of the fetch.
            let cached = OPENROUTER_CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(1));
            Ok(Reply::ok(json!({
                "configured": true, "models": models, "total": filtered.len(), "cached": cached,
            })))
        }
        Err(e) => Ok(Reply::ok(json!({
            "configured": true,
            "error": format!("Failed to fetch OpenRouter models: {e}"),
            "models": [],
        }))),
    }
}

/// `resolveCustomApiKey(apiKeyRef, userId)`: `env:` first, then the user's
/// vault, then the system vault.
pub(crate) async fn custom_api_key(
    state: &AppState,
    reference: Option<&str>,
    user: &str,
) -> Option<String> {
    let reference = reference.filter(|r| !r.is_empty())?;
    if let Some(var) = reference.strip_prefix("env:") {
        return Install::env(var);
    }
    let install = Install { state };
    if user != "system"
        && let Some(v) = install.secret(user, reference).await
    {
        return Some(v);
    }
    install.secret("system", reference).await
}

fn opt_string(b: &Map<String, Value>, key: &str) -> Result<Option<String>, Failure> {
    match b.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Failure::Validation("body".into())),
    }
}

/// The `OpenAI` (`{data:[{id}]}`) or native Gemini (`{models:[{name}]}`) list.
fn listed_models(json: &Value) -> Option<Vec<Value>> {
    if let Some(data) = json.get("data").and_then(Value::as_array) {
        return Some(
            data.iter()
                .map(|m| {
                    let mut o = Map::new();
                    o.insert("id".into(), m["id"].clone());
                    let label = m
                        .get("displayName")
                        .filter(|d| js::truthy(d))
                        .unwrap_or(&m["id"]);
                    o.insert("label".into(), label.clone());
                    if let Some(owned) = m.get("owned_by") {
                        o.insert("ownedBy".into(), owned.clone());
                    }
                    Value::Object(o)
                })
                .collect(),
        );
    }
    let list = json.get("models").and_then(Value::as_array)?;
    Some(
        list.iter()
            .filter(|m| js::truthy(&m["name"]))
            .map(|m| {
                let name = m["name"].as_str().unwrap_or_default();
                let id = name.strip_prefix("models/").unwrap_or(name);
                let label = m["displayName"]
                    .as_str()
                    .filter(|d| !d.is_empty())
                    .unwrap_or(id);
                json!({ "id": id, "label": label })
            })
            .collect(),
    )
}

/// `POST /api/models/custom/discover-models` (`discoverCustomModels`).
#[allow(clippy::too_many_lines)] // `discoverCustomModels`, kept whole
pub(crate) async fn custom_discover(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    body: Bytes,
) -> Result<Reply, Failure> {
    if let Some(r) = denied(&p) {
        return Ok(r);
    }
    let Some(user) = &p.user else {
        return Ok(Reply::ok(Value::Null));
    };
    let b = body_object(&body)?;
    let [
        provider,
        endpoint,
        key_ref,
        auth_type,
        header_name,
        param_name,
        path,
    ] = [
        "provider",
        "endpoint",
        "apiKeyRef",
        "authType",
        "headerName",
        "paramName",
        "path",
    ]
    .map(|k| opt_string(&b, k));
    let (provider, endpoint, key_ref, auth_type, header_name, param_name, path) = (
        provider?,
        endpoint?,
        key_ref?,
        auth_type?,
        header_name?,
        param_name?,
        path?,
    );
    if auth_type
        .as_deref()
        .is_some_and(|a| !matches!(a, "bearer" | "header" | "query"))
    {
        return Err(Failure::Validation("body".into()));
    }
    let fail = |configured: bool, error: String| {
        Ok(Reply::ok(
            json!({ "configured": configured, "error": error, "models": [] }),
        ))
    };
    let endpoint = endpoint.as_deref().map(|e| e.trim_end_matches('/'));
    let Some(endpoint) = endpoint.filter(|e| !e.is_empty()) else {
        return fail(false, "Endpoint URL is required".into());
    };
    let path = path.filter(|p| !p.is_empty()).unwrap_or_else(|| {
        if provider.as_deref() == Some("custom-gemini") {
            "/v1beta/models".into()
        } else {
            "/v1/models".into()
        }
    });
    let mut headers: Vec<(String, String)> = vec![("Accept".into(), "application/json".into())];
    let mut query: Vec<(String, String)> = Vec::new();
    let key = custom_api_key(&state, key_ref.as_deref(), &user.id).await;
    if let (Some(r), None) = (key_ref.as_deref().filter(|r| !r.is_empty()), &key) {
        return fail(
            false,
            format!(
                "Could not resolve API key (apiKeyRef='{r}'). Store it on the Secrets page under that exact name, or use 'env:VAR_NAME'."
            ),
        );
    }
    let has = |h: &[(String, String)], n: &str| h.iter().any(|(k, _)| k == n);
    if let Some(key) = &key {
        match auth_type.as_deref().unwrap_or("bearer") {
            "bearer" => headers.push(("Authorization".into(), format!("Bearer {key}"))),
            "header" => {
                if let Some(h) = header_name.as_deref().filter(|h| !h.is_empty()) {
                    headers.push((h.to_owned(), key.clone()));
                }
            }
            _ => {
                if let Some(q) = param_name.as_deref().filter(|q| !q.is_empty()) {
                    query.push((q.to_owned(), key.clone()));
                }
            }
        }
        if provider.as_deref() == Some("custom-anthropic") && !has(&headers, "x-api-key") {
            headers.push(("x-api-key".into(), key.clone()));
        }
    }
    if provider.as_deref() == Some("custom-anthropic") && !has(&headers, "anthropic-version") {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    let qs = if query.is_empty() {
        String::new()
    } else {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&query)
            .finish();
        format!("{}{encoded}", if path.contains('?') { '&' } else { '?' })
    };
    let req = Request {
        method: "GET".into(),
        headers,
        body: None,
    };
    let url = format!("{endpoint}{path}{qs}");
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        fetch_guarded(&url, &req, 5, &system_resolve),
    )
    .await;
    let res = match res {
        Err(_) => return fail(true, "Timed out reaching endpoint (10s)".into()),
        Ok(Err(e)) => return fail(true, format!("Failed to reach endpoint: {e}")),
        Ok(Ok(r)) => r,
    };
    if !res.ok() {
        let txt: String = res.body.chars().take(200).collect();
        let tail = if txt.is_empty() {
            String::new()
        } else {
            format!(": {txt}")
        };
        return fail(true, format!("Endpoint returned {}{tail}", res.status));
    }
    let Ok(json) = serde_json::from_str::<Value>(&res.body) else {
        return fail(
            true,
            "Failed to reach endpoint: Failed to parse JSON".into(),
        );
    };
    let Some(models) = listed_models(&json) else {
        return fail(true, "Unrecognized model-list response shape".into());
    };
    Ok(Reply::ok(
        json!({ "configured": true, "total": models.len(), "models": models }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_follow_node() {
        assert_eq!(infer_tier("deepseek-chat", None), "other");
        assert_eq!(infer_tier("deepseek-reasoner", None), "reasoning");
        assert_eq!(infer_tier("gpt-4o-mini", None), "cheap");
        assert_eq!(infer_tier("gemini-2.5-pro", None), "flagship");
        assert_eq!(infer_tier("gemini-2.0-flash", None), "balanced");
        assert_eq!(infer_tier("text-embedding-3", None), "embedding");
    }

    #[test]
    fn openrouter_mapping() {
        let m = map_openrouter(&json!({
            "id": "a/b", "name": "B", "context_length": 0,
            "pricing": {"prompt": "0.0000025", "completion": ""},
            "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"]}
        }));
        assert_eq!(
            m,
            json!({"id":"a/b","label":"B","contextWindow":0,"costPerInputToken":2.5,
                   "costPerOutputToken":0,"supportsVision":true,"supportsTools":true})
        );
    }
}
