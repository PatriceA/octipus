//! HTTP transport: one [`Provider`] per configured endpoint, whole and
//! streamed completions, error mapping, and [`collect`].

use std::collections::{HashSet, VecDeque};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use octipus_core::classification::parse_retry_after;
use octipus_core::{ClassifiedError, FailoverReason, RawError, RecoveryAction, classify};
use serde_json::{Map, Value};
use tracing::Instrument as _;

use crate::args::parse_tool_call_arguments;
use crate::body::{self, Built, CustomAuth, CustomEndpoint, OllamaOptions, Settings};
use crate::leak::{is_deepseek_template_leak, parse_dsml_tool_calls, strip_json_thinking_leak};
pub use crate::wire::Dialect;
use crate::wire::{self, Decoder, fail};
use crate::{Completion, Request, StreamChunk, ToolCall, ToolCallDelta, Usage};

/// Node's `ANTHROPIC_VERSION`.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Node: 120 s for a whole request; a stream may run longer as long as bytes keep coming.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(2);
/// A reasoning model on the user's own hardware may write for many minutes; an
/// agent turn asks for the whole reply, so a shorter limit cuts it off and asks
/// again. Node gives the vendors' reasoning models as long.
const CUSTOM_REQUEST_TIMEOUT: Duration = Duration::from_mins(30);
/// The default of `ollama.requestTimeout`.
const OLLAMA_REQUEST_TIMEOUT: Duration = Duration::from_mins(5);
/// The largest event read: a provider that never ends one fills the memory.
const EVENT_MAX_BYTES: usize = 64 * 1024 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_mins(3);
/// Node keeps the first 500 characters of an error body.
const ERROR_BODY_CHARS: usize = 500;

/// `OpenAI` models that rejected an extended prompt-cache lifetime: sent
/// without it from then on (Node's `noExtendedRetention`).
static NO_EXTENDED_RETENTION: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
const RETENTION_FIELDS: [&str; 2] = ["prompt_cache_retention", "prompt_cache_options"];

fn has_retention(body: &Value) -> bool {
    RETENTION_FIELDS
        .iter()
        .any(|f| body.get(f).is_some_and(|v| !v.is_null()))
}

fn strip_retention(body: &mut Value) {
    if let Some(o) = body.as_object_mut() {
        for f in RETENTION_FIELDS {
            o.shift_remove(f);
        }
    }
}

/// Node's `isUnsupportedRetentionError`: a 400 naming a cache-lifetime field.
fn unsupported_retention(err: &ClassifiedError) -> bool {
    let lower = err.message.to_lowercase();
    err.status == Some(400)
        && (lower.contains("prompt_cache_retention") || lower.contains("prompt_cache_options"))
}

/// `OpenRouter` models none of whose endpoints take a sampling parameter: sent
/// without them from then on.
static NO_SAMPLING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
const SAMPLING_FIELDS: [&str; 2] = ["temperature", "top_p"];

fn has_sampling(body: &Value) -> bool {
    SAMPLING_FIELDS.iter().any(|f| body.get(f).is_some())
}

fn strip_sampling(body: &mut Value) {
    if let Some(o) = body.as_object_mut() {
        for f in SAMPLING_FIELDS {
            o.shift_remove(f);
        }
    }
}

/// `provider.require_parameters`, set for tools and JSON answers, also rules
/// out every endpoint that lacks a mere sampling parameter.
fn no_endpoint_for_parameters(err: &ClassifiedError) -> bool {
    err.status == Some(404)
        && err
            .message
            .contains("No endpoints found that can handle the requested parameters")
}

/// How Node's client for a wire retries a failed request before answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    /// Plain `fetch`: Anthropic's native stream.
    Never,
    /// `fetchWithRetryAfter`: one retry of a 429 that names a `Retry-After`,
    /// waiting at most 10 s (Anthropic native and Gemini whole calls, Ollama native).
    AfterHeaderOnce,
    /// The `OpenAI` SDK's `maxRetries` (2; the `LiteLLM` provider 1): 408, 409,
    /// 429, 5xx and connection failures, unless `x-should-retry` says otherwise.
    Sdk(u32),
}

/// `MAX_RETRY_AFTER_WAIT_MS` in `http-retry.ts`.
const MAX_RETRY_AFTER_WAIT: Duration = Duration::from_secs(10);

impl Retry {
    fn of(provider: &str, wire: Dialect, stream: bool) -> Self {
        match wire {
            Dialect::Anthropic | Dialect::Gemini if stream => Self::Never,
            Dialect::Anthropic | Dialect::Gemini | Dialect::Ollama => Self::AfterHeaderOnce,
            Dialect::OpenAi if provider == "gemini" && !stream => Self::AfterHeaderOnce,
            Dialect::OpenAi => Self::Sdk(if provider == "litellm" { 1 } else { 2 }),
        }
    }

    const fn retries(self) -> u32 {
        match self {
            Self::Never => 0,
            Self::AfterHeaderOnce => 1,
            Self::Sdk(n) => n,
        }
    }

    /// The wait before retrying `resp`, or `None` to answer with it.
    fn wait(self, resp: &reqwest::Response, done: u32) -> Option<Duration> {
        let status = resp.status().as_u16();
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
        match self {
            Self::Never => None,
            Self::AfterHeaderOnce => (status == 429)
                .then(|| header("retry-after").and_then(retry_after_ms))
                .flatten()
                .map(|ms| Duration::from_millis(ms).min(MAX_RETRY_AFTER_WAIT)),
            Self::Sdk(_) => {
                let retry = match header("x-should-retry") {
                    Some("true") => true,
                    Some("false") => false,
                    _ => matches!(status, 408 | 409 | 429) || status >= 500,
                };
                retry.then(|| {
                    sdk_retry_after(header("retry-after-ms"), header("retry-after"))
                        .unwrap_or_else(|| sdk_backoff(done))
                })
            }
        }
    }
}

/// Milliseconds until an HTTP date (negative when past).
#[allow(clippy::cast_precision_loss)]
fn until_date(text: &str) -> Option<f64> {
    let date = chrono::DateTime::parse_from_rfc2822(text.trim()).ok()?;
    Some((date.timestamp_millis() - chrono::Utc::now().timestamp_millis()) as f64)
}

