//! The Node backend origin, probed by `/health` only.
//!
//! D14: no request, frame or call is handed to Node; nothing else here
//! reaches it.
// ponytail: the probe and `OCTIPUS_UPSTREAM_URL` stay until the cutover
// item (2e2e9836) drops the Node backend and the `upstream` field with it.

use std::time::Duration;

use axum::body::Body;
use axum::http::Uri;
use axum::http::uri::{Authority, Scheme};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};

use crate::{ApiError, error_chain};

/// Deadline for opening a TCP connection to Node.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Idle pooled connections are dropped before Node's keep-alive timeout.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

/// How long `/health` waits for the Node backend before reporting it down.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// The Node backend and the pooled HTTP/1.1 client that reaches it.
pub(crate) struct Upstream {
    scheme: Scheme,
    authority: Authority,
    client: Client<HttpConnector, Body>,
}

impl Upstream {
    pub(crate) fn new(origin: &Uri) -> Result<Self, ApiError> {
        let parts = origin.clone().into_parts();
        let (Some(scheme), Some(authority)) = (parts.scheme, parts.authority) else {
            return Err(ApiError::UpstreamOrigin(origin.clone()));
        };
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(CONNECT_TIMEOUT));
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .pool_timer(TokioTimer::new())
            .build(connector);
        Ok(Self {
            scheme,
            authority,
            client,
        })
    }

    /// `incoming`'s path and query (bytes untouched) on the upstream origin.
    fn uri_for(&self, incoming: &Uri) -> Result<Uri, axum::http::Error> {
        let path_and_query = incoming
            .path_and_query()
            .map_or("/", axum::http::uri::PathAndQuery::as_str);
        Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(path_and_query)
            .build()
    }

    /// `GET /api/health/live` on Node; the failure reason otherwise.
    pub(crate) async fn probe_live(&self) -> Result<(), String> {
        let uri = self
            .uri_for(&Uri::from_static("/api/health/live"))
            .map_err(|err| error_chain(&err))?;
        match tokio::time::timeout(PROBE_TIMEOUT, self.client.get(uri)).await {
            Ok(Ok(res)) if res.status().is_success() => Ok(()),
            Ok(Ok(res)) => Err(format!("status {}", res.status())),
            Ok(Err(err)) => Err(error_chain(&err)),
            Err(_) => Err("timed out".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_uri_keeps_path_and_query_bytes() {
        let up = Upstream::new(&Uri::from_static("http://127.0.0.1:3001")).unwrap();
        let uri = up
            .uri_for(&Uri::from_static("/api/x%2Fy?a=1&b=%20&a=2"))
            .unwrap();
        assert_eq!(uri, "http://127.0.0.1:3001/api/x%2Fy?a=1&b=%20&a=2");
        assert_eq!(
            up.uri_for(&Uri::default()).unwrap(),
            "http://127.0.0.1:3001/"
        );
    }

    #[test]
    fn upstream_requires_an_absolute_origin() {
        assert!(Upstream::new(&Uri::from_static("/relative")).is_err());
    }
}
