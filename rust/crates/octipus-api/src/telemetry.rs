//! OTLP trace export (docs/OBSERVABILITY.md, "Tracing (OpenTelemetry)").
//!
//! Off by default. The standard `OTEL_*` variables switch it on, as in Node
//! (`src/core/tracing.ts` at v0.8.0); this module reads them, builds the
//! exporter and returns the `tracing` layer that turns the spans of
//! [`octipus_core::telemetry::TARGET`] into OpenTelemetry spans. That layer
//! sees no other target, and [`not_exported`] keeps those spans out of the
//! log layers. Spans go as OTLP/HTTP JSON through the workspace's `reqwest`
//! client.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use octipus_core::config::Env;
use octipus_core::telemetry::TARGET;
use opentelemetry::trace::{SpanContext, TraceContextExt as _, TracerProvider as _};
use opentelemetry::{Context, KeyValue};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{Protocol, WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider, SpanData, SpanExporter,
    SpanLimits, Tracer,
};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{FilterFn, Targets};
use tracing_subscriber::registry::LookupSpan;

/// How long shutdown waits for the last spans before giving up on them.
pub const SHUTDOWN_FLUSH: Duration = Duration::from_millis(1500);

/// What the environment asks for (Node's `tracingConfigFromEnv`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TracingConfig {
    pub enabled: bool,
    /// Why it is on or off, for the boot log line.
    pub reason: &'static str,
    /// A configuration this build cannot honour: tracing is then off and
    /// the process boots.
    pub error: Option<String>,
    /// Settings that were ignored while tracing stays on.
    pub warnings: Vec<String>,
    /// Continue a caller's `traceparent` (`OCTIPUS_TRACE_TRUST_INBOUND=true`).
    pub trust_inbound: bool,
    /// Send `traceparent` on webhook deliveries (`OCTIPUS_TRACE_PROPAGATE_OUTBOUND=true`).
    pub propagate_outbound: bool,
}

fn var<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
    env.get(key).map(|v| v.trim()).filter(|v| !v.is_empty())
}

