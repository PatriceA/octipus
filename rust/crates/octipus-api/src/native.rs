//! Endpoints served by Rust itself.
//!
//! `/health` and `/metrics` are top-level on purpose: they are not part of the
//! Node contract (`/api/health`, `/api/metrics`), so they never shadow a route
//! the strangler proxy has to forward.

use std::sync::Arc;

use axum::Json;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use octipus_core::Secret;

use crate::AppState;

/// Liveness of the front plus reachability of the Node backend. Always 200:
/// the front itself is up if it answers.
pub(crate) async fn health(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let upstream = match state.upstream.probe_live().await {
        Ok(()) => "up",
        Err(failure) => {
            state.metrics.upstream_error("health_probe");
            tracing::warn!(%failure, "upstream health probe failed");
            "down"
        }
    };
    Json(serde_json::json!({ "status": "ok", "upstream": upstream }))
}

/// The front's `/metrics`: [`exposition`] behind the front's token
/// (`OCTIPUS_FRONT_METRICS_TOKEN`, else `METRICS_TOKEN`).
pub(crate) async fn metrics(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let expected = state.metrics_token.as_ref().map(Secret::expose);
    exposition(&state, expected, &headers, query.as_deref())
}

/// Node's `/api/metrics`: [`exposition`] behind the application's own
/// `METRICS_TOKEN` (Node's `process.env.METRICS_TOKEN`), which a front-only
/// token does not enable.
pub(crate) async fn api_metrics(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let expected = state
        .native
        .as_ref()
        .and_then(|n| n.settings().env().get("METRICS_TOKEN"))
        .filter(|t| !t.is_empty())
        .map(String::as_str);
    exposition(&state, expected, &headers, query.as_deref())
}

/// Prometheus exposition, gated exactly like Node's `/api/metrics`
/// (src/api/routes/metrics.ts): 404 while `expected` is unset, otherwise
/// the token is required as `Authorization: Bearer …` or `?token=…`.
fn exposition(
    state: &AppState,
    expected: Option<&str>,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Response {
    let Some(expected) = expected else {
        return (
            StatusCode::NOT_FOUND,
            "metrics disabled (set METRICS_TOKEN to enable)",
        )
            .into_response();
    };
    if !presented_token(headers, query).is_some_and(|t| secure_compare(&t, expected)) {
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
    use std::time::{Duration, Instant};

    use super::*;
    use crate::router;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::routing::get;
    use octipus_core::Secret;
    use tower::ServiceExt;

    fn app(token: Option<&str>, upstream: &str) -> Router {
        let state =
            AppState::new(token.map(Secret::new), &upstream.parse().unwrap(), None).unwrap();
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
