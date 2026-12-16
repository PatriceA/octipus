//! `native-routes.json` is generated from the native route table and must
//! match what the router actually serves natively. Regenerate after changing
//! the table: `UPDATE_NATIVE_ROUTES=1 cargo test -p octipus-api --test native_registry`.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, NativeRoute, RouteKind, native_registry, native_route_table, router};
use octipus_core::config::Env;
use tower::ServiceExt;

const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/native-routes.json");

#[test]
fn registry_empty_table_has_no_groups_or_routes() {
    assert_eq!(
        native_registry(&[]),
        serde_json::json!({"groups": [], "routes": []})
    );
}

#[test]
fn registry_groups_are_sorted_distinct_and_include_first_native_route() {
    let routes = [
        NativeRoute {
            method: "GET",
            path: "/z/{id}",
            group: Some("z"),
        },
        NativeRoute {
            method: "DELETE",
            path: "/z/{id}",
            group: Some("z"),
        },
        NativeRoute {
            method: "GET",
            path: "/health",
            group: None,
        },
        NativeRoute {
            method: "POST",
            path: "/a",
            group: Some("a"),
        },
    ];
    assert_eq!(
        native_registry(&routes),
        serde_json::json!({
            "groups": ["a", "z"],
            "routes": [
                {"method": "GET", "path": "/z/{id}", "group": "z"},
                {"method": "DELETE", "path": "/z/{id}", "group": "z"},
                {"method": "GET", "path": "/health", "group": null},
                {"method": "POST", "path": "/a", "group": "a"}
            ]
        })
    );
}

#[test]
fn registry_file_matches_route_table() {
    let generated = native_registry(&native_route_table());
    if std::env::var_os("UPDATE_NATIVE_ROUTES").is_some() {
        let text = serde_json::to_string_pretty(&generated).unwrap() + "\n";
        std::fs::write(FILE, text).unwrap();
    }
    let committed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(FILE).unwrap()).unwrap();
    assert_eq!(
        committed, generated,
        "{FILE} is stale; regenerate with UPDATE_NATIVE_ROUTES=1"
    );
}

/// The P3r audit verdict (docs/handoffs/2318598d.md): `plugin-packages` and
/// `plugin-host` share host tokens, runs and install previews in one process,
/// so they go native together or not at all. A table with only one of them
/// splits that state between Rust and Node.
#[test]
fn plugin_package_and_host_groups_flip_together() {
    let table = native_route_table();
    let native = |g: &str| table.iter().any(|r| r.group == Some(g));
    assert_eq!(
        native("plugin-packages"),
        native("plugin-host"),
        "plugin-packages and plugin-host must be mounted in the same change"
    );
}

/// A front whose native routes have a database, on which nothing listens:
/// front-only routes answer natively; `/api` routes have no settings
/// snapshot and go to Node (`pipeline_pg.rs` checks them with a database).
#[allow(clippy::unwrap_used)] // test helper: a panic fails the test
fn native_state() -> AppState {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://x@127.0.0.1:1/x")
        .unwrap();
    AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool, Env::new()))
}

#[tokio::test]
async fn router_serves_every_registered_route_natively() {
    // Nothing listens on port 1: a proxied request would be tagged `Proxied`.
    let app = router(Arc::new(native_state()));
    let table = native_route_table();
    assert!(!table.is_empty());
    for r in table {
        let path = r.path.replace(['{', '}'], "");
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(r.method)
                    .uri(&path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // 405 means the path is routed but not for this method.
        assert_ne!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{r:?}");
        let want = r.group.map(|_| RouteKind::Proxied);
        assert_eq!(res.extensions().get::<RouteKind>().copied(), want, "{r:?}");
    }
}

#[tokio::test]
async fn native_api_routes_are_proxied_without_a_database() {
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None).unwrap();
    let res = router(Arc::new(state))
        .oneshot(
            Request::get("/api/notifications")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.extensions().get::<RouteKind>(),
        Some(&RouteKind::Proxied)
    );
}

#[tokio::test]
async fn unregistered_backend_path_is_proxied() {
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None).unwrap();
    let res = router(Arc::new(state))
        .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        res.extensions().get::<RouteKind>(),
        Some(&RouteKind::Proxied)
    );
}

#[tokio::test]
async fn undeclared_method_on_native_path_is_proxied() {
    // Consistency the other way round: a native path serves natively only the
    // declared methods; every other method still belongs to Node, so Rust must
    // proxy it instead of answering 405 itself.
    let state = AppState::new(None, &"http://127.0.0.1:1".parse().unwrap(), None).unwrap();
    let app = router(Arc::new(state));
    let table = native_route_table();
    for r in &table {
        for method in [
            "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE",
        ] {
            if table.iter().any(|d| d.path == r.path && d.method == method) {
                continue;
            }
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(r.path.replace(['{', '}'], ""))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.extensions().get::<RouteKind>(),
                Some(&RouteKind::Proxied),
                "{method} {} answered natively ({})",
                r.path,
                res.status()
            );
        }
    }
}
