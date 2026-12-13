//! Image generation on the providers' own wire formats
//! (src/models/providers/openai-images.ts, gemini-images.ts and the
//! `generateImage` of the `OpenAI`, `OpenRouter`, Gemini and `LiteLLM` providers),
//! plus `sniffImageType` from src/core/media/normalize.ts.
//!
//! An [`ImageBackend`] is one provider's `generateImage`: which wire it
//! speaks, where, and with which key when the row brings none. The `OpenAI`
//! wires behave as the `openai` SDK client the providers build (retries on
//! 408/409/429/5xx with `retry-after(-ms)`, `"<status> <message>"` errors).

use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::js::{buffer_from_base64, encode_uri_component};

/// What is read at all: a larger file is refused, not decoded.
pub const MAX_SOURCE_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_FETCHED_IMAGE_BYTES: usize = 25 * 1024 * 1024;

/// `sniffImageType`: the image type of `b` by its magic number, if any.
#[must_use]
pub fn sniff_image_type(b: &[u8]) -> Option<&'static str> {
    let at = |from: usize, to: usize| b.get(from..to.min(b.len())).unwrap_or_default();
    if b.len() > 8 && b[..4] == [0x89, 0x50, 0x4e, 0x47] {
        Some("image/png")
    } else if b.len() > 3 && b[..3] == [0xff, 0xd8, 0xff] {
        Some("image/jpeg")
    } else if at(0, 4) == b"GIF8" {
        Some("image/gif")
    } else if at(0, 4) == b"RIFF" && at(8, 12) == b"WEBP" {
        Some("image/webp")
    } else if at(0, 2) == b"BM" {
        Some("image/bmp")
    } else if at(0, 4) == b"II*\0" || at(0, 4) == b"MM\0*" {
        Some("image/tiff")
    } else if at(4, 8) == b"ftyp"
        && [&b"heic"[..], b"heix", b"hevc", b"mif1", b"msf1"].contains(&at(8, 12))
    {
        Some("image/heic")
    } else if at(4, 8) == b"ftyp" && [&b"avif"[..], b"avis"].contains(&at(8, 12)) {
        Some("image/avif")
    } else {
        None
    }
}

/// The pixel size in an image's header (what `sharp(...).metadata()` reads
/// for the formats providers return: PNG, JPEG, GIF, WebP), if readable.
#[must_use]
pub fn image_dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| {
        Some(u32::from(u16::from_be_bytes(
            b.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    let le16 = |i: usize| {
        Some(u32::from(u16::from_le_bytes(
            b.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    let be32 = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
    let le24 = |i: usize| {
        Some(u32::from_le_bytes([
            *b.get(i)?,
            *b.get(i + 1)?,
            *b.get(i + 2)?,
            0,
        ]))
    };
    match sniff_image_type(b)? {
        "image/png" => Some((be32(16)?, be32(20)?)),
        "image/gif" => Some((le16(6)?, le16(8)?)),
        "image/webp" => match b.get(12..16)? {
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            _ => None,
        },
        "image/jpeg" => {
            // Walk the segments to the first start-of-frame marker.
            let mut i = 2;
            while i + 9 < b.len() {
                if b[i] != 0xff {
                    return None;
                }
                let marker = b[i + 1];
                if marker == 0xff {
                    i += 1;
                    continue;
                }
                let len = usize::try_from(be16(i + 2)?).ok()?;
                if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                    return Some((be16(i + 7)?, be16(i + 5)?));
                }
                i += 2 + len;
            }
            None
        }
        _ => None,
    }
}

/// Shape of the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageAspect {
    Square,
    Landscape,
    Portrait,
}

impl ImageAspect {
    /// `'landscape' | 'portrait'`, anything else square (the tool's coercion).
    #[must_use]
    pub fn from_arg(v: Option<&Value>) -> Self {
        match v.and_then(Value::as_str) {
            Some("landscape") => Self::Landscape,
            Some("portrait") => Self::Portrait,
            _ => Self::Square,
        }
    }

    const fn ratio(self) -> &'static str {
        match self {
            Self::Square => "1:1",
            Self::Landscape => "16:9",
            Self::Portrait => "9:16",
        }
    }
}

/// An image with its type: a reference sent along, or one drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageData {
    pub data: Vec<u8>,
    pub mime_type: String,
}

/// `ImageGenerationRequest`.
#[derive(Debug, Clone)]
pub struct ImageRequest<'a> {
    /// The provider's model id.
    pub model: &'a str,
    pub prompt: &'a str,
    /// 1–4.
    pub n: u32,
    pub aspect: ImageAspect,
    pub references: &'a [ImageData],
    /// The row's key, already resolved under the row's owner.
    pub api_key: Option<&'a str>,
    /// The tool call's egress policy, run on every hop of a foreign image
    /// download (`fetchGuarded`'s `precheckEgressUrl`/`enforceEgressForUrl`
    /// inside a tool call); `None` outside one.
    pub egress: Option<EgressCheck<'a>>,
}

/// A caller's egress judgement of a hop's URL (see [`crate::ssrf::HopCheck`]).
#[derive(Clone, Copy)]
pub struct EgressCheck<'a>(pub &'a crate::ssrf::HopCheck<'a>);

impl std::fmt::Debug for EgressCheck<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EgressCheck")
    }
}

/// `ImageGenerationResult`.
#[derive(Debug, Clone, Default)]
pub struct ImageResult {
    pub images: Vec<ImageData>,
    pub revised_prompt: Option<String>,
    /// USD the provider reported (`OpenRouter`).
    pub cost: Option<f64>,
}

/// The wire a provider draws on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageWire {
    /// `OpenAI` Images API (`/images/generations`, `/images/edits`).
    OpenAiImages,
    /// A chat request with `modalities: ['image', 'text']` (`OpenRouter`).
    ChatModality,
    /// Google's Generative Language API (Imagen `:predict`, Gemini `:generateContent`).
    Gemini,
}