/// `parseRetryAfterMs`: `Number(header)` seconds, else an HTTP date.
fn retry_after_ms(header: &str) -> Option<u64> {
    if header.is_empty() {
        return None;
    }
    let ms = match crate::js::string_to_number(header).filter(|s| s.is_finite()) {
        Some(s) => s * 1000.0,
        None => until_date(header)?,
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(ms.max(0.0) as u64)
}

/// JavaScript's `parseFloat`: the longest numeric prefix.
fn parse_float(text: &str) -> Option<f64> {
    let t = crate::js::trim(text);
    let end = t
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-')))
        .unwrap_or(t.len());
    (1..=end).rev().find_map(|i| t[..i].parse::<f64>().ok())
}

/// The SDK's wait: `retry-after-ms` (`parseFloat`), else `retry-after`
/// seconds (`parseFloat`) or an HTTP date; used only within 0..=60 s.
fn sdk_retry_after(ms: Option<&str>, after: Option<&str>) -> Option<Duration> {
    let millis = ms
        .filter(|m| !m.is_empty())
        .and_then(parse_float)
        .or_else(|| {
            let a = after.filter(|a| !a.is_empty())?;
            parse_float(a).map(|s| s * 1000.0).or_else(|| until_date(a))
        })?;
    (millis.is_finite() && (0.0..=60_000.0).contains(&millis))
        .then(|| Duration::from_secs_f64(millis / 1000.0))
}

/// `calculateDefaultRetryTimeoutMillis` after `done` retries, without its jitter.
// ponytail: no jitter (the SDK takes up to 25% off); add it when many clients retry in lockstep.
fn sdk_backoff(done: u32) -> Duration {
    Duration::from_secs_f64((0.5 * 2f64.powi(i32::try_from(done).unwrap_or(4))).min(8.0))
}

/// Node's `anthropicNativeMessagesEnabled`.
fn anthropic_native_from_env() -> bool {
    std::env::var("ANTHROPIC_NATIVE_MESSAGES").map_or(true, |v| v != "0" && v != "false")
}

/// A request as it would be sent, the API key replaced by [`REDACTED`] (for
/// diagnostics and the Node differential tests).
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRequest {
    pub url: String,
    /// Every header but `content-type`, in the order they are sent.
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// What a [`PreparedRequest`] shows in place of the API key.
pub const REDACTED: &str = "<redacted>";

/// Set `name` to `value`, replacing an entry of exactly that name (a
/// JavaScript object key) in place.
fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    match headers.iter_mut().find(|(k, _)| k == name) {
        Some(entry) => entry.1 = value,
        None => headers.push((name.to_owned(), value)),
    }
}

/// `appendQuery`: parameters added with `?` or `&`, both sides URI-encoded.
fn append_query(url: &mut String, params: &[(String, String)]) {
    for (i, (k, v)) in params.iter().enumerate() {
        let sep = if i == 0 && !url.contains('?') {
            '?'
        } else {
            '&'
        };
        url.push(sep);
        url.push_str(&crate::js::encode_uri_component(k));
        url.push('=');
        url.push_str(&crate::js::encode_uri_component(v));
    }
}

/// Node's `isUnsupportedStreamUsageError`: a 400 whose message or structured
/// `error` object names the streaming-usage field.
fn unsupported_stream_usage(status: u16, message: &str, error: Option<&Value>) -> bool {
    let detail = match error.filter(|e| !e.is_null()) {
        Some(e) => format!("{message} {}", crate::js::stringify(e)),
        None => message.to_owned(),
    }
    .to_lowercase();
    status == 400 && (detail.contains("stream_options") || detail.contains("include_usage"))
}

/// A failed send: the classified error, and whether it rejected the
/// streaming-usage request (decided on the raw body, before classification).
struct Failed {
    err: ClassifiedError,
    stream_usage: bool,
}

impl From<ClassifiedError> for Failed {
    fn from(err: ClassifiedError) -> Self {
        Self {
            err,
            stream_usage: false,
        }
    }
}

impl From<Failed> for ClassifiedError {
    fn from(f: Failed) -> Self {
        f.err
    }
}

/// One model endpoint. Holds its API key, so it deliberately has no `Debug`.
#[allow(missing_debug_implementations)]
#[derive(Clone)]
pub struct Provider {
    name: String,
    dialect: Dialect,
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
    request_timeout: Duration,
    idle_timeout: Duration,
    settings: Settings,
}

/// Where Google's OpenAI-compatible endpoint is under its host.
pub const GEMINI_COMPAT_PATH: &str = "/v1beta/openai";

impl Provider {
    /// Dialect and default base URL of a first-party provider, by its Node name.
    /// The CLI providers, `local-*`, `voyage`, `vertex` and `typesafe` are not
    /// plain chat endpoints and are not listed.
    #[must_use]
    pub fn preset(name: &str) -> Option<(Dialect, &'static str)> {
        Some(match name {
            "openai" => (Dialect::OpenAi, "https://api.openai.com/v1"),
            "gemini" => (
                Dialect::OpenAi,
                "https://generativelanguage.googleapis.com/v1beta/openai",
            ),
            "deepseek" => (Dialect::OpenAi, "https://api.deepseek.com/v1"),
            "mistral" => (Dialect::OpenAi, "https://api.mistral.ai/v1"),
            "grok" => (Dialect::OpenAi, "https://api.x.ai/v1"),
            "openrouter" => (Dialect::OpenAi, "https://openrouter.ai/api/v1"),
            "moonshot" => (Dialect::OpenAi, "https://api.moonshot.ai/v1"),
            "zai" => (Dialect::OpenAi, "https://api.z.ai/api/paas/v4"),
            "meta" => (Dialect::OpenAi, "https://api.meta.ai/v1"),
            "anthropic" => (Dialect::Anthropic, "https://api.anthropic.com/v1"),
            "ollama" => (Dialect::Ollama, "http://localhost:11434"),
            _ => return None,
        })
    }

    /// A provider named `name` (the failover `providerHint`) at `base_url`.
    ///
    /// # Errors
    /// The HTTP client cannot be built (TLS backend failed to initialise).
    pub fn new(
        name: impl Into<String>,
        dialect: Dialect,
        base_url: impl Into<String>,
        api_key: Option<String>,
    ) -> Result<Self, ClassifiedError> {
        let name = name.into();
        let request_timeout = match name.as_str() {
            "custom-openai" => CUSTOM_REQUEST_TIMEOUT,
            "ollama" => OLLAMA_REQUEST_TIMEOUT,
            _ => REQUEST_TIMEOUT,
        };
        let base_url = base_url.into();
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .redirect(same_origin_redirects());
        if name == "custom-openai"
            && reqwest::Url::parse(&base_url).is_ok_and(|url| url.host_str() == Some("127.0.0.1"))
        {
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|e| transport(e, &name))?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            name,
            dialect,
            api_key: api_key.filter(|k| !k.is_empty()),
            http,
            request_timeout,
            idle_timeout: IDLE_TIMEOUT,
            settings: Settings {
                ollama: OllamaOptions::default(),
                anthropic_native: anthropic_native_from_env(),
                custom: None,
            },
        })
    }

    /// Set the transport for a personal endpoint to use the addresses vetted by the caller.
    /// IP-literal endpoints pass an empty address list and connect directly.
    ///
    /// # Errors
    /// The HTTP client cannot be constructed.
    pub fn with_pinned_transport(
        mut self,
        host: &str,
        addresses: &[std::net::IpAddr],
    ) -> Result<Self, ClassifiedError> {
        let sockets: Vec<_> = addresses
            .iter()
            .map(|&address| std::net::SocketAddr::new(address, 0))
            .collect();
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        if !sockets.is_empty() {
            builder = builder.resolve_to_addrs(host, &sockets);
        }
        self.http = builder.build().map_err(|e| transport(e, &self.name))?;
        Ok(self)
    }

    /// Ollama's keep-alive and pinned context window (Node's `config.ollama`).
    #[must_use]
    pub fn with_ollama(mut self, options: OllamaOptions) -> Self {
        self.settings.ollama = options;
        self
    }

    /// Native Anthropic Messages (default, from `ANTHROPIC_NATIVE_MESSAGES`)
    /// or the OpenAI-compatible fallback; applies to the `anthropic` provider.
    #[must_use]
    pub const fn with_anthropic_native(mut self, native: bool) -> Self {
        self.settings.anthropic_native = native;
        self
    }

    /// A custom-provider row (`custom-openai`, `custom-anthropic`,
    /// `custom-gemini`): the base URL is the row's endpoint, and `custom`
    /// carries its auth placement, path override and extra headers. An
    /// `OpenAI`-compatible endpoint may be given with its `/v1`, as those servers
    /// print it, or without.
    #[must_use]
    pub fn with_custom(mut self, mut custom: CustomEndpoint) -> Self {
        if self.dialect == Dialect::OpenAi
            && custom.path_override.is_none()
            && self.base_url.ends_with("/v1")
        {
            custom.path_override = Some("/chat/completions".into());
        }
        self.settings.custom = Some(custom);
        self
    }

    fn build(&self, req: &Request, stream: bool) -> Result<Built, ClassifiedError> {
        body::build(&self.name, self.dialect, req, stream, &self.settings)
    }

    /// The custom-row settings in effect: native Gemini is only spoken by
    /// `custom-gemini`, so it defaults to bearer auth without a row.
    fn custom(&self) -> Option<CustomEndpoint> {
        self.settings
            .custom
            .clone()
            .or_else(|| (self.dialect == Dialect::Gemini).then(CustomEndpoint::default))
    }

    /// The URL and headers (`content-type` aside) of `built`, the credential
    /// placed as Node's client of the provider places it.
    fn target(&self, built: &Built) -> Result<(String, Vec<(String, String)>), ClassifiedError> {
        let mut headers = Vec::new();
        let mut query = Vec::new();
        if let Some(custom) = self.custom() {
            // `BaseCustomProvider.buildHeaders`: extra headers, then the credential.
            let key = self.api_key.clone().unwrap_or_default();
            for (k, v) in &custom.extra_headers {
                set_header(&mut headers, k, v.clone());
            }
            match &custom.auth {
                CustomAuth::Bearer if key.is_empty() && self.name == "custom-openai" => {}
                CustomAuth::Bearer => {
                    set_header(&mut headers, "Authorization", format!("Bearer {key}"));
                }
                CustomAuth::Header(Some(name)) => set_header(&mut headers, name, key.clone()),
                CustomAuth::Query(Some(name)) => query.push((name.clone(), key.clone())),
                CustomAuth::Header(None) => {
                    return Err(fail(
                        "Custom provider: auth.type='header' requires auth.headerName",
                        &self.name,
                    ));
                }
                CustomAuth::Query(None) => {
                    return Err(fail(
                        "Custom provider: auth.type='query' requires auth.paramName",
                        &self.name,
                    ));
                }
            }
            match built.wire {
                Dialect::Anthropic => {
                    if !headers.iter().any(|(k, _)| k == "anthropic-version") {
                        headers.push(("anthropic-version".into(), ANTHROPIC_VERSION.into()));
                    }
                    // Messages authenticates with `x-api-key`; a bearer token alone is rejected.
                    if !headers.iter().any(|(k, _)| k == "x-api-key") {
                        headers.push(("x-api-key".into(), key));
                    }
                }
                // The `OpenAI` SDK still sends its placeholder key `unused`
                // when the credential travels in a header or the query.
                Dialect::OpenAi
                    if custom.auth != CustomAuth::Bearer
                        && !headers
                            .iter()
                            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")) =>
                {
                    headers.push(("Authorization".into(), "Bearer unused".into()));
                }
                _ => {}
            }
        } else {
            let key = self.api_key.as_deref().or_else(|| {
                // Node's Ollama `/v1` client authenticates with the placeholder key `ollama`.
                (self.dialect == Dialect::Ollama && built.wire == Dialect::OpenAi)
                    .then_some("ollama")
            });
            if let Some(key) = key {
                headers.push(match built.wire {
                    Dialect::Anthropic => ("x-api-key".into(), key.to_owned()),
                    // The `gemini` provider's native endpoint.
                    Dialect::Gemini => ("x-goog-api-key".into(), key.to_owned()),
                    _ => ("Authorization".into(), format!("Bearer {key}")),
                });
            }
            if built.wire == Dialect::Anthropic {
                headers.push(("anthropic-version".into(), ANTHROPIC_VERSION.into()));
            }
        }
        for (name, value) in &built.headers {
            set_header(&mut headers, name, value.clone());
        }
        query.extend(
            built
                .query
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone())),
        );
        let base = built.base.as_deref().unwrap_or(&self.base_url);
        // The native endpoint is beside the compatible one the row names.
        let base = if self.dialect == Dialect::OpenAi && built.wire == Dialect::Gemini {
            base.trim_end_matches('/')
                .trim_end_matches(GEMINI_COMPAT_PATH)
        } else {
            base
        };
        let mut url = format!("{base}{}", built.path);
        append_query(&mut url, &query);
        Ok((url, headers))
    }

    /// The URL, extra headers and JSON body `req` would be sent with.
    ///
    /// # Errors
    /// The request cannot be built (an Ollama prompt over the pinned context window).
    pub fn prepare(&self, req: &Request, stream: bool) -> Result<PreparedRequest, ClassifiedError> {
        let built = self.build(req, stream)?;
        let (url, headers) = self.target(&built)?;
        let redact = |text: &str| match self.api_key.as_deref() {
            Some(key) => text
                .replace(&crate::js::encode_uri_component(key), REDACTED)
                .replace(key, REDACTED),
            None => text.to_owned(),
        };
        Ok(PreparedRequest {
            url: redact(&url),
            headers: headers
                .iter()
                .map(|(k, v)| (k.clone(), redact(v)))
                .collect(),
            body: built.body,
        })
    }

    /// Override the whole-request timeout and the per-chunk stream idle timeout.
    #[must_use]
    pub const fn with_timeouts(mut self, request: Duration, idle: Duration) -> Self {
        self.request_timeout = request;
        self.idle_timeout = idle;
        self
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn dialect(&self) -> Dialect {
        self.dialect
    }

    async fn send(&self, built: &Built, stream: bool) -> Result<reqwest::Response, Failed> {
        let (url, headers) = self.target(built)?;
        // Node sends `JSON.stringify(body)`: the same bytes, not serde's.
        let mut rb = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(crate::js::stringify(&built.body));
        if !stream {
            rb = rb.timeout(self.request_timeout);
        }
        for (name, value) in &headers {
            rb = rb.header(name.as_str(), value.as_str());
        }
        // Retry as Node's client of the wire does before answering
        // (`fetchWithRetryAfter`, the `OpenAI` SDK's `maxRetries`).
        let policy = Retry::of(&self.name, built.wire, stream);
        let answer = async {
            let mut left = policy.retries();
            loop {
                // The body is bytes, so the builder always clones.
                let attempt = rb
                    .try_clone()
                    .ok_or_else(|| fail("request body cannot be resent", &self.name))?;
                let resp = match attempt.send().await {
                    Ok(resp) => resp,
                    Err(e) if left > 0 && matches!(policy, Retry::Sdk(_)) => {
                        // `without_url`: a query-auth key must not reach the log.
                        tracing::debug!(provider = %self.name, error = %e.without_url(), "connection failed; retrying");
                        tokio::time::sleep(sdk_backoff(policy.retries() - left)).await;
                        left -= 1;
                        continue;
                    }
                    Err(e) => return Err(transport(e, &self.name).into()),
                };
                if resp.status().is_success() {
                    return Ok(resp);
                }
                if left > 0
                    && let Some(wait) = policy.wait(&resp, policy.retries() - left)
                {
                    tracing::warn!(provider = %self.name, wait_ms = wait.as_millis(), status = resp.status().as_u16(), "retrying provider request");
                    drop(resp);
                    tokio::time::sleep(wait).await;
                    left -= 1;
                    continue;
                }
                return Err(self.http_error(resp, built.wire, stream).await);
            }
        };
        if !stream {
            // reqwest's per-request timeout already covers headers and body.
            return answer.await;
        }
        // A stream has no whole-request timeout, but headers and an error body
        // must still arrive within it; the idle timeout takes over afterwards.
        tokio::time::timeout(self.request_timeout, answer)
            .await
            .unwrap_or_else(|_| {
                Err(Failed::from(classify(
                    &RawError {
                        message: format!(
                            "Request timed out after {}s",
                            self.request_timeout.as_secs()
                        ),
                        code: "ETIMEDOUT".to_owned(),
                        ..RawError::default()
                    },
                    Some(&self.name),
                )))
            })
    }

    /// A non-2xx answer, worded like the Node client of the dialect (the
    /// `OpenAI` SDK's `"{status} {error.message}"`, the raw body otherwise).
    async fn http_error(&self, resp: reqwest::Response, wire: Dialect, stream: bool) -> Failed {
        let status = resp.status().as_u16();
        let retry_after_ms = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
        let text = resp.text().await.unwrap_or_default();
        let json = serde_json::from_str::<Value>(&text).ok();
        let err = json.as_ref().map(|j| &j["error"]);
        let code = err
            .and_then(|e| e["code"].as_str())
            .unwrap_or_default()
            .to_owned();
        let sdk = || match err.and_then(|e| e["message"].as_str()) {
            Some(m) => format!("{status} {m}"),
            None if text.is_empty() => format!("{status} status code (no body)"),
            None => format!("{status} {text}"),
        };
        let message = match wire {
            // `GeminiProvider.complete` fetches directly: `error.message` without the status.
            Dialect::OpenAi if self.name == "gemini" && !stream => match &json {
                Some(parsed) => {
                    let obj = match parsed {
                        Value::Array(a) => a.first().unwrap_or(&Value::Null),
                        other => other,
                    };
                    obj["error"]["message"]
                        .as_str()
                        .filter(|m| !m.is_empty())
                        .map_or_else(|| format!("Gemini API error ({status})"), str::to_owned)
                }
                None if text.is_empty() => format!("Gemini API error ({status})"),
                None => text[..crate::js::utf16_to_byte(&text, 300)].to_owned(),
            },
            // `OpenRouterProvider.complete` rewords a rate limit and an empty balance.
            Dialect::OpenAi
                if self.name == "openrouter" && !stream && matches!(status, 402 | 429) =>
            {
                let raw = err
                    .and_then(|e| {
                        [&e["metadata"]["raw"], &e["message"]]
                            .into_iter()
                            .find_map(|v| v.as_str().filter(|m| !m.is_empty()))
                    })
                    .map_or_else(sdk, str::to_owned);
                if status == 429 {
                    let upstream = err
                        .and_then(|e| e["metadata"]["provider_name"].as_str())
                        .filter(|p| !p.is_empty())
                        .map(|p| format!(" (upstream: {p})"))
                        .unwrap_or_default();
                    format!("OpenRouter rate limit{upstream}: {raw}")
                } else {
                    format!(
                        "OpenRouter credit exhausted: {raw}. Add credits at https://openrouter.ai/settings/credits"
                    )
                }
            }
            Dialect::OpenAi => sdk(),
            // The custom providers' `extractErrorMessage`, else `HTTP {status}`.
            Dialect::Gemini | Dialect::Anthropic if self.name != "anthropic" => Some(
                crate::gemini_native::error_message(&text, wire == Dialect::Gemini),
            )
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| format!("HTTP {status}")),
            Dialect::Anthropic | Dialect::Gemini | Dialect::Ollama => {
                let head: String = text.chars().take(ERROR_BODY_CHARS).collect();
                if !head.is_empty() {
                    head
                } else if wire == Dialect::Ollama {
                    "Ollama native API error".to_owned()
                } else {
                    format!("HTTP {status}")
                }
            }
        };
        Failed {
            stream_usage: unsupported_stream_usage(status, &message, err),
            err: classify(
                &RawError {
                    message,
                    code,
                    status: Some(status),
                    retry_after_ms,
                },
                Some(&self.name),
            ),
        }
    }

    /// Send a built request; an `openai` request whose model rejects an
    /// extended cache lifetime is retried once without it (Node's
    /// `createWithRetentionFallback`), an `openrouter` one no endpoint takes
    /// with its sampling parameters once without those.
    async fn send_built(
        &self,
        mut built: Built,
        model: &str,
        stream: bool,
    ) -> Result<(Built, reqwest::Response), ClassifiedError> {
        let retention = self.name == "openai" && has_retention(&built.body);
        if retention
            && NO_EXTENDED_RETENTION
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(model)
        {
            strip_retention(&mut built.body);
        }
        let sampling = self.name == "openrouter" && has_sampling(&built.body);
        if sampling
            && NO_SAMPLING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(model)
        {
            strip_sampling(&mut built.body);
        }
        match self.send(&built, stream).await {
            // `CustomOpenAICompatProvider.stream`: retried once without the usage request.
            Err(f)
                if stream
                    && self.name == "custom-openai"
                    && built.body.get("stream_options").is_some()
                    && f.stream_usage =>
            {
                tracing::warn!(provider = %self.name, "upstream rejected stream usage; retrying without stream_options");
                if let Some(o) = built.body.as_object_mut() {
                    o.shift_remove("stream_options");
                }
                let resp = self.send(&built, stream).await?;
                Ok((built, resp))
            }
            Err(f) if retention && has_retention(&built.body) && unsupported_retention(&f.err) => {
                NO_EXTENDED_RETENTION
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(model.to_owned());
                strip_retention(&mut built.body);
                let resp = self.send(&built, stream).await?;
                Ok((built, resp))
            }
            Err(f)
                if sampling && has_sampling(&built.body) && no_endpoint_for_parameters(&f.err) =>
            {
                strip_sampling(&mut built.body);
                // Still refused: another parameter is the cause, nothing is learned.
                let resp = self.send(&built, stream).await?;
                tracing::warn!(
                    model,
                    "no OpenRouter endpoint takes temperature or top_p; sent without them"
                );
                NO_SAMPLING
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(model.to_owned());
                Ok((built, resp))
            }
            other => other
                .map(|resp| (built, resp))
                .map_err(ClassifiedError::from),
        }
    }

    /// One whole completion.
    ///
    /// # Errors
    /// Transport failure, non-2xx answer, unparsable body or tool arguments,
    /// each classified.
    pub async fn complete(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let span = octipus_core::telemetry::chat(&self.name, &req.model, false, None);
        let out = self.complete_once(req).instrument(span.clone()).await;
        match &out {
            Ok(c) => record_usage(&span, Some(&c.model), &c.usage),
            Err(_) => octipus_core::telemetry::fail(&span, "ClassifiedError"),
        }
        out
    }

    async fn complete_once(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let start = Instant::now();
        let (built, resp) = self
            .send_built(self.build(req, false)?, &req.model, false)
            .await?;
        let text = resp.text().await.map_err(|e| transport(e, &self.name))?;
        let data: Value = serde_json::from_str(&text)
            .map_err(|e| fail(format!("Provider returned invalid JSON: {e}"), &self.name))?;
        wire::completion(built.wire, &self.name, req, &data, elapsed_ms(start)).map(js_arguments)
    }

    /// A streamed completion; read it with [`ChunkStream::next`] or [`collect`].
    ///
    /// # Errors
    /// Transport failure or non-2xx answer before the first byte, classified.
    pub async fn stream(&self, req: &Request) -> Result<ChunkStream, ClassifiedError> {
        let span = octipus_core::telemetry::chat(&self.name, &req.model, true, None);
        match self.stream_once(req).instrument(span.clone()).await {
            Ok(mut stream) => {
                stream.span = Some(span);
                Ok(stream)
            }
            Err(e) => {
                octipus_core::telemetry::fail(&span, "ClassifiedError");
                Err(e)
            }
        }
    }

    async fn stream_once(&self, req: &Request) -> Result<ChunkStream, ClassifiedError> {
        if self.dialect == Dialect::Ollama && body::ollama_native_requested(req) {
            // Node answers a native-mode stream with one whole native call.
            let c = self.complete_once(req).await?;
            return Ok(ChunkStream::replay(&self.name, replay_chunks(c)));
        }
        let (built, response) = self
            .send_built(self.build(req, true)?, &req.model, true)
            .await?;
        Ok(ChunkStream {
            provider: self.name.clone(),
            sse: built.wire != Dialect::Ollama,
            // Node's Anthropic parser joins `data:` lines without a separator; SSE (OpenAI SDK) with `\n`.
            data_sep: if built.wire == Dialect::Anthropic {
                ""
            } else {
                "\n"
            },
            decoder: Decoder::new(built.wire, &self.name, req),
            response: Some(response),
            idle: self.idle_timeout,
            buf: Vec::new(),
            scanned: 0,
            pending: VecDeque::new(),
            ended: false,
            meter: None,
            span: None,
            model_seen: false,
        })
    }
}

