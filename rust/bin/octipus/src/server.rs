//! HTTP endpoints owned by the Rust front.
//!
//! `/health` and `/metrics` are top-level on purpose: they are not part of the
//! Node contract (`/api/health`, `/api/metrics`), so they never shadow a route
//! the strangler proxy has to forward.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::Empty;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use octipus_core::Secret;
use prometheus::{HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry, TextEncoder};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// How long `/health` waits for the Node backend before reporting it down.
/// Same budget as Node's own `/api/metrics` probes.
const UPSTREAM_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Prometheus metrics of the front.
pub struct Metrics {
    registry: Registry,
    requests: IntCounterVec,
    duration: HistogramVec,
    upstream_errors: IntCounterVec,
}

impl Metrics {
    /// # Errors
    /// Only if a metric definition is invalid or registered twice.
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        // `route_kind` is `native` (served by Rust), `proxied` (forwarded to
        // Node) or `static` (web/dist); proxied and static arrive in phase 1c.
        let requests = IntCounterVec::new(
            Opts::new(
                "http_requests_total",
                "HTTP requests handled by the Rust front",
            ),
            &["route_kind", "status"],
        )?;
        let duration = HistogramVec::new(
            HistogramOpts::new(
                "http_request_duration_seconds",
                "Time to produce the response head",
            ),
            &["route_kind"],
        )?;
        let upstream_errors = IntCounterVec::new(
            Opts::new("upstream_errors_total", "Failed calls to the Node backend"),
            &["kind"],
        )?;
        registry.register(Box::new(requests.clone()))?;
        registry.register(Box::new(duration.clone()))?;
        registry.register(Box::new(upstream_errors.clone()))?;
        Ok(Self {
            registry,
            requests,
            duration,
            upstream_errors,
        })
    }

    fn render(&self) -> Result<String, prometheus::Error> {
        TextEncoder::new().encode_to_string(&self.registry.gather())
    }
}

/// Shared state of all handlers.
pub struct AppState {
    pub metrics: Metrics,
    pub metrics_token: Option<Secret>,
    /// `http://host:port/api/health/live` of the Node backend.
    upstream_live: Uri,
    client: Client<HttpConnector, Empty<Bytes>>,
}

impl AppState {
    /// # Errors
    /// If the upstream origin cannot be turned into a probe URL.
    pub fn new(
        metrics: Metrics,
        metrics_token: Option<Secret>,
        upstream: &Uri,
    ) -> Result<Self, axum::http::Error> {
        let mut parts = upstream.clone().into_parts();
        parts.path_and_query = Some("/api/health/live".parse()?);
        Ok(Self {
            metrics,
            metrics_token,
            upstream_live: Uri::from_parts(parts)?,
            client: Client::builder(TokioExecutor::new()).build_http(),
        })
    }

    async fn upstream_is_up(&self) -> bool {
        let probe = self.client.get(self.upstream_live.clone());
        let failure = match tokio::time::timeout(UPSTREAM_PROBE_TIMEOUT, probe).await {
            Ok(Ok(res)) if res.status().is_success() => return true,
            Ok(Ok(res)) => format!("status {}", res.status()),
            // `{:#}` includes the cause chain (hyper alone says only "Connect").
            Ok(Err(err)) => format!("{:#}", anyhow::Error::new(err)),
            Err(_) => "timed out".to_owned(),
        };
        self.metrics
            .upstream_errors
            .with_label_values(&["health_probe"])
            .inc();
        tracing::warn!(upstream = %self.upstream_live, %failure, "upstream health probe failed");
        false
    }
}

/// Routes served natively by Rust.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route_layer(middleware::from_fn_with_state(state.clone(), track_native))
        .with_state(state)
}

async fn track_native(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let res = next.run(req).await;
    let m = &state.metrics;
    m.duration
        .with_label_values(&["native"])
        .observe(started.elapsed().as_secs_f64());
    m.requests
        .with_label_values(&["native", res.status().as_str()])
        .inc();
    res
}

/// Liveness of the front plus reachability of the Node backend. Always 200:
/// the front itself is up if it answers.
async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let upstream = if state.upstream_is_up().await {
        "up"
    } else {
        "down"
    };
    Json(serde_json::json!({ "status": "ok", "upstream": upstream }))
}