/// One provider's `generateImage`.
#[derive(Debug, Clone)]
pub struct ImageBackend {
    pub wire: ImageWire,
    /// `OpenAI` wires: the client's `baseURL`; Gemini: the `…/v1beta/models` base.
    pub base_url: String,
    /// The provider's own key (env or vault) when the row brings none.
    pub install_key: Option<String>,
    /// The provider's error when there is no key at all; `None` sends none.
    pub missing_key: Option<String>,
    /// `LiteLLM` uses the proxy's key, never the row's.
    pub ignore_row_key: bool,
    pub timeout: Duration,
    /// The SDK client's `maxRetries` (`OpenAI` wires only).
    pub max_retries: u32,
    pub headers: Vec<(String, String)>,
}

impl ImageBackend {
    /// `OpenAIProvider.generateImage`.
    #[must_use]
    pub fn openai(base_url: &str, install_key: Option<String>) -> Self {
        Self::sdk(
            ImageWire::OpenAiImages,
            base_url,
            install_key,
            "OpenAI API key not available. Set OPENAI_API_KEY or store it in the vault.",
        )
    }

    /// `OpenRouterProvider.generateImage`.
    #[must_use]
    pub fn openrouter(base_url: &str, install_key: Option<String>) -> Self {
        let mut b = Self::sdk(
            ImageWire::ChatModality,
            base_url,
            install_key,
            "OpenRouter API key not available. Set OPENROUTER_API_KEY or store it in the vault.",
        );
        b.headers = vec![
            ("HTTP-Referer".into(), "https://octipus.cc".into()),
            ("X-OpenRouter-Title".into(), "Octipus".into()),
        ];
        b
    }

    /// `GeminiProvider.generateImage` (`base_url` = `…/v1beta/models`).
    #[must_use]
    pub fn gemini(base_url: &str, install_key: Option<String>) -> Self {
        let mut b = Self::sdk(
            ImageWire::Gemini,
            base_url,
            install_key,
            "Gemini API key not available. Set GEMINI_API_KEY or store it in the vault.",
        );
        b.timeout = Duration::from_mins(3);
        b.max_retries = 0;
        b
    }

    /// `LiteLLMProvider.generateImage`: the proxy URL and its key (`sk-litellm` when unset).
    #[must_use]
    pub fn litellm(proxy_url: &str, proxy_key: Option<String>) -> Self {
        Self {
            wire: ImageWire::OpenAiImages,
            base_url: proxy_url.to_owned(),
            install_key: Some(
                proxy_key
                    .filter(|k| !k.is_empty())
                    .unwrap_or_else(|| "sk-litellm".into()),
            ),
            missing_key: None,
            ignore_row_key: true,
            timeout: Duration::from_mins(3),
            max_retries: 1,
            headers: Vec::new(),
        }
    }

    fn sdk(wire: ImageWire, base_url: &str, install_key: Option<String>, missing: &str) -> Self {
        Self {
            wire,
            base_url: base_url.to_owned(),
            install_key,
            missing_key: Some(missing.to_owned()),
            ignore_row_key: false,
            timeout: Duration::from_mins(2),
            max_retries: 2,
            headers: Vec::new(),
        }
    }

    /// `generateImage(request)`.
    ///
    /// # Errors
    /// The message Node's provider throws.
    pub async fn generate(&self, req: &ImageRequest<'_>) -> Result<ImageResult, String> {
        let row_key = if self.ignore_row_key {
            None
        } else {
            req.api_key.filter(|k| !k.is_empty())
        };
        let key = row_key
            .map(str::to_owned)
            .or_else(|| self.install_key.clone().filter(|k| !k.is_empty()));
        if key.is_none()
            && let Some(missing) = &self.missing_key
        {
            return Err(missing.clone());
        }
        let key = key.unwrap_or_default();
        // Every hop stays on the origin first called: a provider's (or an image
        // URL's) redirect must not reach another host with the key or past the
        // same-server check in `fetch_image_url`.
        let http = reqwest::Client::builder()
            .timeout(self.timeout)
            .redirect(crate::client::same_origin_redirects())
            .build()
            .map_err(|e| e.to_string())?;
        match self.wire {
            ImageWire::OpenAiImages => self.openai_images(&http, &key, req).await,
            ImageWire::ChatModality => self.chat_modality_images(&http, &key, req).await,
            ImageWire::Gemini => self.gemini_images(&http, &key, req).await,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim_end_matches('/'))
    }

