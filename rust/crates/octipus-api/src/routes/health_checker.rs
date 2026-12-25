//! The provider health checker (src/models/health-checker.ts) and the two
//! health routes that need it: `GET /api/health/detailed` and
//! `GET /api/health/models` (src/api/routes/health.ts). [`system_health`]
//! is `getSystemHealth()` for `GET /api/models/health`.
//!
//! Each direct provider's `checkHealth()` is ported here: the install key
//! (env, then the `system` vault entry), then the vendor's list call. Fetch
//! failures carry Bun's messages ("Unable to connect. …", "The operation
//! timed out."), which Node's network-error test reads.
//!
//! ponytail: this process has no shared circuit-breaker or rate-limit
//! registry yet, so no breaker is open and `rateLimits`/`circuitBreakers`
//! are empty; read them here once the model client owns one.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::MethodRouter;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use octipus_agent::agent_manager::AgentStatus;
use octipus_models::registry::{ModelConfigRow, ModelRegistry};
use serde_json::{Map, Value, json};

use super::settings::ctx;
use crate::pipeline::guards::admin_denied;
use crate::pipeline::{Failure, Native, Principal, Reply};
use crate::{AppState, NativeRoute};

const CONNECT: &str = "Unable to connect. Is the computer able to access the url?";
const TIMED_OUT: &str = "The operation timed out.";
/// `HEALTH_CACHE_TTL`; an unhealthy probe is kept 10 s.
const TTL: Duration = Duration::from_secs(30);
const TTL_UNHEALTHY: Duration = Duration::from_secs(10);
/// `HEARTBEAT_STALE_MS`.
const HEARTBEAT_STALE_MS: i64 = 30_000;

/// The process start (`gateway.startedAt`); [`mark_started`] sets it at boot.
static STARTED: LazyLock<(Instant, String)> = LazyLock::new(|| (Instant::now(), now_iso()));

/// Records the process start for `uptime` and `startedAt`.
pub(crate) fn mark_started() {
    LazyLock::force(&STARTED);
}

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// A fetch failure as Bun words it.
fn fetch_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        TIMED_OUT.into()
    } else if e.is_connect() {
        CONNECT.into()
    } else {
        e.to_string()
    }
}

fn network(msg: &str) -> bool {
    msg.contains("Unable to connect")
        || msg.contains("ECONNREFUSED")
        || msg.contains("fetch failed")
}

/// `ProviderHealthStatus`.
struct Health {
    healthy: bool,
    latency: Option<u64>,
    error: Option<String>,
}

impl Health {
    fn up(latency: Option<u64>) -> Self {
        Self {
            healthy: true,
            latency,
            error: None,
        }
    }
    fn down(error: impl Into<String>) -> Self {
        Self {
            healthy: false,
            latency: None,
            error: Some(error.into()),
        }
    }
}

/// The settings and keys the probes read.
pub(crate) struct Probes<'a> {
    native: &'a Native,
    settings: HashMap<&'static str, String>,
    http: reqwest::Client,
}

const SETTINGS: [&str; 9] = [
    "litellm.proxyUrl",
    "ollama.url",
    "cliModels.path",
    "cliModels.claudeCode.binaryPath",
    "cliModels.codexCli.binaryPath",
    "cliModels.antigravityCli.binaryPath",
    "cliModels.copilotCli.binaryPath",
    "cliModels.grokBuild.binaryPath",
    "cliModels.museCli.binaryPath",
];

/// Direct providers: name, base URL, key env, vault entry, missing-key error.
const DIRECT: [(&str, &str, &str, &str, &str); 9] = [
    (
        "openai",
        "https://api.openai.com/v1",
        "OPENAI_API_KEY",
        "openai_api_key",
        "OpenAI API key not configured",
    ),
    (
        "gemini",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "GEMINI_API_KEY",
        "gemini_api_key",
        "Gemini API key not configured",
    ),
    (
        "deepseek",
        "https://api.deepseek.com/v1",
        "DEEPSEEK_API_KEY",
        "deepseek_api_key",
        "DeepSeek API key not configured",
    ),
    (
        "grok",
        "https://api.x.ai/v1",
        "XAI_API_KEY",
        "xai_api_key",
        "Grok (xAI) API key not configured",
    ),
    (
        "mistral",
        "https://api.mistral.ai/v1",
        "MISTRAL_API_KEY",
        "mistral_api_key",
        "Mistral API key not configured",
    ),
    (
        "zai",
        "https://api.z.ai/api/paas/v4",
        "ZAI_API_KEY",
        "zai_api_key",
        "z.ai API key not configured",
    ),
    (
        "moonshot",
        "https://api.moonshot.ai/v1",
        "MOONSHOT_API_KEY",
        "moonshot_api_key",
        "Moonshot API key not configured",
    ),
    (
        "meta",
        "https://api.meta.ai/v1",
        "META_API_KEY",
        "meta_api_key",
        "Meta API key not configured",
    ),
    (
        "openrouter",
        "https://openrouter.ai/api/v1",
        "OPENROUTER_API_KEY",
        "openrouter_api_key",
        "OpenRouter API key not configured",
    ),
];

