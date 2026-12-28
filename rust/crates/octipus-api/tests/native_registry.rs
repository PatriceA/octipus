//! `native-routes.json` is generated from the native route table and must
//! match what the router actually serves natively. Regenerate after changing
//! the table: `UPDATE_NATIVE_ROUTES=1 cargo test -p octipus-api --test it native_registry::`.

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

/// The P3r audit verdict (docs/handoffs/2318598d.md): `plugin-packages`,
/// `plugin-host` and the `/api/plugins/{name}/protected` ops share host
/// tokens, runs, install previews and plugin MCP servers in one process, so
/// all 79 contract ops go native together or none does. Any partial set, even
/// one with a route from each group, splits that state between Rust and Node.
#[test]
#[allow(clippy::unwrap_used)] // test: a panic fails the test
fn plugin_package_and_host_groups_flip_together() {
    let spec: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contract/openapi.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let unit: std::collections::BTreeSet<(String, String)> = spec["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, ops)| {
            ops.as_object()
                .unwrap()
                .iter()
                .map(move |(m, op)| (path, m, op))
        })
        .filter(|(path, _, op)| {
            matches!(
                op["tags"][0].as_str(),
                Some("plugin-packages" | "plugin-host")
            ) || path.starts_with("/api/plugins/{name}/protected")
        })
        .map(|(path, m, _)| (m.to_uppercase(), path.clone()))
        .collect();
    assert_eq!(
        unit.len(),
        79,
        "contract changed; recheck the P3r flip unit"
    );
    let native: std::collections::BTreeSet<(String, String)> = native_route_table()
        .iter()
        .map(|r| (r.method.to_owned(), r.path.to_owned()))
        .filter(|op| unit.contains(op))
        .collect();
    // Flipped in 292b58ab: the whole unit is native, none of it proxied (D14).
    assert!(
        native == unit,
        "plugin flip unit must be mounted whole: {} of {} native, missing {:?}",
        native.len(),
        unit.len(),
        unit.difference(&native).collect::<Vec<_>>()
    );
}

/// A front configured with an unreachable database. The routing test checks
/// which requests can answer without a settings snapshot.
#[allow(clippy::unwrap_used)] // test helper: a panic fails the test
fn native_state() -> AppState {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://x@127.0.0.1:1/x")
        .unwrap();
    AppState::new(None, None)
        .unwrap()
        .with_native(Native::new(pool, Env::new()))
}

#[tokio::test]
async fn registered_routes_handle_missing_settings_snapshot() {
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
        let public_probe = r.method == "GET"
            && r.group
                .is_some_and(|group| group.starts_with("health:") || group == "metrics")
            && octipus_api::pipeline::guards::is_public_path(r.path);
        let socket = matches!(
            r.path,
            "/gateway"
                | "/ws/browser-bridge"
                | "/federation"
                | "/voice"
                | "/voice/media/{provider}"
        );
        if socket {
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{r:?}");
        } else if matches!(r.group, Some("plugins" | "plugin-packages" | "plugin-host")) {
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE, "{r:?}");
        } else if public_probe {
            let status = if r.path.trim_end_matches('/') == "/api/health/ready" {
                StatusCode::SERVICE_UNAVAILABLE
            } else if r.group == Some("metrics") {
                // No snapshot and no `PUBLIC_URL` to verify the host against:
                // the scrape waits rather than risk the artifact host.
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            };
            assert_eq!(res.status(), status, "{r:?}");
        } else if r
            .group
            .is_some_and(|g| g.starts_with("health:") || g == "metrics")
        {
            // The signed-in health routes wait for the snapshot, never Node.
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE, "{r:?}");
        } else if r.group.is_some() {
            assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE, "{r:?}");
        }
        assert_ne!(
            res.extensions().get::<RouteKind>(),
            Some(&RouteKind::Proxied),
            "{r:?}"
        );
    }
}

#[tokio::test]
async fn native_api_routes_report_unavailable_without_a_database() {
    let state = AppState::new(None, None).unwrap();
    let res = router(Arc::new(state))
        .oneshot(
            Request::get("/api/notifications")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.extensions().get::<RouteKind>(), None);
}

#[tokio::test]
async fn unregistered_backend_path_stays_in_rust_without_a_database() {
    let state = AppState::new(None, None).unwrap();
    let res = router(Arc::new(state))
        .oneshot(
            Request::get("/api/no-such-group")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.extensions().get::<RouteKind>(), None);
}

#[tokio::test]
async fn undeclared_method_on_native_path_stays_in_rust() {
    let state = AppState::new(None, None).unwrap();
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
            assert_ne!(
                res.extensions().get::<RouteKind>(),
                Some(&RouteKind::Proxied),
                "{method} {} was handed to Node ({})",
                r.path,
                res.status()
            );
        }
    }
}

/// Every `.ts` and `.tsx` file of the web app.
#[allow(clippy::unwrap_used)]
fn web_sources(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "node_modules" && !name.starts_with("dist") && !name.starts_with('.') {
                web_sources(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "ts" || e == "tsx") {
            let text = std::fs::read_to_string(&path).unwrap();
            out.push((path.display().to_string(), text));
        }
    }
}

/// The browser tests invent the server's answers, so they also pass with an
/// address that no route serves.
#[test]
fn the_web_app_asks_only_for_routes_that_exist() {
    let routes: Vec<(&str, Vec<&str>)> = native_route_table()
        .into_iter()
        .map(|r| (r.method, r.path.trim_end_matches('/').split('/').collect()))
        .collect();
    let call = regex::Regex::new(
        r#"\bapi\.(get|post|put|patch|delete)\s*(?:<[^()]*>)?\(\s*[`'"](/[^`'"]*)[`'"]"#,
    )
    .unwrap();
    let mut files = Vec::new();
    let web = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../web");
    web_sources(std::path::Path::new(web), &mut files);
    let (mut seen, mut unknown) = (0, Vec::new());
    for (file, text) in &files {
        for found in call.captures_iter(text) {
            seen += 1;
            let method = found[1].to_uppercase();
            // `${...}` stands for any text, also for a query or further segments.
            let path = found[2].split('?').next().unwrap();
            let (path, open) = match path.rfind("${") {
                Some(at) if !path[..at].ends_with('/') => (&path[..at], true),
                _ => (path, false),
            };
            let path = format!("/api{}", path.trim_end_matches('/'));
            let parts: Vec<&str> = path.split('/').collect();
            let served = routes.iter().any(|(m, route)| {
                *m == method
                    && (route.len() == parts.len() || open && route.len() > parts.len())
                    && route
                        .iter()
                        .zip(&parts)
                        .all(|(r, p)| r == p || r.starts_with('{') || p.contains("${"))
            });
            if !served {
                unknown.push(format!("{method} {path} in {file}"));
            }
        }
    }
    assert!(
        seen > 500,
        "only {seen} calls found: did their form change?"
    );
    assert!(unknown.is_empty(), "no such route: {unknown:#?}");
}