    /// The SDK's request loop: retry what it retries, then its error text.
    pub(crate) async fn sdk_send(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<Value, String> {
        let mut retries_left = self.max_retries;
        loop {
            let mut rb = build();
            for (k, v) in &self.headers {
                rb = rb.header(k, v);
            }
            let res = match rb.send().await {
                Ok(res) => res,
                Err(e) if retries_left > 0 => {
                    tracing::debug!(error = %e, "image request failed; retrying");
                    tokio::time::sleep(self.backoff(retries_left)).await;
                    retries_left -= 1;
                    continue;
                }
                Err(e) if e.is_timeout() => return Err("Request timed out.".into()),
                Err(_) => return Err("Connection error.".into()),
            };
            let status = res.status().as_u16();
            if res.status().is_success() {
                let text = res.text().await.map_err(|e| e.to_string())?;
                return serde_json::from_str(&text).map_err(|e| e.to_string());
            }
            let headers = res.headers().clone();
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let retry = match header("x-should-retry").as_deref() {
                Some("true") => true,
                Some("false") => false,
                _ => matches!(status, 408 | 409 | 429) || status >= 500,
            };
            if retry && retries_left > 0 {
                let wait = retry_after(
                    header("retry-after-ms").as_deref(),
                    header("retry-after").as_deref(),
                )
                .unwrap_or_else(|| self.backoff(retries_left));
                tokio::time::sleep(wait).await;
                retries_left -= 1;
                continue;
            }
            let text = res.text().await.unwrap_or_default();
            return Err(api_error_message(status, &text));
        }
    }

    /// `calculateDefaultRetryTimeoutMillis` without its jitter.
    // ponytail: no jitter (the SDK takes up to 25% off); add it when many clients retry in lockstep.
    fn backoff(&self, retries_left: u32) -> Duration {
        let n = self.max_retries.saturating_sub(retries_left);
        Duration::from_secs_f64((0.5 * 2f64.powi(i32::try_from(n).unwrap_or(4))).min(8.0))
    }

    async fn openai_images(
        &self,
        http: &reqwest::Client,
        key: &str,
        req: &ImageRequest<'_>,
    ) -> Result<ImageResult, String> {
        let model = req.model;
        let mut common = Map::new();
        common.insert("model".into(), model.into());
        common.insert("prompt".into(), req.prompt.into());
        // DALL·E 3 makes one image per call.
        let n = if model.to_lowercase().contains("dall-e-3") {
            1
        } else {
            req.n
        };
        common.insert("n".into(), n.into());
        common.insert("size".into(), openai_image_size(model, req.aspect).into());
        // DALL·E only: gpt-image rejects the field; other servers' URL answers are fetched.
        if model.to_lowercase().contains("dall-e") {
            common.insert("response_format".into(), "b64_json".into());
        }
        let auth = format!("Bearer {key}");
        let answer = if req.references.is_empty() {
            let body = Value::Object(common).to_string();
            self.sdk_send(|| {
                http.post(self.url("/images/generations"))
                    .header("authorization", &auth)
                    .header("content-type", "application/json")
                    .header("accept", "application/json")
                    .body(body.clone())
            })
            .await?
        } else {
            let boundary = format!("----octipus-{}", uuid::Uuid::new_v4().simple());
            let body = multipart(&boundary, &common, req.references);
            let content_type = format!("multipart/form-data; boundary={boundary}");
            self.sdk_send(|| {
                http.post(self.url("/images/edits"))
                    .header("authorization", &auth)
                    .header("content-type", &content_type)
                    .header("accept", "application/json")
                    .body(body.clone())
            })
            .await?
        };
        let data = answer
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut images = Vec::new();
        for d in &data {
            if let Some(b64) = d
                .get("b64_json")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let bytes = buffer_from_base64(b64);
                let mime_type = sniff_image_type(&bytes).unwrap_or("image/png").to_owned();
                images.push(ImageData {
                    data: bytes,
                    mime_type,
                });
            } else if let Some(url) = d
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                && let Some(img) = self.fetch_image_url(http, url, req.egress).await
            {
                images.push(img);
            }
        }
        if images.is_empty() {
            return Err(format!("{model} returned no image"));
        }
        let revised_prompt = data
            .iter()
            .filter_map(|d| d.get("revised_prompt").and_then(Value::as_str))
            .find(|s| !s.is_empty())
            .map(str::to_owned);
        Ok(ImageResult {
            images,
            revised_prompt,
            cost: None,
        })
    }

    /// An image a server returned by URL (`fetchImageUrl`): from the server
    /// already called (a local one too), or through the SSRF guard from
    /// anywhere else; capped while streaming, stopped after a minute.
    async fn fetch_image_url(
        &self,
        http: &reqwest::Client,
        url: &str,
        egress: Option<EgressCheck<'_>>,
    ) -> Option<ImageData> {
        tokio::time::timeout(
            Duration::from_mins(1),
            self.fetch_image_body(http, url, egress),
        )
        .await
        .ok()
        .flatten()
    }