fn truthy(env: &Env, key: &str) -> bool {
    var(env, key).is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Read the standard variables. Tracing is on when an OTLP endpoint is set
/// (`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` or `OTEL_EXPORTER_OTLP_ENDPOINT`) or
/// `OTEL_TRACES_EXPORTER` lists `otlp`; `OTEL_SDK_DISABLED=true` and
/// `OTEL_TRACES_EXPORTER=none` win over both. An exporter list without
/// `otlp` and the `grpc` protocol leave it off with `error` set. Never fails.
#[must_use]
pub fn config_from_env(env: &Env) -> TracingConfig {
    let mut config = TracingConfig {
        enabled: false,
        reason: "no OTLP endpoint configured",
        error: None,
        warnings: Vec::new(),
        trust_inbound: truthy(env, "OCTIPUS_TRACE_TRUST_INBOUND"),
        propagate_outbound: truthy(env, "OCTIPUS_TRACE_PROPAGATE_OUTBOUND"),
    };
    if truthy(env, "OTEL_SDK_DISABLED") {
        config.reason = "OTEL_SDK_DISABLED=true";
        return config;
    }
    let raw = var(env, "OTEL_TRACES_EXPORTER").unwrap_or_default();
    let exporters: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if exporters.iter().any(|e| e == "none") {
        config.reason = "OTEL_TRACES_EXPORTER=none";
        return config;
    }
    let otlp = exporters.iter().any(|e| e == "otlp");
    if !exporters.is_empty() && !otlp {
        config.reason = "unsupported exporter";
        config.error = Some(format!(
            "OTEL_TRACES_EXPORTER={raw} is not supported (only \"otlp\" or \"none\"): tracing is off"
        ));
        return config;
    }
    let ignored: Vec<&str> = exporters
        .iter()
        .filter(|e| *e != "otlp")
        .map(String::as_str)
        .collect();
    if !ignored.is_empty() {
        config.warnings.push(format!(
            "OTEL_TRACES_EXPORTER: ignoring {}; spans go to OTLP only",
            ignored.join(", ")
        ));
    }
    let protocol = var(env, "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL")
        .or_else(|| var(env, "OTEL_EXPORTER_OTLP_PROTOCOL"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let endpoint = var(env, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some()
        || var(env, "OTEL_EXPORTER_OTLP_ENDPOINT").is_some();
    if !otlp && !endpoint {
        return config;
    }
    if protocol == "grpc" {
        config.reason = "unsupported protocol";
        config.error = Some(
            "OTEL_EXPORTER_OTLP_PROTOCOL=grpc is not supported (traces go over OTLP/HTTP, port 4318): tracing is off"
                .into(),
        );
        return config;
    }
    if protocol == "http/protobuf" {
        config.warnings.push(
            "OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf: spans are sent as OTLP/HTTP JSON, which collectors accept on the same port"
                .into(),
        );
    }
    config.enabled = true;
    config.reason = if endpoint {
        "OTLP endpoint configured"
    } else {
        "OTEL_TRACES_EXPORTER=otlp"
    };
    config
}

/// The traces URL: the per-signal one as is, the generic one plus
/// `/v1/traces`, else the local collector.
#[must_use]
pub fn traces_url(env: &Env) -> String {
    if let Some(url) = var(env, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") {
        return url.to_owned();
    }
    if let Some(url) = var(env, "OTEL_EXPORTER_OTLP_ENDPOINT") {
        return format!("{}/v1/traces", url.trim_end_matches('/'));
    }
    "http://localhost:4318/v1/traces".to_owned()
}

/// `key=value,key2=value2`, values URL-encoded, as the header and resource
/// variables are written.
fn key_values(raw: Option<&str>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in raw.unwrap_or_default().split(',') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        out.push((
            key.to_owned(),
            percent_decode(value).unwrap_or_else(|| value.to_owned()),
        ));
    }
    out
}

/// `decodeURIComponent`: `None` for a malformed escape or invalid UTF-8, and
/// the value is then used as written.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn number(env: &Env, key: &str) -> Option<f64> {
    var(env, key)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn count(env: &Env, keys: &[&str], default: u32) -> u32 {
    keys.iter()
        .find_map(|k| number(env, k))
        .map_or(default, |n| {
            // Saturating: a limit above u32::MAX is as good as none.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let n = n.min(f64::from(u32::MAX)) as u32;
            n
        })
}

/// `OTEL_TRACES_SAMPLER` / `_ARG` (default `parentbased_always_on`); an
/// unknown sampler is said and the default used.
fn sampler(env: &Env, warnings: &mut Vec<String>) -> Sampler {
    let name = var(env, "OTEL_TRACES_SAMPLER")
        .unwrap_or("parentbased_always_on")
        .to_ascii_lowercase();
    let ratio = number(env, "OTEL_TRACES_SAMPLER_ARG")
        .filter(|r| *r <= 1.0)
        .unwrap_or(1.0);
    match name.as_str() {
        "always_on" => Sampler::AlwaysOn,
        "always_off" => Sampler::AlwaysOff,
        "traceidratio" => Sampler::TraceIdRatioBased(ratio),
        "parentbased_always_off" => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
        "parentbased_traceidratio" => {
            Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio)))
        }
        "parentbased_always_on" => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
        other => {
            warnings.push(format!(
                "OTEL_TRACES_SAMPLER={other} is not one this build knows: using parentbased_always_on"
            ));
            Sampler::ParentBased(Box::new(Sampler::AlwaysOn))
        }
    }
}

fn span_limits(env: &Env) -> SpanLimits {
    let d = SpanLimits::default();
    SpanLimits {
        max_attributes_per_span: count(
            env,
            &[
                "OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT",
                "OTEL_ATTRIBUTE_COUNT_LIMIT",
            ],
            d.max_attributes_per_span,
        ),
        max_events_per_span: count(env, &["OTEL_SPAN_EVENT_COUNT_LIMIT"], d.max_events_per_span),
        max_links_per_span: count(env, &["OTEL_SPAN_LINK_COUNT_LIMIT"], d.max_links_per_span),
        max_attributes_per_event: count(
            env,
            &["OTEL_SPAN_ATTRIBUTE_PER_EVENT_COUNT_LIMIT"],
            d.max_attributes_per_event,
        ),
        max_attributes_per_link: count(
            env,
            &["OTEL_SPAN_ATTRIBUTE_PER_LINK_COUNT_LIMIT"],
            d.max_attributes_per_link,
        ),
    }
}