/// Every provider the router registers (`getProviderByName`); `litellm`
/// only with a proxy URL.
const REGISTERED: [&str; 20] = [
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

impl<'a> Probes<'a> {
    pub(crate) async fn new(state: &'a AppState) -> Result<Self, Failure> {
        let c = ctx(state).await?;
        let mut settings = HashMap::new();
        for key in SETTINGS {
            if let Some(v) = c.get(key).await?.as_str().filter(|v| !v.is_empty()) {
                settings.insert(key, v.to_owned());
            }
        }
        Ok(Self {
            native: c.native,
            settings,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| Failure::internal(e.to_string()))?,
        })
    }

    fn setting(&self, key: &str) -> Option<&str> {
        self.settings.get(key).map(String::as_str)
    }

    fn env(&self, var: &str) -> Option<String> {
        self.native
            .settings()
            .env()
            .get(var)
            .filter(|v| !v.is_empty())
            .cloned()
    }

    /// `getApiKey()`: env first, then `vault.getByName('system', entry)`.
    async fn key(&self, var: &str, entry: &str) -> Option<String> {
        match self.env(var) {
            Some(k) => Some(k),
            None => self.system_secret(entry).await,
        }
    }

    /// `vault.getByName('system', entry)`; a failed read is no secret.
    pub(super) async fn system_secret(&self, entry: &str) -> Option<String> {
        let keys = self.native.vault_keys().await.ok()?;
        crate::routes::vault::get_by_name(&self.native.db, &keys, "system", entry)
            .await
            .ok()
            .flatten()
            .filter(|k| !k.is_empty())
    }

    fn registered(&self, provider: &str) -> bool {
        REGISTERED.contains(&provider)
            || (provider == "litellm" && self.setting("litellm.proxyUrl").is_some())
    }

    /// `GET url` with optional headers; `Ok(status)` or Bun's error text.
    async fn get(
        &self,
        url: &str,
        headers: &[(&str, String)],
        timeout: Duration,
    ) -> Result<u16, String> {
        let mut req = self.http.get(url).timeout(timeout);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        req.send()
            .await
            .map(|r| r.status().as_u16())
            .map_err(|e| fetch_error(&e))
    }

    /// The `OpenAI` SDK's `models.list()` against `base`.
    async fn list_models(&self, base: &str, key: &str) -> Health {
        let start = Instant::now();
        let res = self
            .http
            .get(format!("{base}/models"))
            .bearer_auth(key)
            .timeout(Duration::from_secs(30))
            .send()
            .await;
        match res {
            Err(e) if e.is_connect() => Health::down("Connection error."),
            Err(e) if e.is_timeout() => Health::down("Request timed out."),
            Err(e) => Health::down(e.to_string()),
            Ok(r) if r.status().is_success() => Health::up(Some(ms(start))),
            Ok(r) => {
                let status = r.status().as_u16();
                let body: Value = r.json().await.unwrap_or(Value::Null);
                let msg = body["error"]["message"]
                    .as_str()
                    .map_or_else(|| "status code (no body)".to_owned(), str::to_owned);
                Health::down(format!("{status} {msg}"))
            }
        }
    }

    /// One provider's `checkHealth()`.
    #[allow(clippy::too_many_lines)] // one arm per provider, as Node's classes
    async fn check_health(&self, provider: &str) -> Health {
        if let Some(&(_, base, var, entry, missing)) = DIRECT.iter().find(|d| d.0 == provider) {
            let Some(key) = self.key(var, entry).await else {
                return Health::down(missing);
            };
            if provider == "openrouter" {
                let start = Instant::now();
                return match self
                    .get(
                        &format!("{base}/auth/key"),
                        &[("authorization", format!("Bearer {key}"))],
                        Duration::from_mins(5),
                    )
                    .await
                {
                    Ok(s) if (200..300).contains(&s) => Health::up(Some(ms(start))),
                    Ok(s) => Health::down(format!("OpenRouter API returned {s}")),
                    Err(e) => Health::down(e),
                };
            }
            let base = if provider == "moonshot" {
                self.env("MOONSHOT_BASE_URL")
                    .unwrap_or_else(|| base.to_owned())
            } else {
                base.to_owned()
            };
            return self.list_models(&base, &key).await;
        }
        match provider {
            "anthropic" => {
                let Some(key) = self.key("ANTHROPIC_API_KEY", "anthropic_api_key").await else {
                    return Health::down("Anthropic API key not configured");
                };
                let start = Instant::now();
                let res = self
                    .http
                    .get("https://api.anthropic.com/v1/models")
                    .header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await;
                match res {
                    Err(e) => Health::down(fetch_error(&e)),
                    Ok(r) if r.status().is_success() => Health::up(Some(ms(start))),
                    Ok(r) => {
                        let status = r.status().as_u16();
                        let text = r.text().await.unwrap_or_default();
                        let cut = octipus_models::js::utf16_to_byte(&text, 200);
                        Health::down(format!("Anthropic API error ({status}): {}", &text[..cut]))
                    }
                }
            }
            "voyage" => {
                let Some(key) = self.key("VOYAGE_API_KEY", "voyage_api_key").await else {
                    return Health::down("API key not configured");
                };
                let start = Instant::now();
                let res = self
                    .http
                    .post("https://api.voyageai.com/v1/embeddings")
                    .bearer_auth(key)
                    .json(&json!({ "model": "voyage-4-lite", "input": ["health check"], "input_type": "document" }))
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await;
                match res {
                    Err(e) => Health::down(fetch_error(&e)),
                    Ok(r) => Health {
                        healthy: r.status().is_success(),
                        latency: Some(ms(start)),
                        error: (!r.status().is_success())
                            .then(|| format!("HTTP {}", r.status().as_u16())),
                    },
                }
            }
            "vertex" => self.vertex().await,
            "ollama" => {
                let Some(url) = self.setting("ollama.url") else {
                    return Health::down("Ollama URL not configured");
                };
                let start = Instant::now();
                match self
                    .get(&format!("{url}/api/tags"), &[], Duration::from_secs(5))
                    .await
                {
                    Ok(s) if (200..300).contains(&s) => Health::up(Some(ms(start))),
                    Ok(s) => Health::down(format!("Ollama HTTP {s}")),
                    Err(e) => Health::down(e),
                }
            }
            "litellm" => {
                let url = self.setting("litellm.proxyUrl").unwrap_or_default();
                let start = Instant::now();
                match self
                    .get(
                        &format!("{url}/health/readiness"),
                        &[],
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(s) if (200..300).contains(&s) => Health::up(Some(ms(start))),
                    Ok(s) => Health::down(format!("HTTP {s}")),
                    Err(e) => Health::down(e),
                }
            }
            "local-engine" => {
                let installed = super::local_engine::supervisor()
                    .ok()
                    .and_then(|engine| engine.engine_binary_path())
                    .is_some_and(|b| b.exists());
                if installed {
                    Health::up(None)
                } else {
                    Health::down("The local embedding engine is not installed.")
                }
            }
            "typesafe" => {
                let direct = self.key("TYPESAFE_API_KEY", "typesafe_api_key").await;
                let gateway = self.key("AI_GATEWAY_API_KEY", "ai_gateway_api_key").await;
                if direct.is_some() || gateway.is_some() {
                    Health::up(None)
                } else {
                    Health::down("API key not configured")
                }
            }
            "cli" => {
                if self
                    .cli_executables()
                    .await
                    .iter()
                    .any(|c| c["status"] == "healthy")
                {
                    Health::up(None)
                } else {
                    Health::down("No CLI tools available")
                }
            }
            // local-audio and the custom-* providers report healthy (per-model).
            _ => Health::up(None),
        }
    }

    pub(super) async fn vertex_account(&self) -> Option<Value> {
        let raw = match self.env("VERTEX_SERVICE_ACCOUNT_JSON") {
            Some(r) => Some(r),
            None => self.system_secret("vertex_service_account").await,
        };
        raw.and_then(|r| serde_json::from_str::<Value>(&r).ok())
            .filter(|sa| sa["client_email"].is_string() && sa["private_key"].is_string())
    }

    /// `VertexProvider.checkHealth`: load the service account, mint a token.
    async fn vertex(&self) -> Health {
        let start = Instant::now();
        let Some(sa) = self.vertex_account().await else {
            return Health::down("Vertex service account not configured");
        };
        match mint_vertex_token(&self.http, &sa).await {
            Ok(_) => Health::up(Some(ms(start))),
            Err(e) => Health::down(e),
        }
    }

    pub(super) async fn vertex_client(&self) -> Result<octipus_models::Provider, String> {
        let sa = self
            .vertex_account()
            .await
            .ok_or("vertex API key is not configured. Add it on the Secrets page.")?;
        let project = self
            .env("VERTEX_PROJECT")
            .or_else(|| self.env("GOOGLE_CLOUD_PROJECT"))
            .or_else(|| {
                sa["project_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .ok_or(
                "Vertex project not set (VERTEX_PROJECT / GOOGLE_CLOUD_PROJECT or SA project_id)",
            )?;
        let location = self
            .env("VERTEX_LOCATION")
            .or_else(|| self.env("GOOGLE_CLOUD_LOCATION"))
            .unwrap_or_else(|| "us-central1".to_owned());
        if !location
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return Err("Invalid Vertex location".into());
        }
        let base = format!(
            "https://{location}-aiplatform.googleapis.com/v1beta1/projects/{project}/locations/{location}/endpoints/openapi"
        );
        let token = mint_vertex_token(&self.http, &sa).await?;
        octipus_models::Provider::new("vertex", octipus_models::Dialect::OpenAi, base, Some(token))
            .map_err(|e| e.to_string())
    }

    /// `cliExecutableHealth()`.
    pub(crate) async fn cli_executables(&self) -> Vec<Value> {
        let path = match self
            .setting("cliModels.path")
            .filter(|path| !path.is_empty())
        {
            Some(path) => path,
            None => super::settings_host::default_server_path().await,
        };
        [
            ("claude", "cliModels.claudeCode.binaryPath", "claude"),
            ("codex", "cliModels.codexCli.binaryPath", "codex"),
            ("agy", "cliModels.antigravityCli.binaryPath", "agy"),
            ("copilot", "cliModels.copilotCli.binaryPath", "copilot"),
            ("grok", "cliModels.grokBuild.binaryPath", "grok"),
            ("muse", "cliModels.museCli.binaryPath", "muse"),
        ]
        .into_iter()
        .map(|(name, key, default)| {
            let binary = self.setting(key).unwrap_or(default);
            match resolve_executable(binary, path) {
                Some(p) => json!({ "name": name, "status": "healthy", "path": p.to_string_lossy() }),
                None => json!({ "name": name, "status": "unhealthy", "message": format!(
                    "CLI executable \"{binary}\" was not found or is not executable. Searched PATH={path}. Configure cliModels binaryPath and cliModels.path, then restart Octipus."
                ) }),
            }
        })
        .collect()
    }

    // ── HealthChecker ───────────────────────────────────────────────────

    /// `probeProvider(provider)`, cached 30 s (10 s when unhealthy).
    async fn probe_provider(&self, provider: &str) -> Value {
        let key = format!("health:provider:{provider}");
        if let Some(v) = cached(&key) {
            return v;
        }
        let probe = if self.registered(provider) {
            let h = self.check_health(provider).await;
            if h.healthy {
                let latency = h.latency.unwrap_or(0);
                json!({ "status": if latency < 5000 { "healthy" } else { "degraded" }, "latency": latency })
            } else {
                let mut p = json!({ "status": "unhealthy" });
                if let Some(e) = h.error {
                    p["error"] = json!(e);
                }
                p
            }
        } else {
            let proxy = self.check_litellm_proxy().await;
            if proxy["status"] == "healthy" {
                json!({ "status": "healthy" })
            } else {
                let what = proxy["message"]
                    .as_str()
                    .or_else(|| proxy["status"].as_str())
                    .unwrap_or_default();
                json!({ "status": "unhealthy", "error": format!("LiteLLM proxy: {what}") })
            }
        };
        let ttl = if probe["status"] == "unhealthy" {
            TTL_UNHEALTHY
        } else {
            TTL
        };
        remember(&key, &probe, ttl);
        probe
    }

    /// `checkLiteLLMProxy()`.
    pub(crate) async fn check_litellm_proxy(&self) -> Value {
        let url = self.setting("litellm.proxyUrl").unwrap_or_default();
        let mut headers = vec![];
        if let Some(k) = self.key("LITELLM_API_KEY", "litellm_api_key").await {
            headers.push(("authorization", format!("Bearer {k}")));
        }
        let start = Instant::now();
        match self
            .get(
                &format!("{url}/health/liveliness"),
                &headers,
                Duration::from_secs(5),
            )
            .await
        {
            Ok(s) if (200..300).contains(&s) => {
                json!({ "service": "litellm", "status": "healthy", "latency": ms(start), "lastChecked": now_iso() })
            }
            Ok(s) => {
                json!({ "service": "litellm", "status": "unhealthy", "message": format!("HTTP {s}"), "lastChecked": now_iso() })
            }
            Err(e) => {
                let (status, message) = if e == TIMED_OUT {
                    ("unhealthy", "Health check timed out".to_owned())
                } else if network(&e) {
                    ("not_configured", "Not configured".to_owned())
                } else if url.is_empty() {
                    // `fetch('/health/liveliness')`: Bun's relative-URL error.
                    ("unhealthy", "fetch() URL is invalid".to_owned())
                } else {
                    ("unhealthy", e)
                };
                json!({ "service": "litellm", "status": status, "message": message, "lastChecked": now_iso() })
            }
        }
    }

    /// `checkOllama()`.
    pub(crate) async fn check_ollama(&self) -> Value {
        if self.setting("ollama.url").is_none() {
            return json!({ "service": "ollama", "status": "not_configured", "message": "Not configured", "lastChecked": now_iso() });
        }
        let probe = self.probe_provider("ollama").await;
        if probe["status"] != "unhealthy" {
            let mut v = json!({ "service": "ollama", "status": probe["status"] });
            if !probe["latency"].is_null() {
                v["latency"] = probe["latency"].clone();
            }
            v["lastChecked"] = json!(now_iso());
            return v;
        }
        let msg = probe["error"].as_str().unwrap_or("unhealthy");
        let (status, message) = if network(msg) {
            ("not_configured", "Not configured")
        } else {
            ("unhealthy", msg)
        };
        json!({ "service": "ollama", "status": status, "message": message, "lastChecked": now_iso() })
    }

    /// `checkDirectProvider(name, provider)`.
    async fn check_direct(&self, name: &str) -> Value {
        let h = self.check_health(name).await;
        let mut v = Map::new();
        v.insert("service".into(), json!(name));
        if !h.healthy
            && let Some(e) = &h.error
        {
            let lower = e.to_lowercase();
            let nc = lower.contains("not configured") || lower.contains("not available");
            v.insert(
                "status".into(),
                json!(if nc { "not_configured" } else { "unhealthy" }),
            );
            v.insert(
                "message".into(),
                json!(if nc { "Not configured" } else { e.as_str() }),
            );
        } else {
            v.insert(
                "status".into(),
                json!(if h.healthy { "healthy" } else { "unhealthy" }),
            );
            if let Some(l) = h.latency {
                v.insert("latency".into(), json!(l));
            }
            if let Some(e) = h.error {
                v.insert("message".into(), json!(e));
            }
        }
        v.insert("lastChecked".into(), json!(now_iso()));
        Value::Object(v)
    }

    async fn litellm_routes(&self, models: &[ModelConfigRow]) -> Value {
        let health = if let Some(v) = cached("health:litellm:routes") {
            Some(v)
        } else {
            {
                let url = self.setting("litellm.proxyUrl").unwrap_or_default();
                let mut req = self
                    .http
                    .get(format!("{url}/health"))
                    .timeout(Duration::from_secs(5));
                if let Some(k) = self.key("LITELLM_API_KEY", "litellm_api_key").await {
                    req = req.bearer_auth(k);
                }
                let v = match req.send().await {
                    Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                    _ => None,
                };
                if let Some(v) = &v {
                    remember("health:litellm:routes", v, TTL);
                }
                v
            }
        };
        let results: Vec<Value> = models
            .iter()
            .map(|m| {
                let Some(h) = &health else {
                    return json!({ "name": m.model_id, "status": "degraded", "error": "litellm /health unavailable" });
                };
                let hit = h["unhealthy_endpoints"].as_array().and_then(|a| {
                    a.iter().find(|e| e["model"].as_str().is_some_and(|em| !em.is_empty() && em.contains(m.model_id.as_str())))
                });
                match hit {
                    Some(e) => json!({ "name": m.model_id, "status": "unhealthy",
                        "error": e["error"].as_str().filter(|s| !s.is_empty()).unwrap_or("route reported unhealthy") }),
                    None => json!({ "name": m.model_id, "status": "healthy" }),
                }
            })
            .collect();
        let healthy = results.iter().filter(|r| r["status"] == "healthy").count();
        let status = if healthy == results.len() {
            "healthy"
        } else if healthy > 0 {
            "degraded"
        } else {
            "unhealthy"
        };
        json!({ "provider": "litellm", "status": status, "models": results, "lastChecked": now_iso() })
    }

    /// `checkProvider(provider, models)`.
    async fn check_provider(&self, provider: &str, models: &[ModelConfigRow]) -> Value {
        if provider == "litellm" {
            return self.litellm_routes(models).await;
        }
        let probe = self.probe_provider(provider).await;
        let model_results: Vec<Value> = models
            .iter()
            .take(3)
            .map(|m| {
                let mut v = json!({ "name": m.model_id });
                if let (Value::Object(o), Value::Object(p)) = (&mut v, &probe) {
                    o.extend(p.clone());
                }
                v
            })
            .collect();
        let mut v = json!({ "provider": provider, "status": probe["status"] });
        if probe["status"] == "healthy" && !probe["latency"].is_null() {
            v["latency"] = probe["latency"].clone();
        }
        v["models"] = json!(model_results);
        v["lastChecked"] = json!(now_iso());
        if let Some(e) = probe["error"].as_str() {
            v["error"] = json!(e);
        }
        v
    }

    /// `checkAllProviders()`, cached 30 s.
    pub(crate) async fn check_all_providers(&self) -> Result<Vec<Value>, Failure> {
        const KEY: &str = "health:all";
        if let Some(snapshot) = octipus_db::kv::get(&self.native.db, KEY).await? {
            match serde_json::from_str(&snapshot) {
                Ok(providers) => return Ok(providers),
                Err(err) => tracing::warn!(%err, "Invalid cached provider health snapshot"),
            }
        }
        let models = ModelRegistry::new(self.native.db.clone())
            .get_all_models()
            .await?;
        let mut groups: Vec<(String, Vec<ModelConfigRow>)> = vec![];
        for m in models {
            match groups.iter_mut().find(|g| g.0 == m.provider) {
                Some(g) => g.1.push(m),
                None => groups.push((m.provider.clone(), vec![m])),
            }
        }
        let results =
            futures_util::future::join_all(groups.iter().map(|(p, ms)| self.check_provider(p, ms)))
                .await;
        octipus_db::kv::set(&self.native.db, KEY, &json!(results).to_string(), 30).await?;
        Ok(results)
    }

    /// The `custom` service of `/detailed`: every unique custom base reachable.
    async fn custom(&self) -> Value {
        let models = match ModelRegistry::new(self.native.db.clone())
            .get_all_models()
            .await
        {
            Ok(m) => m,
            Err(e) => {
                return json!({ "service": "custom", "status": "unhealthy", "message": e.to_string(), "lastChecked": now_iso() });
            }
        };
        let custom: Vec<&ModelConfigRow> = models
            .iter()
            .filter(|m| {
                m.provider.starts_with("custom-")
                    && m.endpoint.as_deref().is_some_and(|e| !e.is_empty())
            })
            .collect();
        if custom.is_empty() {
            return json!({ "service": "custom", "status": "not_configured", "message": "No custom endpoints registered", "lastChecked": now_iso() });
        }
        let mut bases: Vec<String> = vec![];
        for m in &custom {
            let b = m
                .endpoint
                .as_deref()
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_owned();
            if !bases.contains(&b) {
                bases.push(b);
            }
        }
        let start = Instant::now();
        let probes = futures_util::future::join_all(bases.iter().map(|b| async move {
            let t = Duration::from_secs(5);
            self.http.head(b).timeout(t).send().await.is_ok()
                || self.http.get(b).timeout(t).send().await.is_ok()
        }))
        .await;
        let reachable = probes.iter().filter(|ok| **ok).count();
        let total = bases.len();
        let status = if reachable == total {
            "healthy"
        } else if reachable == 0 {
            "unhealthy"
        } else {
            "degraded"
        };
        json!({
            "service": "custom", "status": status, "latency": ms(start),
            "message": format!("{reachable}/{total} endpoint{} reachable ({} model{})",
                if total == 1 { "" } else { "s" }, custom.len(), if custom.len() == 1 { "" } else { "s" }),
            "lastChecked": now_iso(),
        })
    }

    /// The scheduler service: `scheduler:heartbeat` and the queue.
    async fn scheduler(&self) -> Value {
        let db = &self.native.db;
        let read = async {
            let beat = octipus_db::kv::get(db, crate::task_queue::HEARTBEAT_KEY).await?;
            let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM kv_queue WHERE queue = $1")
                .bind(crate::task_queue::QUEUE)
                .fetch_one(db)
                .await?;
            Ok::<_, sqlx::Error>((beat, queued))
        };
        match read.await {
            Err(e) => {
                json!({ "service": "scheduler", "status": "unhealthy", "message": e.to_string(), "lastChecked": now_iso() })
            }
            Ok((beat, queued)) => {
                let at = beat
                    .and_then(|b| b.parse::<f64>().ok())
                    .filter(|n| n.is_finite());
                let Some(at) = at else {
                    return json!({ "service": "scheduler", "status": "not_configured", "message": "worker loop not started", "lastChecked": now_iso() });
                };
                #[allow(clippy::cast_possible_truncation)] // epoch milliseconds
                let age = chrono::Utc::now().timestamp_millis() - at as i64;
                if age > HEARTBEAT_STALE_MS {
                    #[allow(clippy::cast_precision_loss)]
                    let secs = (age as f64 / 1000.0).round();
                    json!({ "service": "scheduler", "status": "unhealthy", "message": format!("heartbeat stale ({secs}s)"), "lastChecked": now_iso() })
                } else {
                    // ponytail: `processing` is the in-process worker count;
                    // the Rust queue does not expose it yet, so 0.
                    json!({ "service": "scheduler", "status": "healthy", "message": format!("queue {queued}, processing 0"), "lastChecked": now_iso() })
                }
            }
        }
    }
}

/// `resolveExecutable(binary, path)`; `None` when not found.
pub(super) fn resolve_executable(binary: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let candidates: Vec<PathBuf> = if FsPath::new(binary).is_absolute() || binary.contains('/') {
        vec![std::path::absolute(binary).ok()?]
    } else {
        path.split(':')
            .filter(|d| !d.is_empty())
            .map(|d| FsPath::new(d).join(binary))
            .collect()
    };
    candidates
        .into_iter()
        .find(|c| {
            std::fs::metadata(c).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .map(|c| std::path::absolute(&c).unwrap_or(c))
}

/// `VertexTokenManager.mint()`.
pub(crate) async fn mint_vertex_token(
    http: &reqwest::Client,
    sa: &Value,
) -> Result<String, String> {
    let token_uri = sa["token_uri"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("https://oauth2.googleapis.com/token");
    let iat = chrono::Utc::now().timestamp();
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = URL_SAFE_NO_PAD.encode(
        json!({ "iss": sa["client_email"], "scope": "https://www.googleapis.com/auth/cloud-platform",
            "aud": token_uri, "iat": iat, "exp": iat + 3600 })
        .to_string(),
    );
    let input = format!("{header}.{claims}");
    let pem = sa["private_key"].as_str().unwrap_or_default();
    let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let der = STANDARD.decode(b64.trim()).map_err(|e| e.to_string())?;
    let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|e| e.to_string())?;
    let mut sig = vec![0; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        input.as_bytes(),
        &mut sig,
    )
    .map_err(|e| e.to_string())?;
    let assertion = format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig));
    let res = http
        .post(token_uri)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.as_str()),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| fetch_error(&e))?;
    if !res.status().is_success() {
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        let cut = octipus_models::js::utf16_to_byte(&text, 200);
        return Err(format!(
            "Vertex token mint failed: {status} {}",
            &text[..cut]
        ));
    }
    let body: Value = res.json().await.map_err(|e| e.to_string())?;
    body["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "Vertex token response missing access_token".into())
}