/// A model call's answer on its `chat` span.
fn record_usage(span: &tracing::Span, model: Option<&str>, usage: &Usage) {
    octipus_core::telemetry::record_chat_usage(
        span,
        &octipus_core::telemetry::ChatUsage {
            response_model: model.filter(|m| !m.is_empty()),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            estimated: !usage.available,
        },
    );
}

/// The chunks Node's Ollama provider yields for a whole native answer.
fn replay_chunks(c: Completion) -> Vec<StreamChunk> {
    let mut out = Vec::new();
    if !c.content.is_empty() {
        out.push(StreamChunk {
            content: Some(c.content),
            ..StreamChunk::default()
        });
    }
    for tc in c.tool_calls {
        let arguments = tc
            .arguments
            .as_str()
            .map_or_else(|| crate::js::arguments_text(&tc.arguments), str::to_owned);
        out.push(StreamChunk {
            tool_call_delta: Some(ToolCallDelta {
                id: tc.id,
                name: Some(tc.name),
                arguments: Some(arguments),
            }),
            ..StreamChunk::default()
        });
    }
    out.push(StreamChunk {
        finish_reason: Some(c.finish_reason),
        usage: Some(c.usage),
        model: Some(c.model),
        request_id: c.request_id,
        ..StreamChunk::default()
    });
    out
}