/// At most one warning per message a minute, saying how many were held back:
/// a collector that is down fails every export.
fn warn_limited(message: &str) {
    static WARNED: Mutex<Option<HashMap<String, (Instant, u64)>>> = Mutex::new(None);
    let mut guard = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    let seen = guard.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    match seen.get_mut(message) {
        Some((at, held)) if now.duration_since(*at) < Duration::from_mins(1) => *held += 1,
        last => {
            let held = last.map_or(0, |(_, held)| *held);
            seen.insert(message.to_owned(), (now, 0));
            drop(guard);
            if held > 0 {
                tracing::warn!(suppressed_since_last = held, "OpenTelemetry: {message}");
            } else {
                tracing::warn!("OpenTelemetry: {message}");
            }
        }
    }
}

/// The OTLP exporter, with its failures logged (rate-limited) instead of
/// lost.
#[derive(Debug)]
struct Logged<E>(E);

impl<E: SpanExporter> SpanExporter for Logged<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let result = self.0.export(batch).await;
        if let Err(err) = &result {
            warn_limited(&format!("exporting spans failed: {err}"));
        }
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.0.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.0.force_flush()
    }

    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.0.set_resource(resource);
    }
}

/// The exporter's HTTP client: the workspace's `reqwest` (its TLS and proxy
/// settings), run on the server's runtime. The batch processor exports from
/// a thread of its own, so each request is spawned onto `runtime`.
#[derive(Debug, Clone)]
struct Client {
    client: reqwest::Client,
    runtime: tokio::runtime::Handle,
}

#[async_trait::async_trait]
impl HttpClient for Client {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let client = self.client.clone();
        let (parts, body) = request.into_parts();
        let sent = self.runtime.spawn(async move {
            let response = client
                .request(parts.method, parts.uri.to_string())
                .headers(parts.headers)
                .body(body)
                .send()
                .await?;
            let mut out = Response::builder().status(response.status());
            if let Some(headers) = out.headers_mut() {
                headers.extend(response.headers().clone());
            }
            let bytes = response.bytes().await?;
            Ok::<_, HttpError>(out.body(bytes)?)
        });
        sent.await?
    }
}

/// Tracing switched on: the provider, kept for the shutdown flush.
pub struct Telemetry {
    provider: SdkTracerProvider,
    tracer: Tracer,
}

/// What [`init`] found: the configuration (to log once the subscriber is
/// installed) and, when tracing is on, its provider.
pub struct Init {
    pub config: TracingConfig,
    pub telemetry: Option<Telemetry>,
}

static TRUST_INBOUND: AtomicBool = AtomicBool::new(false);
static PROPAGATE_OUTBOUND: AtomicBool = AtomicBool::new(false);

/// Read the environment and, when it switches tracing on, build the OTLP
/// exporter. Call within the server's runtime, before the subscriber is
/// installed; nothing is logged here (see [`Init::log`]).
#[must_use]
pub fn init(env: &Env) -> Init {
    let mut config = config_from_env(env);
    if !config.enabled {
        return Init {
            config,
            telemetry: None,
        };
    }
    let mut warnings = Vec::new();
    match provider(env, &mut warnings) {
        Ok(provider) => {
            config.warnings.extend(warnings);
            // Set once at boot, only ever switched on.
            if config.trust_inbound {
                TRUST_INBOUND.store(true, Ordering::Relaxed);
            }
            if config.propagate_outbound {
                PROPAGATE_OUTBOUND.store(true, Ordering::Relaxed);
            }
            let tracer = provider.tracer("octipus");
            Init {
                config,
                telemetry: Some(Telemetry { provider, tracer }),
            }
        }
        Err(err) => {
            config.enabled = false;
            config.reason = "exporter not built";
            config.error = Some(format!("The OTLP exporter could not be built: {err}"));
            Init {
                config,
                telemetry: None,
            }
        }
    }
}