/// Prometheus exposition, gated exactly like Node's `/api/metrics`
/// (src/api/routes/metrics.ts): 404 while `METRICS_TOKEN` is unset, otherwise
/// the token is required as `Authorization: Bearer …` or `?token=…`.
async fn metrics(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(expected) = &state.metrics_token else {
        return (
            StatusCode::NOT_FOUND,
            "metrics disabled (set METRICS_TOKEN to enable)",
        )
            .into_response();
    };
    if !presented_token(&headers, query.as_deref())
        .is_some_and(|t| secure_compare(&t, expected.expose()))
    {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    match state.metrics.render() {
        Ok(body) => (
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static(prometheus::TEXT_FORMAT),
            )],
            body,
        )
            .into_response(),
        Err(err) => {
            tracing::error!(%err, "rendering metrics failed");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Node: the bearer header wins when it starts with `Bearer `, else `?token=`.
/// An empty token counts as absent.
fn presented_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let token = match auth.strip_prefix("Bearer ") {
        Some(t) => t.to_owned(),
        None => serde_urlencoded::from_str::<Vec<(String, String)>>(query.unwrap_or_default())
            .unwrap_or_default()
            .into_iter()
            .find_map(|(k, v)| (k == "token").then_some(v))
            .unwrap_or_default(),
    };
    (!token.is_empty()).then_some(token)
}

/// Constant-time comparison that also hides the length, as Node's
/// `secureCompare` does: compare SHA-256 digests.
fn secure_compare(a: &str, b: &str) -> bool {
    Sha256::digest(a).ct_eq(&Sha256::digest(b)).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    fn app(token: Option<&str>, upstream: &str) -> Router {
        let state = AppState::new(
            Metrics::new().unwrap(),
            token.map(Secret::new),
            &upstream.parse().unwrap(),
        )
        .unwrap();
        router(Arc::new(state))
    }

    async fn call(app: &Router, uri: &str, auth: Option<&str>) -> (StatusCode, String) {
        let mut req = Request::get(uri);
        if let Some(a) = auth {
            req = req.header(header::AUTHORIZATION, a);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    /// An origin on which nothing listens.
    async fn dead_origin() -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    #[tokio::test]
    async fn metrics_is_404_without_a_configured_token() {
        let app = app(None, &dead_origin().await);
        let (status, body) = call(&app, "/metrics", Some("Bearer anything")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, "metrics disabled (set METRICS_TOKEN to enable)");
    }

    #[tokio::test]
    async fn metrics_rejects_missing_or_wrong_tokens() {
        let app = app(Some("s3cret"), &dead_origin().await);
        for (uri, auth) in [
            ("/metrics", None),
            ("/metrics", Some("Bearer wrong")),
            ("/metrics", Some("Bearer ")),
            ("/metrics?token=wrong", None),
            ("/metrics?token=", None),
            // A non-Bearer header falls back to the query, like Node.
            ("/metrics", Some("Basic s3cret")),
            // The header wins over a correct query token.
            ("/metrics?token=s3cret", Some("Bearer wrong")),
        ] {
            let (status, body) = call(&app, uri, auth).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::UNAUTHORIZED, "unauthorized"),
                "{uri} {auth:?}"
            );
        }
    }

    #[tokio::test]
    async fn metrics_accepts_bearer_or_query_token_and_counts_requests() {
        let app = app(Some("s3cret"), &dead_origin().await);
        let (status, _) = call(&app, "/metrics?token=s3cret", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(&app, "/metrics", Some("Bearer s3cret")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains(r#"http_requests_total{route_kind="native",status="200"} 1"#),
            "{body}"
        );
        assert!(
            body.contains("http_request_duration_seconds_bucket"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn health_reports_upstream_down_and_counts_the_error() {
        let app = app(Some("t"), &dead_origin().await);
        let (status, body) = call(&app, "/health", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"status":"ok","upstream":"down"}"#);
        let (_, metrics) = call(&app, "/metrics", Some("Bearer t")).await;
        assert!(
            metrics.contains(r#"upstream_errors_total{kind="health_probe"} 1"#),
            "{metrics}"
        );
    }

    #[tokio::test]
    async fn health_reports_upstream_up_when_node_live_probe_succeeds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let node = Router::new().route("/api/health/live", get(|| async { "ok" }));
        tokio::spawn(async move { axum::serve(listener, node).await });

        let (status, body) = call(&app(None, &origin), "/health", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"status":"ok","upstream":"up"}"#);
    }

    #[test]
    fn secure_compare_matches_only_equal_strings() {
        assert!(secure_compare("abc", "abc"));
        assert!(!secure_compare("abc", "abd"));
        assert!(!secure_compare("abc", "abcd"));
    }

    #[tokio::test]
    async fn metrics_query_decoding_and_header_precedence_match_node() {
        let app = app(Some("test token+encoded"), "http://127.0.0.1:1");
        for (uri, auth, expected) in [
            ("/metrics?token=test+token%2Bencoded", None, StatusCode::OK),
            (
                "/metrics?token=test%20token%2Bencoded",
                Some("Basic ignored"),
                StatusCode::OK,
            ),
            (
                "/metrics?token=wrong&token=test+token%2Bencoded",
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "/metrics?token=test+token%2Bencoded&token=wrong",
                None,
                StatusCode::OK,
            ),
            (
                "/metrics?token=test+token%2Bencoded",
                Some("Bearer "),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "/metrics?token=wrong",
                Some("Bearer test token+encoded"),
                StatusCode::OK,
            ),
            (
                "/metrics",
                Some("bearer test token+encoded"),
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            assert_eq!(call(&app, uri, auth).await.0, expected, "{uri} {auth:?}");
        }
    }

    #[tokio::test]
    async fn health_treats_non_success_status_as_down_without_following_redirects() {
        for upstream_status in [
            StatusCode::NO_CONTENT,
            StatusCode::FOUND,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}/", listener.local_addr().unwrap());
            let node = Router::new().route(
                "/api/health/live",
                get(move || async move { upstream_status }),
            );
            let task = tokio::spawn(async move { axum::serve(listener, node).await });
            let app = app(Some("test-token"), &origin);
            let (status, body) = call(&app, "/health", None).await;
            task.abort();
            let _ = task.await;
            assert_eq!(status, StatusCode::OK);
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                body["upstream"],
                if upstream_status.is_success() {
                    "up"
                } else {
                    "down"
                }
            );
            let (_, metrics) = call(&app, "/metrics?token=test-token", None).await;
            assert_eq!(
                metrics.contains("upstream_errors_total{kind=\"health_probe\"} 1"),
                !upstream_status.is_success()
            );
        }
    }

    #[tokio::test]
    async fn health_times_out_when_upstream_never_sends_headers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let node = Router::new().route(
            "/api/health/live",
            get(|| async { std::future::pending::<StatusCode>().await }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, node).await });
        let app = app(Some("test-token"), &origin);
        let result =
            tokio::time::timeout(Duration::from_secs(15), call(&app, "/health", None)).await;
        task.abort();
        let _ = task.await;
        let (status, body) = result.expect("health probe must have a bounded timeout");
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("\"upstream\":\"down\""), "{body}");
        let (_, metrics) = call(&app, "/metrics?token=test-token", None).await;
        assert!(metrics.contains("upstream_errors_total{kind=\"health_probe\"} 1"));
    }

    #[tokio::test]
    async fn metrics_content_type_status_counters_and_registry_isolation() {
        let app = app(Some("test-token"), "http://127.0.0.1:1");
        assert_eq!(
            call(&app, "/metrics", None).await.0,
            StatusCode::UNAUTHORIZED
        );
        let res = app
            .clone()
            .oneshot(
                Request::get("/metrics?token=test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.headers()[header::CONTENT_TYPE], prometheus::TEXT_FORMAT);
        let (_, metrics) = call(&app, "/metrics?token=test-token", None).await;
        assert!(metrics.contains("http_requests_total{route_kind=\"native\",status=\"401\"} 1"));
        assert!(metrics.contains("http_request_duration_seconds_count{route_kind=\"native\"} 2"));
        let fresh = super::tests::app(Some("test-token"), "http://127.0.0.1:1");
        let (_, metrics) = call(&fresh, "/metrics?token=test-token", None).await;
        assert!(!metrics.contains("status=\"401\""));
    }

    #[tokio::test]
    async fn metrics_scrape_benchmark() {
        let app = app(Some("test-token"), "http://127.0.0.1:1");
        let started = Instant::now();
        for _ in 0..1000 {
            assert_eq!(
                call(&app, "/metrics?token=test-token", None).await.0,
                StatusCode::OK
            );
        }
        eprintln!("metrics scrape: 1000 iterations in {:?}", started.elapsed());
    }
}