/// Follow redirects only within the origin of the request: the API key rides
/// in `x-api-key` / `Authorization`, and reqwest strips only the latter when a
/// redirect leaves the host. A cross-origin redirect stops and surfaces as the
/// 3xx error.
pub(crate) fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == attempt.url().origin());
        if !same {
            attempt.stop()
        } else if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else {
            attempt.follow()
        }
    })
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// A transport failure with the OS-level code Node's classification keys on.
/// The URL is dropped: with query auth it carries the API key.
fn transport(err: reqwest::Error, provider: &str) -> ClassifiedError {
    let err = err.without_url();
    let mut chain = vec![err.to_string()];
    let mut code = "";
    let mut source = std::error::Error::source(&err);
    while let Some(e) = source {
        let text = e.to_string();
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            code = match io.kind() {
                std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted => {
                    "ECONNRESET"
                }
                std::io::ErrorKind::TimedOut => "ETIMEDOUT",
                // Closed in the middle of the answer.
                std::io::ErrorKind::UnexpectedEof => "UND_ERR_SOCKET",
                _ => code,
            };
        }
        if code.is_empty() && text.contains("connection closed before message completed") {
            code = "UND_ERR_SOCKET";
        }
        if code.is_empty() && text.contains("dns error") {
            code = if text.contains("Temporary failure") {
                "EAI_AGAIN"
            } else {
                "ENOTFOUND"
            };
        }
        chain.push(text);
        source = e.source();
    }
    if code.is_empty() && err.is_timeout() {
        code = "ETIMEDOUT";
    }
    chain.dedup();
    classify(
        &RawError {
            message: chain.join(": "),
            code: code.to_owned(),
            ..RawError::default()
        },
        Some(provider),
    )
}