    async fn fetch_image_body(
        &self,
        http: &reqwest::Client,
        url: &str,
        egress: Option<EgressCheck<'_>>,
    ) -> Option<ImageData> {
        let origin = |u: &str| {
            url::Url::parse(u)
                .ok()
                .map(|u| u.origin().ascii_serialization())
        };
        let same = origin(url)?;
        let mut res = if Some(same) == origin(&self.base_url) {
            http.get(url).send().await.ok()?
        } else {
            let get = crate::ssrf::Request {
                method: "GET".into(),
                headers: Vec::new(),
                body: None,
            };
            // The egress policy judges every hop, redirects included; the
            // provider's own origin above is not a tool-call egress (Node).
            let none = |_: &str, _: Option<&[std::net::IpAddr]>| Ok(());
            let check = egress.map_or(&none as &crate::ssrf::HopCheck<'_>, |e| e.0);
            let refused = |e: String| tracing::warn!(error = %e, "Image download refused");
            crate::ssrf::fetch_guarded_response_with(
                url,
                &get,
                5,
                &crate::ssrf::system_resolve,
                crate::ssrf::is_private_ip,
                check,
            )
            .await
            .map_err(refused)
            .ok()?
        };
        if !res.status().is_success()
            || res
                .content_length()
                .is_some_and(|l| l > MAX_FETCHED_IMAGE_BYTES as u64)
        {
            return None;
        }
        let mut data = Vec::new();
        while let Some(chunk) = res.chunk().await.ok()? {
            data.extend_from_slice(&chunk);
            if data.len() > MAX_FETCHED_IMAGE_BYTES {
                return None;
            }
        }
        let mime_type = sniff_image_type(&data)?.to_owned();
        Some(ImageData { data, mime_type })
    }

    async fn chat_modality_images(
        &self,
        http: &reqwest::Client,
        key: &str,
        req: &ImageRequest<'_>,
    ) -> Result<ImageResult, String> {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut content = vec![json!({ "type": "text", "text": req.prompt })];
        for r in req.references {
            content.push(json!({ "type": "image_url", "image_url": { "url": format!("data:{};base64,{}", r.mime_type, b64.encode(&r.data)) } }));
        }
        let body = json!({
            "model": req.model,
            "messages": [{ "role": "user", "content": content }],
            "modalities": ["image", "text"],
            "image_config": { "aspect_ratio": req.aspect.ratio() },
            "usage": { "include": true },
        })
        .to_string();
        let data_url = regex::Regex::new(r"(?i)^data:(image/[a-z+.-]+);base64,(.+)$")
            .map_err(|e| e.to_string())?;
        let auth = format!("Bearer {key}");
        let mut out = ImageResult::default();
        for _ in 0..req.n {
            let response = self
                .sdk_send(|| {
                    http.post(self.url("/chat/completions"))
                        .header("authorization", &auth)
                        .header("content-type", "application/json")
                        .header("accept", "application/json")
                        .body(body.clone())
                })
                .await?;
            if let Some(cost) = response.pointer("/usage/cost").and_then(Value::as_f64) {
                out.cost = Some(out.cost.unwrap_or(0.0) + cost);
            }
            let message = response.pointer("/choices/0/message");
            for img in message
                .and_then(|m| m.get("images"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let url = img
                    .pointer("/image_url/url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(c) = data_url.captures(url) {
                    out.images.push(ImageData {
                        mime_type: c[1].to_owned(),
                        data: buffer_from_base64(&c[2]),
                    });
                }
            }
            if out.revised_prompt.is_none()
                && let Some(text) = message
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_str)
                    .map(crate::js::trim)
                    .filter(|t| !t.is_empty())
            {
                out.revised_prompt = Some(text.to_owned());
            }
        }
        if out.images.is_empty() {
            return Err(format!("{} returned no image", req.model));
        }
        Ok(out)
    }

    async fn gemini_post(
        &self,
        http: &reqwest::Client,
        url: &str,
        key: &str,
        body: &Value,
    ) -> Result<Value, String> {
        let res = http
            .post(url)
            .header("content-type", "application/json")
            .header("x-goog-api-key", key)
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    "The operation was aborted due to timeout".to_owned()
                } else {
                    "fetch failed".to_owned()
                }
            })?;
        let status = res.status();
        let json: Value = res.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            let message = match json.pointer("/error/message") {
                None | Some(Value::Null) => format!("HTTP {}", status.as_u16()),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
            };
            return Err(format!("Gemini image generation failed: {message}"));
        }
        Ok(json)
    }

    /// Imagen (`:predict`): no references.
    async fn imagen(
        &self,
        http: &reqwest::Client,
        key: &str,
        req: &ImageRequest<'_>,
        url: &str,
    ) -> Result<ImageResult, String> {
        let ratio = req.aspect.ratio();
        if !req.references.is_empty() {
            return Err(format!("{} does not take reference images.", req.model));
        }
        let body = json!({ "instances": [{ "prompt": req.prompt }], "parameters": { "sampleCount": req.n, "aspectRatio": ratio } });
        let answer = self.gemini_post(http, url, key, &body).await?;
        let images: Vec<ImageData> = answer
            .get("predictions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let data = p
                    .get("bytesBase64Encoded")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let mime = p
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("image/png");
                Some(ImageData {
                    data: buffer_from_base64(data),
                    mime_type: mime.to_owned(),
                })
            })
            .collect();
        if images.is_empty() {
            return Err(format!(
                "{} returned no image (the prompt may have been filtered).",
                req.model
            ));
        }
        Ok(ImageResult {
            images,
            ..ImageResult::default()
        })
    }

    async fn gemini_images(
        &self,
        http: &reqwest::Client,
        key: &str,
        req: &ImageRequest<'_>,
    ) -> Result<ImageResult, String> {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD;
        let ratio = req.aspect.ratio();
        let model = encode_uri_component(req.model.strip_prefix("models/").unwrap_or(req.model));
        let base = self.base_url.trim_end_matches('/');
        let filtered = || {
            format!(
                "{} returned no image (the prompt may have been filtered).",
                req.model
            )
        };
        if req
            .model
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("imagen"))
        {
            return self
                .imagen(http, key, req, &format!("{base}/{model}:predict"))
                .await;
        }
        let mut parts = vec![json!({ "text": req.prompt })];
        for r in req.references {
            parts.push(
                json!({ "inline_data": { "mime_type": r.mime_type, "data": b64.encode(&r.data) } }),
            );
        }
        let body = |shaped: bool| {
            let mut config = json!({ "responseModalities": ["TEXT", "IMAGE"] });
            if shaped {
                config["imageConfig"] = json!({ "aspectRatio": ratio });
            }
            json!({ "contents": [{ "role": "user", "parts": parts }], "generationConfig": config })
        };
        let refuses_shape = regex::Regex::new(r"(?i)image_?config|imageConfig|aspect")
            .map_err(|e| e.to_string())?;
        let url = format!("{base}/{model}:generateContent");
        let mut shaped = req.aspect != ImageAspect::Square;
        let mut out = ImageResult::default();
        for _ in 0..req.n {
            let answer = match self.gemini_post(http, &url, key, &body(shaped)).await {
                Ok(a) => a,
                // Older image models refuse imageConfig: draw square rather than fail.
                Err(e) if shaped && refuses_shape.is_match(&e) => {
                    shaped = false;
                    self.gemini_post(http, &url, key, &body(false)).await?
                }
                Err(e) => return Err(e),
            };
            for part in answer
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let inline = part
                    .get("inlineData")
                    .filter(|v| !v.is_null())
                    .or_else(|| part.get("inline_data"));
                let field = |k: &str| {
                    inline
                        .and_then(|i| i.get(k))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                };
                if let Some(data) = field("data") {
                    let mime = field("mimeType")
                        .or_else(|| field("mime_type"))
                        .unwrap_or("image/png");
                    out.images.push(ImageData {
                        data: buffer_from_base64(data),
                        mime_type: mime.to_owned(),
                    });
                } else if out.revised_prompt.is_none()
                    && let Some(text) = part
                        .get("text")
                        .and_then(Value::as_str)
                        .map(crate::js::trim)
                        .filter(|t| !t.is_empty())
                {
                    out.revised_prompt = Some(text.to_owned());
                }
            }
        }
        if out.images.is_empty() {
            return Err(filtered());
        }
        Ok(out)
    }
}

/// `openAiImageSize`: the size the model takes for an aspect.
#[must_use]
pub fn openai_image_size(model: &str, aspect: ImageAspect) -> &'static str {
    let id = model.to_lowercase();
    if id.contains("dall-e-3") {
        return match aspect {
            ImageAspect::Landscape => "1792x1024",
            ImageAspect::Portrait => "1024x1792",
            ImageAspect::Square => "1024x1024",
        };
    }
    if id.contains("dall-e-2") {
        return "1024x1024";
    }
    match aspect {
        ImageAspect::Landscape => "1536x1024",
        ImageAspect::Portrait => "1024x1536",
        ImageAspect::Square => "1024x1024",
    }
}

