//! Native contract route groups (one module per `OpenAPI` tag).

pub(crate) mod notifications;
pub(crate) mod persona;
pub(crate) mod settings;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::Method;

use crate::pipeline::Native;

/// Requests of a native route that stay with Node: `Err` hands the request
/// (body intact) to the proxy before the pipeline runs.
pub(crate) async fn hand_over(native: &Native, req: Request) -> Result<Request, Request> {
    let path = req.uri().path();
    let (settings, rest) = if let Some(rest) = path.strip_prefix("/api/settings") {
        (true, rest.to_owned())
    } else if let Some(rest) = path.strip_prefix("/api/persona") {
        (false, rest.to_owned())
    } else {
        return Ok(req);
    };
    let (parts, body) = req.into_parts();
    let reads_body = if settings {
        parts.method == Method::PUT
    } else {
        persona::reads_body(&parts.method, &rest)
    };
    let bytes = if reads_body {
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
        let node = if settings {
            settings::to_node(&native.db, req.method(), &rest, req.headers(), &[]).await
        } else {
            persona::to_node(req.method(), &rest, req.headers(), &[])
        };
        return if node { Err(req) } else { Ok(req) };
    };
    let node = if settings {
        settings::to_node(&native.db, &parts.method, &rest, &parts.headers, &bytes).await
    } else {
        persona::to_node(&parts.method, &rest, &parts.headers, &bytes)
    };
    let req = Request::from_parts(parts, Body::from(bytes));
    if node { Err(req) } else { Ok(req) }
}