/// A streamed completion, read chunk by chunk.
#[allow(missing_debug_implementations)]
pub struct ChunkStream {
    provider: String,
    sse: bool,
    data_sep: &'static str,
    decoder: Decoder,
    /// `None` for a replayed stream (all chunks already pending).
    response: Option<reqwest::Response>,
    idle: Duration,
    buf: Vec<u8>,
    /// How much of `buf` is known to hold no whole event.
    scanned: usize,
    pending: VecDeque<StreamChunk>,
    ended: bool,
    /// The router's accounting, settled when the stream ends, fails or is dropped.
    meter: Option<crate::failover::Meter>,
    /// The call's `chat` span, ended when the stream is dropped.
    span: Option<tracing::Span>,
    /// The answering model is recorded once, from the first chunk naming it.
    model_seen: bool,
}

impl ChunkStream {
    /// A finished stream of `chunks` (Node yields these from a whole answer;
    /// tests feed [`collect`] with it).
    #[must_use]
    pub fn replay(provider: &str, chunks: Vec<StreamChunk>) -> Self {
        Self {
            provider: provider.to_owned(),
            sse: false,
            data_sep: "",
            decoder: Decoder::new(Dialect::Ollama, provider, &Request::default()),
            response: None,
            idle: IDLE_TIMEOUT,
            buf: Vec::new(),
            scanned: 0,
            pending: chunks.into(),
            ended: true,
            meter: None,
            span: None,
            model_seen: false,
        }
    }