fn provider(env: &Env, warnings: &mut Vec<String>) -> Result<SdkTracerProvider, String> {
    let timeout = number(env, "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT")
        .or_else(|| number(env, "OTEL_EXPORTER_OTLP_TIMEOUT"))
        .map_or(Duration::from_secs(10), |ms| {
            Duration::from_secs_f64(ms.min(3_600_000.0) / 1000.0)
        });
    let compression = var(env, "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION")
        .or_else(|| var(env, "OTEL_EXPORTER_OTLP_COMPRESSION"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut headers: HashMap<String, String> = key_values(var(env, "OTEL_EXPORTER_OTLP_HEADERS"))
        .into_iter()
        .collect();
    headers.extend(key_values(var(env, "OTEL_EXPORTER_OTLP_TRACES_HEADERS")));
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    let runtime = tokio::runtime::Handle::try_current().map_err(|e| e.to_string())?;
    let mut exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpJson)
        .with_endpoint(traces_url(env))
        .with_timeout(timeout)
        .with_headers(headers)
        .with_http_client(Client { client, runtime });
    if compression == "gzip" {
        exporter = exporter.with_compression(opentelemetry_otlp::Compression::Gzip);
    }
    let exporter = exporter.build().map_err(|e| e.to_string())?;
    let mut resource = vec![
        KeyValue::new("service.name", "octipus"),
        KeyValue::new(
            "service.version",
            crate::routes::plugin_market::index::app_version(),
        ),
    ];
    for (key, value) in key_values(var(env, "OTEL_RESOURCE_ATTRIBUTES")) {
        resource.push(KeyValue::new(key, value));
    }
    if let Some(name) = var(env, "OTEL_SERVICE_NAME") {
        resource.push(KeyValue::new("service.name", name.to_owned()));
    }
    let processor = BatchSpanProcessor::builder(Logged(exporter))
        .with_batch_config(BatchConfigBuilder::default().build())
        .build();
    Ok(SdkTracerProvider::builder()
        .with_span_processor(processor)
        .with_sampler(sampler(env, warnings))
        .with_span_limits(span_limits(env))
        .with_resource(
            opentelemetry_sdk::Resource::builder_empty()
                .with_attributes(resource)
                .build(),
        )
        .build())
}

impl Init {
    /// The boot lines, once the subscriber is installed.
    pub fn log(&self) {
        let c = &self.config;
        if let Some(error) = &c.error {
            tracing::error!(reason = c.reason, "{error}");
        } else if c.enabled {
            for warning in &c.warnings {
                tracing::warn!("{warning}");
            }
            tracing::info!(reason = c.reason, "Tracing on: exporting spans over OTLP");
        } else {
            tracing::debug!(reason = c.reason, "Tracing off");
        }
    }
}

impl Telemetry {
    /// The `tracing` layer that exports the spans of
    /// [`octipus_core::telemetry::TARGET`], and only those. No source
    /// location, thread, target, level or timing fields: a span's attributes
    /// are exactly what its constructor declares.
    #[must_use]
    pub fn layer<S>(&self) -> impl Layer<S> + use<S>
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        exporting(self.tracer.clone())
    }

    /// Flush and stop the exporter, bounded by [`SHUTDOWN_FLUSH`]: a
    /// collector that is down never holds up the process. Spans not out by
    /// then are dropped.
    pub async fn shutdown(self) {
        let provider = self.provider;
        let flushed =
            tokio::task::spawn_blocking(move || provider.shutdown_with_timeout(SHUTDOWN_FLUSH));
        match tokio::time::timeout(SHUTDOWN_FLUSH + Duration::from_millis(250), flushed).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => tracing::warn!(%err, "Flushing spans at shutdown failed"),
            Ok(Err(err)) => tracing::warn!(%err, "Flushing spans at shutdown failed"),
            Err(_) => tracing::warn!(
                timeout_ms = SHUTDOWN_FLUSH.as_millis(),
                "Spans not flushed at shutdown: the collector did not answer in time"
            ),
        }
    }
}

