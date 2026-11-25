//! HTTP transport: one [`Provider`] per configured endpoint, whole and
//! streamed completions, error mapping, and [`collect`].

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use octipus_core::classification::parse_retry_after;
use octipus_core::{ClassifiedError, RawError, classify};
use serde_json::Value;

use crate::args::parse_tool_call_arguments;
pub use crate::wire::Dialect;
use crate::wire::{self, Decoder, fail};
use crate::{Completion, Request, StreamChunk, ToolCall, Usage};

/// Node's `ANTHROPIC_VERSION`.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Node: 120 s for a whole request; a stream may run longer as long as bytes keep coming.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(2);
const IDLE_TIMEOUT: Duration = Duration::from_mins(3);
/// Node keeps the first 500 characters of an error body.
const ERROR_BODY_CHARS: usize = 500;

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
}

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
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .redirect(same_origin_redirects())
            .build()
            .map_err(|e| transport(&e, &name))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            name,
            dialect,
            api_key: api_key.filter(|k| !k.is_empty()),
            http,
            request_timeout: REQUEST_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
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

    async fn send(
        &self,
        req: &Request,
        stream: bool,
    ) -> Result<reqwest::Response, ClassifiedError> {
        let url = format!("{}{}", self.base_url, self.dialect.path());
        let mut rb = self
            .http
            .post(url)
            .json(&wire::body(self.dialect, &self.name, req, stream));
        if !stream {
            rb = rb.timeout(self.request_timeout);
        }
        if let Some(key) = &self.api_key {
            rb = match self.dialect {
                Dialect::Anthropic => rb.header("x-api-key", key),
                Dialect::OpenAi | Dialect::Ollama => rb.bearer_auth(key),
            };
        }
        if self.dialect == Dialect::Anthropic {
            rb = rb.header("anthropic-version", ANTHROPIC_VERSION);
        }
        let answer = async {
            let resp = rb.send().await.map_err(|e| transport(&e, &self.name))?;
            if resp.status().is_success() {
                return Ok(resp);
            }
            Err(self.http_error(resp).await)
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
                Err(classify(
                    &RawError {
                        message: format!(
                            "Request timed out after {}s",
                            self.request_timeout.as_secs()
                        ),
                        code: "ETIMEDOUT".to_owned(),
                        ..RawError::default()
                    },
                    Some(&self.name),
                ))
            })
    }

    /// A non-2xx answer, worded like the Node client of the dialect (the
    /// `OpenAI` SDK's `"{status} {error.message}"`, the raw body otherwise).
    async fn http_error(&self, resp: reqwest::Response) -> ClassifiedError {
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
        let message = match self.dialect {
            Dialect::OpenAi => match err.and_then(|e| e["message"].as_str()) {
                Some(m) => format!("{status} {m}"),
                None if text.is_empty() => format!("{status} status code (no body)"),
                None => format!("{status} {text}"),
            },
            Dialect::Anthropic | Dialect::Ollama => {
                let head: String = text.chars().take(ERROR_BODY_CHARS).collect();
                if !head.is_empty() {
                    head
                } else if self.dialect == Dialect::Anthropic {
                    format!("HTTP {status}")
                } else {
                    "Ollama native API error".to_owned()
                }
            }
        };
        classify(
            &RawError {
                message,
                code,
                status: Some(status),
                retry_after_ms,
            },
            Some(&self.name),
        )
    }

    /// One whole completion.
    ///
    /// # Errors
    /// Transport failure, non-2xx answer, unparsable body or tool arguments,
    /// each classified.
    pub async fn complete(&self, req: &Request) -> Result<Completion, ClassifiedError> {
        let start = Instant::now();
        let resp = self.send(req, false).await?;
        let text = resp.text().await.map_err(|e| transport(&e, &self.name))?;
        let data: Value = serde_json::from_str(&text)
            .map_err(|e| fail(format!("Provider returned invalid JSON: {e}"), &self.name))?;
        wire::completion(self.dialect, &self.name, req, &data, elapsed_ms(start))
    }

    /// A streamed completion; read it with [`ChunkStream::next`] or [`collect`].
    ///
    /// # Errors
    /// Transport failure or non-2xx answer before the first byte, classified.
    pub async fn stream(&self, req: &Request) -> Result<ChunkStream, ClassifiedError> {
        let response = self.send(req, true).await?;
        Ok(ChunkStream {
            provider: self.name.clone(),
            sse: self.dialect != Dialect::Ollama,
            // Node's Anthropic parser joins `data:` lines without a separator; SSE (OpenAI SDK) with `\n`.
            data_sep: if self.dialect == Dialect::Anthropic {
                ""
            } else {
                "\n"
            },
            decoder: Decoder::new(self.dialect),
            response,
            idle: self.idle_timeout,
            buf: Vec::new(),
            pending: VecDeque::new(),
            ended: false,
        })
    }
}