    pub(crate) fn metered(mut self, meter: crate::failover::Meter) -> Self {
        self.meter = Some(meter);
        self
    }

    /// The next chunk; `None` once the stream ended. After an error the stream
    /// is over. A body that stops without its terminal marker simply ends, as
    /// in Node: what arrived is what the caller gets.
    pub async fn next(&mut self) -> Option<Result<StreamChunk, ClassifiedError>> {
        let item = self.read().await;
        if let Some(span) = &self.span {
            match &item {
                Some(Ok(chunk)) => {
                    if let Some(model) = chunk.model.as_deref().filter(|_| !self.model_seen) {
                        self.model_seen = true;
                        span.record("gen_ai.response.model", model);
                    }
                    if let Some(usage) = &chunk.usage {
                        record_usage(span, None, usage);
                    }
                }
                Some(Err(_)) => octipus_core::telemetry::fail(span, "ClassifiedError"),
                None => {}
            }
        }
        match &item {
            Some(Ok(chunk)) => {
                if let Some(meter) = self.meter.as_mut() {
                    meter.see(chunk);
                }
            }
            Some(Err(e)) => {
                if let Some(meter) = self.meter.take() {
                    meter.failed(e);
                }
            }
            None => {
                if let Some(meter) = self.meter.take() {
                    meter.succeeded();
                }
            }
        }
        item
    }