/// The form `images.edit` sends: the scalar fields in order, then each
/// reference as `image[]` (`reference-<i>.<subtype>`).
fn multipart(boundary: &str, fields: &Map<String, Value>, references: &[ImageData]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{text}\r\n"
            )
            .as_bytes(),
        );
    }
    for (i, r) in references.iter().enumerate() {
        let ext = r.mime_type.split('/').nth(1).unwrap_or("png");
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image[]\"; filename=\"reference-{i}.{ext}\"\r\nContent-Type: {}\r\n\r\n", r.mime_type).as_bytes(),
        );
        body.extend_from_slice(&r.data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

/// The wait a response asks for (`retry-after-ms`, else `retry-after`
/// seconds), if usable (0–60 s); HTTP-date values fall back to the backoff.
fn retry_after(ms: Option<&str>, seconds: Option<&str>) -> Option<Duration> {
    let millis = ms.and_then(|m| m.trim().parse::<f64>().ok()).or_else(|| {
        seconds
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|s| s * 1000.0)
    })?;
    (millis.is_finite() && (0.0..=60_000.0).contains(&millis))
        .then(|| Duration::from_secs_f64(millis / 1000.0))
}

/// JavaScript truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `APIError.makeMessage` for a status and the response text.
fn api_error_message(status: u16, text: &str) -> String {
    // `safeJSON`: a falsy JSON value counts as no JSON (the text is the message).
    let (error, message) = match serde_json::from_str::<Value>(text) {
        Ok(json) if truthy(&json) => (json.get("error").cloned().filter(|e| !e.is_null()), None),
        _ => (None, Some(text).filter(|t| !t.is_empty())),
    };
    let msg = match &error {
        Some(e) => match e.get("message") {
            Some(Value::String(m)) if !m.is_empty() => Some(m.clone()),
            Some(m) if truthy(m) => Some(crate::js::stringify(m)),
            _ => Some(crate::js::stringify(e)),
        },
        None => message.map(str::to_owned),
    };
    match msg {
        Some(m) => format!("{status} {m}"),
        None => format!("{status} status code (no body)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serves `reply(request_line)` per connection; counts connections.
    async fn peer(
        reply: impl Fn(&str) -> String + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        peer_at("127.0.0.1", reply).await
    }

    async fn peer_at(
        ip: &str,
        reply: impl Fn(&str) -> String + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut bytes = Vec::new();
                let mut buf = [0_u8; 4096];
                let head = loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                        break String::from_utf8_lossy(&bytes[..end]).into_owned();
                    }
                    assert!(n > 0, "request ended before its head");
                };
                let len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while bytes.len() < head.len() + 4 + len {
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0, "request ended before its body");
                    bytes.extend_from_slice(&buf[..n]);
                }
                let out = reply(head.lines().next().unwrap_or(""));
                socket.write_all(out.as_bytes()).await.unwrap();
            }
        });
        (url, hits)
    }

    #[tokio::test]
    async fn image_url_redirect_to_another_origin_is_not_followed() {
        let (forbidden, forbidden_hits) = peer(|_| {
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
        })
        .await;
        let target = format!("{forbidden}/secret.png");
        let base = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let base_in = base.clone();
        let (server, _) = peer(move |line| {
            if line.starts_with("POST /images/generations") {
                let body = json!({ "data": [{ "url": format!("{}/img.png", base_in.get().unwrap()) }] }).to_string();
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else {
                format!("HTTP/1.1 302 Found\r\nlocation: {target}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            }
        })
        .await;
        base.set(server.clone()).unwrap();
        let backend = ImageBackend::openai(&server, Some("k".to_owned()));
        let err = backend
            .generate(&ImageRequest {
                model: "gpt-image-1",
                prompt: "p",
                n: 1,
                aspect: ImageAspect::Square,
                references: &[],
                api_key: None,
                egress: None,
            })
            .await
            .unwrap_err();
        assert_eq!(err, "gpt-image-1 returned no image");
        assert_eq!(
            forbidden_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the redirect target received a request"
        );
    }

    /// A docker bridge whose gateway holds a public (non-reserved) address on
    /// this host, so the SSRF guard lets a fetch reach a local listener.
    /// Fields: network name, gateway address.
    struct PublicNet(String, String);

    impl PublicNet {
        /// Takes `11.222.39.0/24`, or the next free /24 after it: other lanes
        /// run the same fixtures at once, and Docker refuses an overlapping pool.
        fn create() -> Self {
            static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            for octet in (39..=u8::MAX).chain(0..39) {
                let name = format!(
                    "octipus-models-test-net-{octet}-{}-{id}",
                    std::process::id()
                );
                let gateway = format!("11.222.{octet}.1");
                let out = std::process::Command::new("docker")
                    .args(["network", "create", "--label", "octipus-rust-test=1"])
                    .args(["--subnet", &format!("11.222.{octet}.0/24")])
                    .args(["--gateway", &gateway, &name])
                    .output()
                    .unwrap();
                if out.status.success() {
                    return Self(name, gateway);
                }
                let err = String::from_utf8_lossy(&out.stderr);
                assert!(err.contains("overlaps"), "docker network create: {err}");
            }
            panic!("no free 11.222.x.0/24 for a test network");
        }
    }

    impl Drop for PublicNet {
        fn drop(&mut self) {
            let _ = std::process::Command::new("docker")
                .args(["network", "rm", &self.0])
                .output();
        }
    }

    /// `fetchImageUrl`: a URL answer from another origin goes through the
    /// guard. A public address is fetched; loopback and private ones are
    /// refused before any connection.
    #[tokio::test]
    async fn foreign_image_urls_go_through_the_ssrf_guard() {
        let net = PublicNet::create();
        let gif = |_: &str| {
            "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF89a\x04\x00\x03\x00"
                .to_owned()
        };
        let (public, public_hits) = peer_at(&net.1, gif).await;
        let (loopback, loopback_hits) = peer(gif).await;
        let urls = [
            format!("{public}/a.gif"),
            format!("{loopback}/b.gif"),
            "http://10.0.0.1:9/c.gif".to_owned(),
        ];
        let (server, _) = peer(move |_| {
            let body = json!({ "data": urls.iter().map(|u| json!({ "url": u })).collect::<Vec<_>>() }).to_string();
            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
        })
        .await;
        let result = redirect_backend(&server)
            .generate(&redirect_request())
            .await
            .unwrap();
        assert_eq!(
            result.images,
            vec![ImageData {
                data: b"GIF89a\x04\x00\x03\x00".to_vec(),
                mime_type: "image/gif".to_owned(),
            }]
        );
        assert_eq!(public_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(loopback_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A public first hop must not let a redirect bypass the guard.
        let (blocked, blocked_hits) = peer(gif).await;
        let (redirect, _) = peer_at(&net.1, move |_| {
            format!("HTTP/1.1 302 Found\r\nlocation: {blocked}/private.gif\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        }).await;
        let backend = redirect_backend(&server);
        let http = reqwest::Client::new();
        assert!(
            backend
                .fetch_image_url(&http, &redirect, None)
                .await
                .is_none()
        );
        assert_eq!(blocked_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

        assert_egress_judges_every_hop(&backend, &http, &net.1).await;

        // Sniff bytes rather than trusting a remote content-type header.
        for (status, body, expected) in [
            ("200 OK", "GIF89a\x04\x00\x03\x00", Some("image/gif")),
            ("200 OK", "not an image", None),
            ("404 Not Found", "GIF89a\x04\x00\x03\x00", None),
        ] {
            let (url, hits) = peer_at(&net.1, move |_| {
                format!("HTTP/1.1 {status}\r\ncontent-type: image/png\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            }).await;
            let result = backend.fetch_image_url(&http, &url, None).await;
            assert_eq!(
                result.map(|image| image.mime_type),
                expected.map(str::to_owned)
            );
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        }

        // Exercise the streaming response returned by the guard, including
        // responses that cannot be rejected from Content-Length alone.
        assert_download_size_limits(&backend, &net.1).await;
    }

    /// Inside a tool call the egress policy judges every hop: a refused
    /// first hop or redirect target gets no request at all.
    async fn assert_egress_judges_every_hop(
        backend: &ImageBackend,
        http: &reqwest::Client,
        ip: &str,
    ) {
        let gif = |_: &str| {
            "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF89a\x04\x00\x03\x00"
                .to_owned()
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let (target, target_hits) = peer_at(ip, gif).await;
        let target_host = target.clone();
        let (hop, hop_hits) = peer_at(ip, move |_| {
            format!("HTTP/1.1 302 Found\r\nlocation: {target_host}/t.gif\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        }).await;
        // Recorded at the name-only precheck; the pinned call follows it.
        let deny_target = |url: &str, resolved: Option<&[std::net::IpAddr]>| {
            if resolved.is_none() {
                seen.lock().unwrap().push(url.to_owned());
            }
            if url.starts_with(&target) {
                Err("denied".to_owned())
            } else {
                Ok(())
            }
        };
        let check = Some(EgressCheck(&deny_target));
        assert!(
            backend
                .fetch_image_url(http, &format!("{hop}/r.gif"), check)
                .await
                .is_none()
        );
        assert_eq!(hop_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            *seen.lock().unwrap(),
            [format!("{hop}/r.gif"), format!("{target}/t.gif")]
        );
        let deny_all = |_: &str, _: Option<&[std::net::IpAddr]>| Err("denied".to_owned());
        assert!(
            backend
                .fetch_image_url(
                    http,
                    &format!("{target}/t.gif"),
                    Some(EgressCheck(&deny_all))
                )
                .await
                .is_none()
        );
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let allow = |_: &str, _: Option<&[std::net::IpAddr]>| Ok(());
        assert!(
            backend
                .fetch_image_url(http, &format!("{target}/t.gif"), Some(EgressCheck(&allow)))
                .await
                .is_some()
        );
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The provider's own origin is not a tool-call egress (Node's sameServer).
        let same = redirect_backend(&target);
        assert!(
            same.fetch_image_url(
                http,
                &format!("{target}/t.gif"),
                Some(EgressCheck(&deny_all))
            )
            .await
            .is_some()
        );
    }

    async fn assert_download_size_limits(backend: &ImageBackend, ip: &str) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        for chunked in [false, true] {
            for size in [MAX_FETCHED_IMAGE_BYTES, MAX_FETCHED_IMAGE_BYTES + 1] {
                let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
                let url = format!("http://{}/image", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = [0; 4096];
                    assert!(socket.read(&mut request).await.unwrap() > 0);
                    let mut body = vec![b'x'; size];
                    body[..4].copy_from_slice(b"GIF8");
                    let header = if chunked {
                        format!(
                            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{size:x}\r\n"
                        )
                    } else {
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {size}\r\nconnection: close\r\n\r\n"
                        )
                    };
                    socket.write_all(header.as_bytes()).await.unwrap();
                    // Oversized downloads intentionally close before the
                    // server finishes writing the body.
                    let _ = socket.write_all(&body).await;
                    if chunked {
                        let _ = socket.write_all(b"\r\n0\r\n\r\n").await;
                    }
                });
                let result = backend
                    .fetch_image_url(&reqwest::Client::new(), &url, None)
                    .await;
                if size == MAX_FETCHED_IMAGE_BYTES {
                    let image = result.expect("the inclusive 25 MiB limit must be accepted");
                    assert_eq!(image.data.len(), size);
                    assert_eq!(image.mime_type, "image/gif");
                } else {
                    assert!(result.is_none(), "chunked={chunked}, size={size}");
                }
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn egress_policy_checks_relative_redirect_chains_before_each_request() {
        let net = PublicNet::create();
        let (url, hits) = peer_at(&net.1, |line| match line {
            "GET /start HTTP/1.1" => "HTTP/1.1 302 Found\r\nlocation: /middle\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
            "GET /middle HTTP/1.1" => "HTTP/1.1 307 Temporary Redirect\r\nlocation: /final.gif\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
            "GET /final.gif HTTP/1.1" => "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF89a\x04\x00\x03\x00".to_owned(),
            other => panic!("unexpected request: {other}"),
        }).await;
        let backend = redirect_backend("http://127.0.0.1:1");
        let http = reqwest::Client::new();
        let started = std::time::Instant::now();
        for (blocked, expected_requests, expected_checks) in [
            (Some("/start"), 0, 1),
            (Some("/middle"), 1, 2),
            (Some("/final.gif"), 2, 3),
            (None, 3, 3),
        ] {
            let seen = std::sync::Mutex::new(Vec::new());
            let pinned = std::sync::Mutex::new(Vec::new());
            let judge = |target: &str, resolved: Option<&[std::net::IpAddr]>| {
                // The second call of a hop carries the address it is pinned to.
                if let Some(addrs) = resolved {
                    pinned.lock().unwrap().push(addrs.to_vec());
                    return Ok(());
                }
                seen.lock().unwrap().push(target.to_owned());
                if blocked.is_some_and(|path| target == format!("{url}{path}")) {
                    Err("fixture policy refusal".into())
                } else {
                    Ok(())
                }
            };
            let before = hits.load(std::sync::atomic::Ordering::SeqCst);
            let result = backend
                .fetch_image_url(&http, &format!("{url}/start"), Some(EgressCheck(&judge)))
                .await;
            if blocked.is_none() {
                let image = result.expect("all judged hops allowed");
                assert_eq!(image.data, b"GIF89a\x04\x00\x03\x00");
                assert_eq!(image.mime_type, "image/gif");
            } else {
                assert!(result.is_none(), "refused hop {blocked:?}");
            }
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst) - before,
                expected_requests
            );
            let expected: Vec<_> = ["/start", "/middle", "/final.gif"]
                .into_iter()
                .take(expected_checks)
                .map(|p| format!("{url}{p}"))
                .collect();
            assert_eq!(*seen.lock().unwrap(), expected);
            // An IP-literal hop has no resolved addresses (Node: `[]`); the
            // policy judges the literal itself.
            assert_eq!(
                *pinned.lock().unwrap(),
                vec![Vec::<std::net::IpAddr>::new(); expected_requests]
            );
        }
        eprintln!(
            "six allowed HTTP requests across four isolated policy chains: {:?} (observational)",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn foreign_image_redirect_budget_is_inclusive() {
        let net = PublicNet::create();
        let backend = redirect_backend("http://127.0.0.1:1");
        let started = std::time::Instant::now();
        for redirects in [5, 6] {
            let (url, hits) = peer_at(&net.1, move |line| {
                let index: usize = line
                    .strip_prefix("GET /")
                    .unwrap()
                    .strip_suffix(" HTTP/1.1")
                    .unwrap()
                    .parse()
                    .unwrap();
                if index < redirects {
                    format!("HTTP/1.1 302 Found\r\nlocation: /{}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n", index + 1)
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF89a\x04\x00\x03\x00".to_owned()
                }
            }).await;
            let result = backend
                .fetch_image_url(&reqwest::Client::new(), &format!("{url}/0"), None)
                .await;
            if redirects == 5 {
                let image = result.expect("five vetted public redirects must be accepted");
                assert_eq!(image.data, b"GIF89a\x04\x00\x03\x00");
                assert_eq!(image.mime_type, "image/gif");
            } else {
                assert!(
                    result.is_none(),
                    "a sixth redirect exceeds the guard budget"
                );
            }
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 6);
        }
        eprintln!(
            "12 guarded public HTTP hops: {:?} (observational)",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn foreign_image_download_rejects_truncated_bodies() {
        let net = PublicNet::create();
        let backend = redirect_backend("http://127.0.0.1:1");
        for header in ["content-length: 20", "transfer-encoding: chunked"] {
            let (url, hits) = peer_at(&net.1, move |_| {
                let body = if header.starts_with("transfer") {
                    // A valid image chunk, but no terminating zero chunk.
                    "a\r\nGIF89a\x04\x00\x03\x00\r\n"
                } else {
                    // Valid image bytes, but fewer than the declared length.
                    "GIF89a\x04\x00\x03\x00"
                };
                format!("HTTP/1.1 200 OK\r\n{header}\r\nconnection: close\r\n\r\n{body}")
            })
            .await;
            assert!(
                backend
                    .fetch_image_url(&reqwest::Client::new(), &url, None)
                    .await
                    .is_none(),
                "incomplete framing must fail even with a sniffable image: {header}"
            );
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn image_downloads_reject_invalid_urls_and_non_http_schemes() {
        let backend = redirect_backend("http://127.0.0.1:1");
        for url in [
            "not a url",
            "file:///etc/hosts",
            "ftp://example.invalid/a.gif",
            "data:image/gif;base64,R0lGOA==",
        ] {
            assert!(
                backend
                    .fetch_image_url(&reqwest::Client::new(), url, None)
                    .await
                    .is_none(),
                "{url}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn image_download_deadline_includes_a_stalled_body() {
        assert_stalled_image_deadline("127.0.0.1", true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn foreign_image_download_deadline_includes_a_stalled_body() {
        let net = PublicNet::create();
        assert_stalled_image_deadline(&net.1, false).await;
    }

    async fn assert_stalled_image_deadline(ip: &str, same_origin: bool) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        // Keep Tokio from auto-advancing virtual time while real socket I/O
        // establishes the request. Host scheduling cannot consume the budget.
        let clock_hold = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let url = format!("http://{}/image", listener.local_addr().unwrap());
        let backend = redirect_backend(if same_origin {
            &url
        } else {
            "http://127.0.0.1:1"
        });
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF8",
                )
                .await
                .unwrap();
            ready_tx.send(()).unwrap();
            // Hold the connection open with six bytes still outstanding.
            let _ = release_rx.await;
        });
        let download = tokio::spawn(async move {
            backend
                .fetch_image_url(&reqwest::Client::new(), &url, None)
                .await
        });
        ready_rx.await.unwrap();
        clock_hold.abort();
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(!download.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), download)
                .await
                .expect("the entire download must stop at 60 seconds")
                .unwrap()
                .is_none()
        );
        release_tx.send(()).unwrap();
        server.await.unwrap();
    }

    fn redirect_request() -> ImageRequest<'static> {
        ImageRequest {
            model: "gpt-image-1",
            prompt: "p",
            n: 1,
            aspect: ImageAspect::Square,
            references: &[],
            api_key: None,
            egress: None,
        }
    }

    fn redirect_backend(server: &str) -> ImageBackend {
        let mut backend = ImageBackend::openai(server, None);
        backend.missing_key = None;
        backend.max_retries = 0;
        backend.timeout = Duration::from_secs(10);
        backend
    }

    #[tokio::test]
    async fn relative_same_origin_redirects_preserve_post_and_download_image() {
        let base = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let base_in = base.clone();
        let (server, hits) = peer(move |line| match line {
            "POST /images/generations HTTP/1.1" =>
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: /generate\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
            "POST /generate HTTP/1.1" => {
                let body = json!({ "data": [{ "url": format!("{}/image", base_in.get().unwrap()) }] }).to_string();
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            }
            "GET /image HTTP/1.1" =>
                "HTTP/1.1 302 Found\r\nlocation: /final.gif\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
            "GET /final.gif HTTP/1.1" =>
                "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF89a\x04\x00\x03\x00".to_owned(),
            other => panic!("unexpected redirected request: {other}"),
        }).await;
        base.set(server.clone()).unwrap();
        let result = redirect_backend(&server)
            .generate(&redirect_request())
            .await
            .unwrap();
        assert_eq!(
            result.images,
            vec![ImageData {
                data: b"GIF89a\x04\x00\x03\x00".to_vec(),
                mime_type: "image/gif".to_owned(),
            }]
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn image_redirect_chain_cannot_leave_origin_after_allowed_hop() {
        let (forbidden, forbidden_hits) = peer(|_| {
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
        })
        .await;
        let base = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
        let base_in = base.clone();
        let (server, hits) = peer(move |line| match line {
            "POST /images/generations HTTP/1.1" => {
                let body = json!({ "data": [{ "url": format!("{}/image", base_in.get().unwrap()) }] }).to_string();
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            }
            "GET /image HTTP/1.1" =>
                "HTTP/1.1 302 Found\r\nlocation: /next\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned(),
            "GET /next HTTP/1.1" =>
                format!("HTTP/1.1 302 Found\r\nlocation: {forbidden}/private.gif\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"),
            other => panic!("unexpected redirected request: {other}"),
        }).await;
        base.set(server.clone()).unwrap();
        let err = redirect_backend(&server)
            .generate(&redirect_request())
            .await
            .unwrap_err();
        assert_eq!(err, "gpt-image-1 returned no image");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(forbidden_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn provider_post_redirects_cannot_reach_another_origin() {
        for status in [301, 302, 303, 307, 308] {
            let (forbidden, forbidden_hits) = peer(|_| {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_owned()
            })
            .await;
            let (server, hits) = peer(move |line| {
                assert_eq!(line, "POST /images/generations HTTP/1.1");
                format!("HTTP/1.1 {status} Redirect\r\nlocation: {forbidden}/other\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            }).await;
            let err = redirect_backend(&server)
                .generate(&redirect_request())
                .await
                .unwrap_err();
            assert_eq!(err, format!("{status} status code (no body)"));
            assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                forbidden_hits.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "provider redirect {status} reached another origin"
            );
        }
    }

    #[tokio::test]
    async fn image_download_redirect_limit_is_inclusive() {
        for redirects in [10, 11] {
            let base = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
            let base_in = base.clone();
            let (server, hits) = peer(move |line| {
                if line == "POST /images/generations HTTP/1.1" {
                    let body = json!({ "data": [{ "url": format!("{}/image/0", base_in.get().unwrap()) }] }).to_string();
                    return format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                }
                let index: usize = line.strip_prefix("GET /image/").unwrap()
                    .strip_suffix(" HTTP/1.1").unwrap().parse().unwrap();
                if index < redirects {
                    format!("HTTP/1.1 302 Found\r\nlocation: /image/{}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n", index + 1)
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nGIF89a\x04\x00\x03\x00".to_owned()
                }
            }).await;
            base.set(server.clone()).unwrap();
            let result = redirect_backend(&server)
                .generate(&redirect_request())
                .await;
            if redirects == 10 {
                assert_eq!(result.unwrap().images[0].data, b"GIF89a\x04\x00\x03\x00");
            } else {
                assert_eq!(result.unwrap_err(), "gpt-image-1 returned no image");
            }
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst),
                12,
                "redirect count {redirects}"
            );
        }
    }

    #[test]
    fn sniffs_and_measures_headers() {
        let mut png = vec![
            0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
        ];
        png.extend_from_slice(&30u32.to_be_bytes());
        png.extend_from_slice(&20u32.to_be_bytes());
        assert_eq!(sniff_image_type(&png), Some("image/png"));
        assert_eq!(image_dimensions(&png), Some((30, 20)));
        assert_eq!(
            sniff_image_type(b"GIF89a\x04\x00\x03\x00"),
            Some("image/gif")
        );
        assert_eq!(image_dimensions(b"GIF89a\x04\x00\x03\x00"), Some((4, 3)));
        assert_eq!(
            sniff_image_type(b"\x89PNG"),
            None,
            "a PNG needs more than 8 bytes"
        );
        assert_eq!(sniff_image_type(b"hello"), None);
    }

    #[test]
    fn sizes_retry_waits_and_errors_follow_the_sdk() {
        assert_eq!(
            openai_image_size("DALL-E-3", ImageAspect::Portrait),
            "1024x1792"
        );
        assert_eq!(
            openai_image_size("dall-e-2", ImageAspect::Landscape),
            "1024x1024"
        );
        assert_eq!(
            openai_image_size("gpt-image-1", ImageAspect::Landscape),
            "1536x1024"
        );
        assert_eq!(
            retry_after(Some("5"), Some("9")),
            Some(Duration::from_millis(5))
        );
        assert_eq!(retry_after(None, Some("2")), Some(Duration::from_secs(2)));
        assert_eq!(retry_after(None, Some("61")), None);
        assert_eq!(
            api_error_message(400, r#"{"error":{"message":"bad prompt"}}"#),
            "400 bad prompt"
        );
        assert_eq!(
            api_error_message(400, r#"{"error":{"code":1}}"#),
            r#"400 {"code":1}"#
        );
        assert_eq!(api_error_message(502, "upstream down"), "502 upstream down");
        assert_eq!(api_error_message(503, ""), "503 status code (no body)");
        assert_eq!(api_error_message(404, "{}"), "404 status code (no body)");
    }
}