// ── the cache (`new Cache(HEALTH_CACHE_TTL)`) ─────────────────────────────

static CACHE: LazyLock<Mutex<HashMap<String, (Instant, Value)>>> = LazyLock::new(Mutex::default);

fn cached(key: &str) -> Option<Value> {
    let map = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    map.get(key)
        .filter(|(until, _)| *until > Instant::now())
        .map(|(_, v)| v.clone())
}

fn remember(key: &str, v: &Value, ttl: Duration) {
    let mut map = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, (until, _)| *until > Instant::now());
    map.insert(key.to_owned(), (Instant::now() + ttl, v.clone()));
}

// ── routes ───────────────────────────────────────────────────────────────

/// `/api/health/detailed` and `/api/health/models` (coverage sub-groups of
/// the `health` tag, as routes/health.rs names its own).
pub(crate) fn mount() -> Vec<(NativeRoute, MethodRouter<Arc<AppState>>)> {
    mark_started();
    super::health::mount_provider_health()
}

fn service(name: &str, r: Result<u128, String>) -> Value {
    let mut v = json!({ "service": name });
    match r {
        Ok(latency) => {
            v["status"] = json!("healthy");
            v["latency"] = json!(latency);
        }
        Err(e) => {
            v["status"] = json!("unhealthy");
            v["message"] = json!(e);
        }
    }
    v["lastChecked"] = json!(now_iso());
    v
}