    async fn read(&mut self) -> Option<Result<StreamChunk, ClassifiedError>> {
        loop {
            if let Some(chunk) = self.pending.pop_front() {
                return Some(Ok(chunk));
            }
            if self.ended {
                return None;
            }
            if let Some(frame) = self.take_frame() {
                if let Err(e) = self.decode(&frame) {
                    return Some(Err(self.end_with(e)));
                }
                if self.decoder.done() {
                    self.finish();
                }
                continue;
            }
            let Some(response) = self.response.as_mut() else {
                self.ended = true;
                continue;
            };
            match tokio::time::timeout(self.idle, response.chunk()).await {
                Ok(Ok(Some(bytes))) => {
                    self.buf.extend(bytes.iter().filter(|&&b| b != b'\r'));
                    if self.buf.len() > EVENT_MAX_BYTES {
                        let e = fail(
                            format!("Stream event larger than {} MB", EVENT_MAX_BYTES >> 20),
                            &self.provider,
                        );
                        return Some(Err(self.end_with(e)));
                    }
                }
                Ok(Ok(None)) => {
                    let rest = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
                    if let Err(e) = self.decode(&rest) {
                        return Some(Err(self.end_with(e)));
                    }
                    self.finish();
                }
                Ok(Err(e)) => return Some(Err(self.end_with(transport(e, &self.provider)))),
                Err(_) => {
                    let e = fail(
                        format!("Stream idle timeout: no data for {}s", self.idle.as_secs()),
                        &self.provider,
                    );
                    return Some(Err(self.end_with(e)));
                }
            }
        }
    }

    fn end_with(&mut self, err: ClassifiedError) -> ClassifiedError {
        self.ended = true;
        self.pending.clear();
        err
    }

    fn finish(&mut self) {
        self.ended = true;
        self.pending.extend(self.decoder.finish());
    }

    /// The next complete SSE event or NDJSON line in the buffer.
    fn take_frame(&mut self) -> Option<String> {
        let sep: &[u8] = if self.sse { b"\n\n" } else { b"\n" };
        let from = self.scanned;
        let found = self.buf[from..].windows(sep.len()).position(|w| w == sep);
        let Some(at) = found.map(|at| from + at) else {
            self.scanned = (self.buf.len() + 1).saturating_sub(sep.len()).max(from);
            return None;
        };
        self.scanned = 0;
        let frame: Vec<u8> = self.buf.drain(..at + sep.len()).take(at).collect();
        Some(String::from_utf8_lossy(&frame).into_owned())
    }

    fn decode(&mut self, frame: &str) -> Result<(), ClassifiedError> {
        let payload = if self.sse {
            sse_data(frame, self.data_sep)
        } else {
            frame.to_owned()
        };
        if payload.trim().is_empty() {
            return Ok(());
        }
        let chunks = self.decoder.event(&payload, &self.provider)?;
        self.pending.extend(chunks);
        Ok(())
    }
}

/// The `data:` payload of one SSE event: one optional leading space stripped per line.
fn sse_data(event: &str, sep: &str) -> String {
    event
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|l| l.strip_prefix(' ').unwrap_or(l))
        .collect::<Vec<_>>()
        .join(sep)
}

/// Drain a stream into the [`Completion`] `complete` would return (Node's
/// `collectStream`): text concatenated, tool calls assembled from fragments
/// and their arguments parsed, last usage/model/finish reason kept, reasoning
/// concatenated,
/// `provider_raw` shallow-merged. Then, like Node: a JSON thinking leak is
/// stripped (unless JSON mode was asked for), and with no tool calls a
/// `DeepSeek` template leak in the text is recovered as calls or fails
/// `TOOL_CALL_INVALID`. `on_delta` sees each text fragment as it arrives.
///
/// # Errors
/// The stream failed, an assembled tool call's arguments are not JSON, or an
/// unrecoverable template leak.
pub async fn collect(
    stream: &mut ChunkStream,
    req: &Request,
    mut on_delta: impl FnMut(&str),
) -> Result<Completion, ClassifiedError> {
    let start = Instant::now();
    let mut content = String::new();
    let mut finish_reason = None;
    let mut usage = Usage::default();
    let mut model = req.model.clone();
    let mut request_id = None;
    let mut reasoning_content = None;
    let mut provider_raw: Option<Map<String, Value>> = None;
    // (key, name, arguments) in first-seen order. Fragments without an id go to
    // a new call when they carry a name, else to the most recent call.
    let mut calls: Vec<(String, String, String)> = Vec::new();
    let mut last_key: Option<String> = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if let Some(text) = chunk.content.filter(|t| !t.is_empty()) {
            on_delta(&text);
            content.push_str(&text);
        }
        if let Some(d) = chunk.tool_call_delta {
            let key = if d.id.is_empty() {
                match (d.name.as_deref().filter(|n| !n.is_empty()), &last_key) {
                    (None, Some(last)) => last.clone(),
                    _ => format!("call_{}", calls.len()),
                }
            } else {
                d.id
            };
            let i = calls
                .iter()
                .position(|(k, _, _)| *k == key)
                .unwrap_or_else(|| {
                    calls.push((key.clone(), String::new(), String::new()));
                    calls.len() - 1
                });
            if let Some(name) = d.name.filter(|n| !n.is_empty()) {
                calls[i].1 = name;
            }
            if let Some(args) = d.arguments {
                calls[i].2.push_str(&args);
            }
            last_key = Some(key);
        }
        if let Some(u) = chunk.usage {
            usage = u;
        }
        if let Some(m) = chunk.model.filter(|m| !m.is_empty()) {
            model = m;
        }
        if let Some(id) = chunk.request_id.filter(|id| !id.is_empty()) {
            request_id = Some(id);
        }
        if let Some(reason) = chunk.finish_reason.filter(|r| !r.is_empty()) {
            finish_reason = Some(reason);
        }
        // Node keeps only the last reasoning chunk, which truncates Ollama's
        // per-delta thinking to its final piece (known issue 14). Concatenated
        // here; the providers that report reasoning once send one chunk.
        if let Some(r) = chunk.reasoning_content.filter(|r| !r.is_empty()) {
            reasoning_content
                .get_or_insert_with(String::new)
                .push_str(&r);
        }
        if let Some(raw) = chunk.provider_raw {
            provider_raw.get_or_insert_with(Map::new).extend(raw);
        }
    }
    if req.response_type() != Some("json_object") {
        content = strip_json_thinking_leak(&content);
    }
    let result = Completion {
        content,
        tool_calls: Vec::new(),
        finish_reason: finish_reason.unwrap_or_else(|| "stop".into()),
        usage,
        model,
        request_id,
        latency_ms: elapsed_ms(start),
        reasoning_content,
        provider_raw,
    };
    finish_collected(result, calls, &stream.provider).map(js_arguments)
}

/// Tool-call arguments hold the values Node's `JSON.parse` gives (`1.0` is
/// the integer `1`), so tools and replays see what Node's would.
fn js_arguments(mut c: Completion) -> Completion {
    for tc in &mut c.tool_calls {
        tc.arguments = crate::js::normalize(std::mem::take(&mut tc.arguments));
    }
    c
}