/// The layer of [`Telemetry::layer`], for any tracer.
fn exporting<S>(tracer: Tracer) -> impl Layer<S> + use<S>
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    tracing_opentelemetry::layer()
        .with_tracer(tracer)
        .with_location(false)
        .with_threads(false)
        .with_target(false)
        .with_level(false)
        .with_tracked_inactivity(false)
        .with_error_fields_to_exceptions(false)
        .with_error_events_to_status(false)
        .with_error_events_to_exceptions(false)
        .with_error_records_to_exceptions(false)
        .with_filter(Targets::new().with_target(TARGET, tracing::Level::TRACE))
}

/// The filter for the log layers: they never see an exported span.
#[must_use]
pub fn not_exported() -> FilterFn<impl Fn(&tracing::Metadata<'_>) -> bool> {
    FilterFn::new(|meta: &tracing::Metadata<'_>| meta.target() != TARGET)
}

/// Tie a server span to the caller's W3C `traceparent`. By default the
/// header is not trusted (it is read before authentication): the request
/// starts a trace of its own, with a link to the caller's context. With
/// `OCTIPUS_TRACE_TRUST_INBOUND=true` the request continues that trace.
pub fn inbound(span: &Span, traceparent: Option<&str>) {
    let Some(context) = traceparent.and_then(parse_traceparent) else {
        return;
    };
    if TRUST_INBOUND.load(Ordering::Relaxed) {
        let _ = span.set_parent(Context::new().with_remote_span_context(context));
    } else {
        span.add_link(context);
    }
}

/// The `traceparent` to send on a webhook delivery from `span`, when
/// `OCTIPUS_TRACE_PROPAGATE_OUTBOUND=true`. Never `tracestate`: it can hold
/// whatever an inbound caller put there.
#[must_use]
pub fn outbound_traceparent(span: &Span) -> Option<String> {
    if !PROPAGATE_OUTBOUND.load(Ordering::Relaxed) {
        return None;
    }
    let context = span.context();
    let span_context = context.span().span_context().clone();
    span_context.is_valid().then(|| {
        format!(
            "00-{}-{}-{:02x}",
            span_context.trace_id(),
            span_context.span_id(),
            span_context.trace_flags().to_u8()
        )
    })
}

/// A W3C `traceparent` (version `00`): the remote span it names.
fn parse_traceparent(value: &str) -> Option<SpanContext> {
    use opentelemetry::trace::{SpanId, TraceFlags, TraceId, TraceState};
    let mut parts = value.trim().split('-');
    let (version, trace, span, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if version != "00"
        || parts.next().is_some()
        || trace.len() != 32
        || span.len() != 16
        || flags.len() != 2
    {
        return None;
    }
    let trace = TraceId::from_hex(trace).ok()?;
    let span = SpanId::from_hex(span).ok()?;
    let flags = u8::from_str_radix(flags, 16).ok()?;
    let context = SpanContext::new(
        trace,
        span,
        TraceFlags::new(flags & 1),
        true,
        TraceState::default(),
    );
    context.is_valid().then_some(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn tracing_is_off_unless_an_endpoint_or_otlp_is_asked_for() {
        let c = config_from_env(&env(&[]));
        assert!(!c.enabled);
        assert_eq!(c.reason, "no OTLP endpoint configured");
        for on in [
            env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c:4318")]),
            env(&[(
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "http://c:4318/v1/traces",
            )]),
            env(&[("OTEL_TRACES_EXPORTER", "otlp")]),
        ] {
            assert!(config_from_env(&on).enabled, "{on:?}");
        }
        for (off, reason) in [
            (
                env(&[
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c"),
                    ("OTEL_SDK_DISABLED", "TRUE"),
                ]),
                "OTEL_SDK_DISABLED=true",
            ),
            (
                env(&[
                    ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c"),
                    ("OTEL_TRACES_EXPORTER", "otlp,none"),
                ]),
                "OTEL_TRACES_EXPORTER=none",
            ),
        ] {
            let c = config_from_env(&off);
            assert!(!c.enabled);
            assert_eq!(c.reason, reason);
            assert!(c.error.is_none());
        }
    }

    #[test]
    fn unsupported_settings_leave_tracing_off_with_an_error_or_warn() {
        let c = config_from_env(&env(&[("OTEL_TRACES_EXPORTER", "console")]));
        assert!(!c.enabled);
        assert!(c.error.unwrap().contains("not supported"));
        let c = config_from_env(&env(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c"),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
        ]));
        assert!(!c.enabled);
        assert!(c.error.unwrap().contains("grpc"));
        let c = config_from_env(&env(&[
            ("OTEL_TRACES_EXPORTER", "otlp,console"),
            ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/protobuf"),
        ]));
        assert!(c.enabled);
        assert_eq!(c.warnings.len(), 2, "{:?}", c.warnings);
    }

    #[test]
    fn urls_headers_and_flags() {
        assert_eq!(traces_url(&env(&[])), "http://localhost:4318/v1/traces");
        assert_eq!(
            traces_url(&env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c:4318/")])),
            "http://c:4318/v1/traces"
        );
        assert_eq!(
            traces_url(&env(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://c:4318"),
                ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://t/x"),
            ])),
            "http://t/x"
        );
        assert_eq!(
            key_values(Some("authorization=Bearer%20abc, x=1,bad,=v,raw=100%")),
            vec![
                ("authorization".to_owned(), "Bearer abc".to_owned()),
                ("x".to_owned(), "1".to_owned()),
                ("raw".to_owned(), "100%".to_owned())
            ]
        );
        let c = config_from_env(&env(&[
            ("OCTIPUS_TRACE_TRUST_INBOUND", "true"),
            ("OCTIPUS_TRACE_PROPAGATE_OUTBOUND", "yes"),
        ]));
        assert!(c.trust_inbound);
        assert!(!c.propagate_outbound);
    }

    #[test]
    fn samplers_and_traceparents() {
        let mut warnings = Vec::new();
        assert!(matches!(
            sampler(
                &env(&[("OTEL_TRACES_SAMPLER", "always_off")]),
                &mut warnings
            ),
            Sampler::AlwaysOff
        ));
        assert!(matches!(
            sampler(
                &env(&[
                    ("OTEL_TRACES_SAMPLER", "parentbased_traceidratio"),
                    ("OTEL_TRACES_SAMPLER_ARG", "0.25")
                ]),
                &mut warnings
            ),
            Sampler::ParentBased(_)
        ));
        assert!(warnings.is_empty());
        let _ = sampler(
            &env(&[("OTEL_TRACES_SAMPLER", "jaeger_remote")]),
            &mut warnings,
        );
        assert_eq!(warnings.len(), 1);
        let ctx =
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01").unwrap();
        assert!(ctx.is_remote() && ctx.is_sampled());
        for bad in [
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7",
            "junk",
        ] {
            assert!(parse_traceparent(bad).is_none(), "{bad}");
        }
    }

    /// Collects what the provider exports, for the span tests.
    #[derive(Debug, Clone, Default)]
    struct Collected(std::sync::Arc<Mutex<Vec<SpanData>>>);

    impl SpanExporter for Collected {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(batch);
            Ok(())
        }
    }

    const MARK: &str = "MARKED-CONTENT-7f3a";
    const CALLER: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    /// One request through every kind of span, with marked content in the
    /// log events inside them: names, kinds, parents, the closed attribute
    /// list, the inbound and outbound rules, and nothing marked in a span.
    #[test]
    #[allow(clippy::too_many_lines)] // one request through every span kind
    fn spans_carry_their_shape_and_never_the_content() {
        use octipus_core::telemetry as t;
        use opentelemetry::trace::{SpanKind, Status};
        use tracing_subscriber::layer::SubscriberExt as _;

        let collected = Collected::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(collected.clone())
            .build();
        // The log layer as the binary installs it: it must see no span.
        let logged = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = std::sync::Arc::clone(&logged);
        let subscriber = tracing_subscriber::registry()
            .with(exporting(provider.tracer("test")))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(move || Line(std::sync::Arc::clone(&sink)))
                    .with_filter(not_exported()),
            );
        let mut outbound = Vec::new();
        tracing::subscriber::with_default(subscriber, || {
            for trust in [false, true] {
                TRUST_INBOUND.store(trust, Ordering::Relaxed);
                PROPAGATE_OUTBOUND.store(trust, Ordering::Relaxed);
                let server =
                    t::http_server("POST", Some("/api/chat"), "/api/chat?t=secret", "http");
                inbound(&server, Some(CALLER));
                server.in_scope(|| {
                    let run = t::agent_run(Some("run_1"), "session_1", "webchat", "user", None);
                    run.in_scope(|| {
                        let chat = t::chat("openai", "gpt-x", true, None);
                        chat.in_scope(|| tracing::info!(prompt = MARK, "sending {MARK}"));
                        t::record_chat_usage(
                            &chat,
                            &t::ChatUsage {
                                response_model: Some("gpt-x-2"),
                                input_tokens: 12,
                                output_tokens: 3,
                                cache_read_tokens: None,
                                estimated: false,
                            },
                        );
                        let tool = t::execute_tool(
                            "web__search",
                            Some("call_1"),
                            None,
                            "agent_1",
                            "general",
                        );
                        tool.in_scope(|| tracing::error!(error = MARK, "tool failed: {MARK}"));
                        t::fail(&tool, "ToolError");
                        let channel = t::channel_deliver("telegram", 2);
                        drop(channel);
                        let hook = t::webhook_deliver("POST", "hooks.example.com", "https");
                        outbound.push(outbound_traceparent(&hook));
                        t::record_client_status(&hook, 503);
                    });
                    t::record_outcome(&run, "success");
                });
                t::record_server_status(&server, 200);
            }
        });
        provider.force_flush().unwrap();
        let spans = collected.0.lock().unwrap().clone();
        assert_eq!(
            spans.len(),
            12,
            "{:#?}",
            spans.iter().map(|s| &s.name).collect::<Vec<_>>()
        );
        let named =
            |name: &str| -> Vec<&SpanData> { spans.iter().filter(|s| s.name == name).collect() };
        let caller = parse_traceparent(CALLER).unwrap();
        for (round, server) in named("POST /api/chat").into_iter().enumerate() {
            assert_eq!(server.span_kind, SpanKind::Server);
            if round == 0 {
                // Not trusted: a trace of its own, linked to the caller's.
                assert_ne!(server.span_context.trace_id(), caller.trace_id());
                assert_eq!(server.links.links.len(), 1);
                assert_eq!(
                    server.links.links[0].span_context.span_id(),
                    caller.span_id()
                );
            } else {
                assert_eq!(server.span_context.trace_id(), caller.trace_id());
                assert_eq!(server.parent_span_id, caller.span_id());
                assert!(server.links.links.is_empty());
            }
        }
        for run in named("agent.run") {
            let parent = spans
                .iter()
                .find(|s| s.span_context.span_id() == run.parent_span_id)
                .unwrap();
            assert_eq!(parent.name, "POST /api/chat");
            for child in [
                "chat gpt-x",
                "execute_tool web__search",
                "channel.deliver",
                "webhook.deliver",
            ] {
                assert!(
                    spans
                        .iter()
                        .any(|s| s.name == child && s.parent_span_id == run.span_context.span_id()),
                    "{child} under agent.run"
                );
            }
        }
        for name in ["chat gpt-x", "channel.deliver", "webhook.deliver"] {
            assert!(
                named(name).iter().all(|s| s.span_kind == SpanKind::Client),
                "{name}"
            );
        }
        for tool in named("execute_tool web__search") {
            assert!(matches!(tool.status, Status::Error { .. }));
            assert!(
                tool.attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == "error.type" && kv.value.as_str() == "ToolError")
            );
        }
        for hook in named("webhook.deliver") {
            assert!(
                hook.attributes
                    .iter()
                    .any(|kv| kv.key.as_str() == "error.type" && kv.value.as_str() == "503")
            );
        }
        // Off by default; opted in, the webhook span's own context.
        assert_eq!(outbound[0], None);
        let hook = named("webhook.deliver")[1];
        assert_eq!(
            outbound[1].as_deref(),
            Some(
                format!(
                    "00-{}-{}-01",
                    hook.span_context.trace_id(),
                    hook.span_context.span_id()
                )
                .as_str()
            )
        );
        for span in &spans {
            for kv in &span.attributes {
                assert!(
                    t::is_span_attribute(kv.key.as_str()),
                    "{}: {}",
                    span.name,
                    kv.key
                );
            }
            assert!(
                span.events.events.is_empty(),
                "{}: a log event became a span event",
                span.name
            );
            assert!(
                !format!("{span:?}").contains(MARK),
                "{} carries the marked content",
                span.name
            );
            assert!(
                !format!("{span:?}").contains("secret"),
                "{} carries the query",
                span.name
            );
        }
        // The logs still have their events, and none of the spans.
        let logged = logged.lock().unwrap().concat();
        assert!(logged.contains(MARK));
        assert!(
            !logged.contains("agent.run") && !logged.contains("session_1"),
            "{logged}"
        );
        TRUST_INBOUND.store(false, Ordering::Relaxed);
        PROPAGATE_OUTBOUND.store(false, Ordering::Relaxed);
    }

    struct Line(std::sync::Arc<Mutex<Vec<String>>>);

    impl std::io::Write for Line {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A collector on a local port: what each export request brought.
    async fn collector(
        answer: bool,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<(String, String, String)>,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 8192];
                    loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if body.len() < length {
                            continue;
                        }
                        let request_line = head.lines().next().unwrap_or_default().to_owned();
                        let _ = tx.send((request_line, head.to_ascii_lowercase(), body.to_owned()));
                        if answer {
                            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\ncontent-type: application/json\r\n\r\n{}").await;
                        } else {
                            // Never answers: shutdown must not wait for it.
                            std::future::pending::<()>().await;
                        }
                        return;
                    }
                });
            }
        });
        (url, rx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spans_reach_a_collector_and_shutdown_is_bounded() {
        use tracing_subscriber::layer::SubscriberExt as _;
        for answer in [true, false] {
            let (url, mut seen) = collector(answer).await;
            let init = init(&env(&[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", url.as_str()),
                ("OTEL_EXPORTER_OTLP_HEADERS", "x-collector-key=a%20b"),
                ("OTEL_SERVICE_NAME", "octipus-test"),
            ]));
            assert!(init.config.enabled, "{:?}", init.config);
            let telemetry = init.telemetry.unwrap();
            let subscriber = tracing_subscriber::registry().with(telemetry.layer());
            {
                let _default = tracing::subscriber::set_default(subscriber);
                let span =
                    octipus_core::telemetry::agent_run(Some("run_9"), "s", "api", "user", None);
                drop(span);
            }
            let started = Instant::now();
            telemetry.shutdown().await;
            assert!(
                started.elapsed() < SHUTDOWN_FLUSH + Duration::from_secs(1),
                "{:?}",
                started.elapsed()
            );
            let (line, head, body) = tokio::time::timeout(Duration::from_secs(5), seen.recv())
                .await
                .expect("the collector got the spans")
                .unwrap();
            assert!(line.starts_with("POST /v1/traces "), "{line}");
            assert!(head.contains("content-type: application/json"), "{head}");
            assert!(head.contains("x-collector-key: a b"), "{head}");
            assert!(
                body.contains("\"agent.run\"") && body.contains("run_9"),
                "{body}"
            );
            assert!(body.contains("octipus-test"), "{body}");
        }
    }
}