/// Follow redirects only within the origin of the request: the API key rides
/// in `x-api-key` / `Authorization`, and reqwest strips only the latter when a
/// redirect leaves the host. A cross-origin redirect stops and surfaces as the
/// 3xx error.
fn same_origin_redirects() -> reqwest::redirect::Policy {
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
fn transport(err: &reqwest::Error, provider: &str) -> ClassifiedError {
    let mut chain = vec![err.to_string()];
    let mut code = "";
    let mut source = std::error::Error::source(err);
    while let Some(e) = source {
        let text = e.to_string();
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            code = match io.kind() {
                std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted => {
                    "ECONNRESET"
                }
                std::io::ErrorKind::TimedOut => "ETIMEDOUT",
                _ => code,
            };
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
    response: reqwest::Response,
    idle: Duration,
    buf: Vec<u8>,
    pending: VecDeque<StreamChunk>,
    ended: bool,
}

impl ChunkStream {
    /// The next chunk; `None` once the stream ended. After an error the stream
    /// is over. A body that stops without its terminal marker simply ends, as
    /// in Node: what arrived is what the caller gets.
    pub async fn next(&mut self) -> Option<Result<StreamChunk, ClassifiedError>> {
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
            match tokio::time::timeout(self.idle, self.response.chunk()).await {
                Ok(Ok(Some(bytes))) => self.buf.extend(bytes.iter().filter(|&&b| b != b'\r')),
                Ok(Ok(None)) => {
                    let rest = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
                    if let Err(e) = self.decode(&rest) {
                        return Some(Err(self.end_with(e)));
                    }
                    self.finish();
                }
                Ok(Err(e)) => return Some(Err(self.end_with(transport(&e, &self.provider)))),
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
        let at = self.buf.windows(sep.len()).position(|w| w == sep)?;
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
/// and their arguments parsed, last usage/model/finish reason kept.
/// `on_delta` sees each text fragment as it arrives.
///
/// # Errors
/// The stream failed, or an assembled tool call's arguments are not JSON.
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
                match (&d.name, &last_key) {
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
        if let Some(id) = chunk.request_id {
            request_id = Some(id);
        }
        if let Some(reason) = chunk.finish_reason {
            finish_reason = Some(reason);
        }
    }
    let tool_calls = calls
        .into_iter()
        .map(|(id, name, args)| {
            let arguments = parse_tool_call_arguments(&args, &name, &stream.provider)?;
            Ok(ToolCall {
                id,
                name,
                arguments,
            })
        })
        .collect::<Result<_, ClassifiedError>>()?;
    Ok(Completion {
        content,
        tool_calls,
        finish_reason: finish_reason.unwrap_or_else(|| "stop".into()),
        usage,
        model,
        request_id,
        latency_ms: elapsed_ms(start),
    })
}

#[cfg(test)]
mod tests {
    use super::sse_data;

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
