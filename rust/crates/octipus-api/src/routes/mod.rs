//! Native contract route groups (one module per `OpenAPI` tag).

pub(crate) mod notifications;
pub(crate) mod settings;

use axum::body::{Body, to_bytes};
use axum::extract::Request;

use crate::pipeline::Native;

/// Requests of a native route that stay with Node: `Err` hands the request
/// (body intact) to the proxy before the pipeline runs.
pub(crate) async fn hand_over(native: &Native, req: Request) -> Result<Request, Request> {
    let Some(rest) = req
        .uri()
        .path()
        .strip_prefix("/api/settings")
        .map(str::to_owned)
    else {
        return Ok(req);
    };
    let (parts, body) = req.into_parts();
    // Only the PUT routes read a body.
    let bytes = if parts.method == axum::http::Method::PUT {
        let Some(limit) = settings::bufferable(&parts.headers) else {
            return Err(Request::from_parts(parts, body));
        };
        match to_bytes(body, limit).await {
            Ok(b) => b,
            // The client's body broke off; Node sees the same.
            Err(_) => return Err(Request::from_parts(parts, Body::empty())),
        }
    } else {
        let req = Request::from_parts(parts, body);
        return if settings::to_node(&native.db, req.method(), &rest, req.headers(), &[]).await {
            Err(req)
        } else {
            Ok(req)
        };
    };
    let node = settings::to_node(&native.db, &parts.method, &rest, &parts.headers, &bytes).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    if node { Err(req) } else { Ok(req) }
}