/// The end of Node's `collectStream`: parse assembled calls, or recover a
/// `DeepSeek` template leak from the text when there are none.
fn finish_collected(
    mut result: Completion,
    calls: Vec<(String, String, String)>,
    provider: &str,
) -> Result<Completion, ClassifiedError> {
    if !calls.is_empty() {
        result.tool_calls = calls
            .into_iter()
            .map(|(id, name, args)| {
                let arguments = parse_tool_call_arguments(&args, &name, provider)?;
                Ok(ToolCall {
                    id,
                    name,
                    arguments,
                })
            })
            .collect::<Result<_, ClassifiedError>>()?;
        return Ok(result);
    }
    if is_deepseek_template_leak(&result.content) {
        let recovered = parse_dsml_tool_calls(&result.content);
        if recovered.is_empty() {
            return Err(ClassifiedError::new(
                FailoverReason::ToolCallInvalid,
                RecoveryAction::RetryNow,
                "DeepSeek chat-template leak in streamed content, unrecoverable",
            )
            .with_provider(provider));
        }
        result.tool_calls = recovered;
        result.content = String::new();
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::sse_data;

    /// A double from 2^53 up may be rounded already. As a whole number it would
    /// look exact, whichever way the provider sends its calls.
    #[tokio::test]
    async fn a_large_double_of_a_call_stays_one_from_every_provider() {
        use super::{Completion, Decoder, Dialect, Request, ToolCall, replay_chunks};
        use serde_json::{Value, json};

        let args: Value = serde_json::from_str(r#"{"id":9007199254740993.0,"n":1.0}"#).unwrap();
        let leak = concat!(
            r#"<｜DSML｜function_calls><｜DSML｜invoke name="n">"#,
            r#"<｜DSML｜parameter name="id" string="false">9007199254740993.0</｜DSML｜parameter>"#,
            r#"<｜DSML｜parameter name="n" string="false">1.0</｜DSML｜parameter>"#,
            "</｜DSML｜invoke></｜DSML｜function_calls>",
        );
        let v3 = "<｜tool▁calls▁begin｜><｜tool▁call▁begin｜>function<｜tool▁sep｜>n\n```json\n\
                  {\"id\":9007199254740993.0,\"n\":1.0}\n```<｜tool▁call▁end｜>";
        let call = json!({"name": "n", "arguments": args});
        let mut cases: Vec<_> = [
            (
                Dialect::Ollama,
                "ollama",
                json!({"message": {"tool_calls": [{"function": call}]}, "done": true}),
            ),
            (
                Dialect::Gemini,
                "gemini",
                json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "n", "args": args}}]}}]}),
            ),
            (
                Dialect::OpenAi,
                "deepseek",
                json!({"choices": [{"delta": {"content": leak}, "finish_reason": "stop"}]}),
            ),
            (
                Dialect::OpenAi,
                "deepseek",
                json!({"choices": [{"delta": {"content": v3}, "finish_reason": "stop"}]}),
            ),
        ]
        .into_iter()
        .map(|(dialect, name, event)| {
            let mut decoder = Decoder::new(dialect, name, &Request::default());
            let mut chunks = decoder.event(&event.to_string(), name).unwrap();
            chunks.extend(decoder.finish());
            assert!(chunks.iter().any(|c| c.tool_call_delta.is_some()), "{event}");
            (name, chunks)
        })
        .collect();
        let whole = Completion {
            tool_calls: vec![ToolCall {
                id: "1".into(),
                name: "n".into(),
                arguments: args,
            }],
            content: String::new(),
            finish_reason: "tool_calls".into(),
            usage: super::Usage::default(),
            model: "m".into(),
            request_id: None,
            latency_ms: 0,
            reasoning_content: None,
            provider_raw: None,
        };
        cases.push(("ollama", replay_chunks(whole)));
        for (name, chunks) in cases {
            let mut stream = super::ChunkStream::replay(name, chunks);
            let answer = super::collect(&mut stream, &Request::default(), |_| {}).await;
            let arguments = &answer.unwrap().tool_calls[0].arguments;
            assert!(arguments["id"].is_f64(), "{name}: {arguments}");
            assert_eq!(arguments["n"].as_i64(), Some(1), "{name}: {arguments}");
        }
    }

    #[test]
    fn a_model_on_the_users_machine_has_time_to_think() {
        for (name, minutes) in [("custom-openai", 30), ("ollama", 5), ("openai", 2)] {
            let provider =
                super::Provider::new(name, super::Dialect::OpenAi, "http://x", None).unwrap();
            assert_eq!(provider.request_timeout.as_secs(), minutes * 60, "{name}");
        }
    }

    #[test]
    fn an_event_may_arrive_in_pieces() {
        let mut s = super::ChunkStream::replay("x", vec![]);
        s.sse = true;
        let mut frames = vec![];
        for piece in ["", "da", "ta: 1\n", "\ndata: 2\n\ndata: 3", "\n\n", "\n\nz"] {
            s.buf.extend(piece.bytes());
            while let Some(f) = s.take_frame() {
                frames.push(f);
            }
        }
        assert_eq!(frames, ["data: 1", "data: 2", "data: 3", ""]);
        assert_eq!(s.buf, b"z");
    }

    #[tokio::test]
    async fn pinned_transport_uses_checked_address_and_returns_redirect() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let host = "provider.fixture.invalid";
        let base = format!("http://{host}:{}", address.port());
        let provider = super::Provider::new("fixture", super::Dialect::OpenAi, &base, None)
            .unwrap()
            .with_pinned_transport(host, &[address.ip()])
            .unwrap();

        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 5];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"GET /");
            socket
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        };
        let request = provider.http.get(base).send();
        let (response, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(request, serve)
        })
        .await
        .unwrap();
        assert_eq!(response.unwrap().status(), reqwest::StatusCode::FOUND);
    }

    #[test]
    fn sse_payload_joins_data_lines() {
        assert_eq!(
            sse_data("event: x\ndata: {\"a\":\ndata:1}", ""),
            "{\"a\":1}"
        );
        assert_eq!(sse_data(": comment", "\n"), "");
        assert_eq!(sse_data("data:  two", "\n"), " two");
    }
}
