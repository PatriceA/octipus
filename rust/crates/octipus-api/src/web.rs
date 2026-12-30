//! The built web app (`web/dist`), served by the front.
//!
//! Node itself never served it (`web/serve.mjs` did), so this is additive.
//! Only `GET`/`HEAD` outside [`crate::BACKEND_PREFIXES`] qualify; a request
//! for a missing file falls through to the proxy, except an extensionless
//! path, which is a client-side route and gets `index.html`.

use std::path::Path;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

use crate::is_backend_path;

/// Whether `req` may be answered from `web/dist` at all.
pub(crate) fn eligible(req: &Request) -> bool {
    (req.method() == Method::GET || req.method() == Method::HEAD)
        && !req.headers().contains_key(header::UPGRADE)
        && !is_backend_path(req.uri().path())
}

/// The file for `req` from `dir`, `index.html` for a client-side route, or
/// `None` to let the proxy answer. `ServeDir` rejects `..` segments (also
/// percent-encoded), so nothing outside `dir` is ever read.
///
/// Not `async`: the request body is not `Sync`, so `req` must not be held
/// across an await; the returned future owns body-less copies only.
pub(crate) fn serve(dir: &Path, req: &Request) -> impl Future<Output = Option<Response>> + use<> {
    let spa = is_spa_route(req.uri().path());
    let index = ServeFile::new(dir.join("index.html"));
    let dir = ServeDir::new(dir);
    let (first, second) = (head_only(req), head_only(req));
    async move {
        let res = match dir.oneshot(first).await {
            Ok(res) => res,
            Err(never) => match never {},
        };
        if res.status() != StatusCode::NOT_FOUND {
            return Some(res.map(Body::new));
        }
        if !spa {
            return None;
        }
        let res = match index.oneshot(second).await {
            Ok(res) => res,
            Err(never) => match never {},
        };
        (res.status() != StatusCode::NOT_FOUND).then(|| res.map(Body::new))
    }
}

/// A body-less copy of `req` for the file services, which read method, URI
/// and conditional/range headers only. The original stays intact for the
/// proxy.
fn head_only(req: &Request) -> Request {
    let mut copy = Request::new(Body::empty());
    *copy.method_mut() = req.method().clone();
    *copy.uri_mut() = req.uri().clone();
    *copy.headers_mut() = req.headers().clone();
    copy
}

/// A path whose last segment has no `.` is a route of the single-page app,
/// not a missing asset.
fn is_spa_route(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_none_or(|last| !last.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_routes_are_extensionless_paths() {
        for path in ["/", "/login", "/chat/123", "/settings/"] {
            assert!(is_spa_route(path), "{path}");
        }
        for path in ["/favicon.ico", "/assets/app.js", "/x/robots.txt"] {
            assert!(!is_spa_route(path), "{path}");
        }
    }

    /// Web Push: the service worker must come from the root, as JavaScript
    /// (browsers refuse another type), not as the SPA's `index.html`.
    #[tokio::test]
    async fn service_worker_is_served_from_the_root_as_javascript() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sw.js"), "self.x=1").unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>").unwrap();
        let mut req = Request::new(Body::empty());
        *req.uri_mut() = "/sw.js".parse().unwrap();
        assert!(eligible(&req));
        let res = serve(dir.path(), &req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "text/javascript");
    }

    #[test]
    fn only_non_backend_get_and_head_are_eligible() {
        let req = |method: Method, uri: &str| {
            let mut r = Request::new(Body::empty());
            *r.method_mut() = method;
            *r.uri_mut() = uri.parse().unwrap();
            r
        };
        assert!(eligible(&req(Method::GET, "/login")));
        assert!(eligible(&req(Method::HEAD, "/assets/a.js")));
        assert!(!eligible(&req(Method::POST, "/login")));
        assert!(!eligible(&req(Method::GET, "/api/health")));
        let mut upgrade = req(Method::GET, "/socket");
        upgrade
            .headers_mut()
            .insert(header::UPGRADE, "websocket".parse().unwrap());
        assert!(!eligible(&upgrade));
    }
}