/// `GET /api/health/detailed`.
pub(crate) async fn detailed(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let Some(user) = &p.user else {
        return Ok(Reply::status(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    };
    let version = super::plugin_market::index::app_version();
    if !user.is_admin {
        return Ok(Reply::ok(json!({ "status": "ok", "version": version })));
    }
    let probes = match Probes::new(&state).await {
        Ok(probes) => probes,
        Err(err) => {
            tracing::debug!(%err, "detailed health setup failed");
            let health: Map<String, Value> = [
                "database",
                "storage",
                "litellm",
                "ollama",
                "openai",
                "anthropic",
                "gemini",
                "deepseek",
                "grok",
                "mistral",
                "zai",
                "moonshot",
                "meta",
                "voyage",
                "openrouter",
                "custom",
            ]
            .into_iter()
            .map(|name| {
                (
                    name.into(),
                    service(name, Err("Health check failed".into())),
                )
            })
            .collect();
            return Ok(Reply::ok(json!({
                "status": "error", "state": "unknown", "uptime": 0,
                "agents": {"total": 0, "running": 0}, "health": health,
            })));
        }
    };

    let direct = [
        "openai",
        "anthropic",
        "gemini",
        "deepseek",
        "grok",
        "mistral",
        "zai",
        "moonshot",
        "meta",
        "voyage",
        "openrouter",
        "vertex",
    ];
    let (db, storage, litellm, ollama, directs, custom, scheduler) = tokio::join!(
        super::health::ping_state(&state),
        super::health::ping_state(&state),
        probes.check_litellm_proxy(),
        probes.check_ollama(),
        futures_util::future::join_all(direct.iter().map(|d| probes.check_direct(d))),
        probes.custom(),
        probes.scheduler(),
    );
    let mut health = Map::new();
    health.insert("database".into(), service("database", db));
    health.insert("storage".into(), service("storage", storage));
    health.insert("litellm".into(), litellm);
    health.insert("ollama".into(), ollama);
    for (name, v) in direct.iter().zip(directs) {
        health.insert((*name).into(), v);
    }
    health.insert("custom".into(), custom);
    health.insert("scheduler".into(), scheduler);
    let agents = crate::agent_host::live_manager(&state)
        .map(|m| m.list())
        .unwrap_or_default();
    let running = agents
        .iter()
        .filter(|a| a.status == AgentStatus::Running)
        .count();
    Ok(Reply::ok(json!({
        "status": "ok",
        "version": version,
        "state": "running",
        "uptime": ms(STARTED.0),
        "startedAt": STARTED.1,
        "agents": { "total": agents.len(), "running": running },
        "cliExecutables": probes.cli_executables().await,
        "health": health,
    })))
}

/// `GET /api/health/models` (admin).
pub(crate) async fn models(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if let Some((s, b)) = admin_denied(&p) {
        return Ok(Reply::status(s, b));
    }
    let providers = Probes::new(&state).await?.check_all_providers().await?;
    let rows: Vec<Value> = providers
        .iter()
        .map(|p| {
            let mut v = json!({ "provider": p["provider"], "status": p["status"] });
            if !p["latency"].is_null() {
                v["latency"] = p["latency"].clone();
            }
            v["models"] = json!(p["models"].as_array().map_or(0, Vec::len));
            v["lastChecked"] = p["lastChecked"].clone();
            v
        })
        .collect();
    Ok(Reply::ok(json!({ "providers": rows })))
}

/// Populate the initial provider snapshot, as the Node gateway does at boot.
pub(crate) async fn warm_provider_health(state: Arc<AppState>) {
    let Some(native) = state.native.as_ref() else {
        return;
    };
    let settings = native.settings();
    let mut changes = settings.changes();
    // In a fresh installation the database can become reachable before the
    // initial settings read succeeds. Warm only once its snapshot is ready.
    while settings.current().await.is_none() {
        if !changes.changed().await {
            return;
        }
    }
    let result = async { Probes::new(&state).await?.check_all_providers().await }.await;
    if let Err(err) = result {
        tracing::warn!(?err, "Initial provider health check failed");
    }
}

/// `getSystemHealth()` (`GET /api/models/health`).
pub(crate) async fn system_health(state: &AppState) -> Result<Value, Failure> {
    let probes = Probes::new(state).await?;
    let (litellm, ollama, providers) = tokio::join!(
        probes.check_litellm_proxy(),
        probes.check_ollama(),
        probes.check_all_providers(),
    );
    let providers = providers?;
    let statuses: Vec<&str> = [&litellm, &ollama]
        .iter()
        .map(|s| s["status"].as_str().unwrap_or_default())
        .chain(
            providers
                .iter()
                .map(|p| p["status"].as_str().unwrap_or_default()),
        )
        .filter(|s| *s != "not_configured")
        .collect();
    let overall = if statuses.iter().all(|s| *s == "healthy") {
        "healthy"
    } else if statuses.contains(&"healthy") {
        "degraded"
    } else {
        "unhealthy"
    };
    Ok(json!({
        "overall": overall,
        "services": [litellm, ollama],
        "providers": providers,
        "rateLimits": [],
        "circuitBreakers": [],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_executables_on_path() {
        assert!(resolve_executable("sh", "/bin:/usr/bin").is_some());
        assert!(resolve_executable("no-such-binary-xyz", "/bin").is_none());
        assert!(network(CONNECT));
        assert!(!network(TIMED_OUT));
    }

    #[test]
    fn cache_expires() {
        remember("t:k", &json!(1), Duration::from_millis(0));
        assert_eq!(cached("t:k"), None);
        remember("t:k", &json!(2), Duration::from_secs(5));
        assert_eq!(cached("t:k"), Some(json!(2)));
    }
}
