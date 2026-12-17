//! P3r pass 1 (2318598d): `GET /api/plugins`, `GET /api/plugins/{name}` and
//! `POST /api/plugins/{name}/reload` served by Rust over real HTTP against a
//! throwaway Postgres migrated with the repository's SQL migrations. The
//! upstream is a stub that counts every request, so a Node fallback shows up
//! as a hit instead of a silent proxy.
//!
//! The routes read `$HOME/.octipus/legacy-plugins`. The workspace forbids
//! `unsafe` (so no `std::env::set_var`), so the test re-runs itself as a
//! child process with `HOME` pointed at a temporary directory holding the
//! legacy plugins; the parent only prepares that directory and checks the
//! child's exit. Each request's elapsed time is printed for the record; no
//! timing threshold is asserted. Needs Docker; the container carries
//! `octipus-rust-test=1` and is removed at the end of the test.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::StatusCode;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::session_cache_key;
use serde_json::{Value, json};
use sqlx::PgPool;

/// Set in the child: the parent prepared `HOME`.
const CHILD: &str = "P3R_PLUGIN_FLIP_CHILD";
const ADMIN: &str = "11111111-1111-4111-8111-111111111111";
const BOB: &str = "22222222-2222-4222-8222-222222222222";
const REASON: &str = "In-process JavaScript plugins do not run on the Rust backend. Repackage it as a plugin package with runtime wasm (docs/PLUGIN-PACKAGES.md).";

/// A Node stand-in: answers 418 and counts the requests it got.
async fn node_stub(hits: Arc<AtomicUsize>) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(move || {
        let hits = Arc::clone(&hits);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::IM_A_TEAPOT, "node")
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

async fn serve(pool: &PgPool, upstream: &str) -> (String, tokio::task::JoinHandle<()>) {
    let state = AppState::new(None, &upstream.parse().unwrap(), None)
        .unwrap()
        .with_native(Native::new(pool.clone(), Env::new()));
    let app = router(Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (url, task)
}

/// The admin `root` and the non-admin `bob`, each with a default personal
/// workspace (without one the front hands the request to Node) and a session
/// token equal to the username.
async fn seed(pool: &PgPool) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES
           ('{ADMIN}', 'root', true), ('{BOB}', 'bob', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('aaaaaaaa-0000-4000-8000-00000000000a', '{ADMIN}', 'default', 'Default', 'default', true, 'personal'),
           ('bbbbbbbb-0000-4000-8000-00000000000b', '{BOB}', 'default', 'Default', 'default', true, 'personal');"
    )))
    .execute(pool)
    .await
    .unwrap();
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (id, name, admin) in [(ADMIN, "root", true), (BOB, "bob", false)] {
        let value = json!({
            "userId": id, "username": name, "isAdmin": admin, "createdAt": iso(now),
            "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
        });
        sqlx::query(
            "INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')",
        )
        .bind(session_cache_key(name))
        .bind(value.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
}

struct Client {
    http: reqwest::Client,
    base: String,
}

impl Client {
    /// One request with an empty JSON object body on a non-GET.
    async fn send(&self, token: &str, method: &str, path: &str) -> (StatusCode, String) {
        let mut req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth(token);
        if method != "GET" {
            req = req.header("content-type", "application/json").body("{}");
        }
        let res = req.send().await.unwrap();
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        (status, res.text().await.unwrap_or_default())
    }

    async fn call(&self, token: &str, method: &str, path: &str) -> (StatusCode, Value) {
        let mut req = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base))
            .bearer_auth(token);
        if method == "POST" {
            // As a browser sends a bodyless POST; without a length the front
            // cannot buffer and hands the request to Node.
            req = req.header("content-length", "0");
        }
        let started = Instant::now();
        let res = req.send().await.unwrap();
        let status = StatusCode::from_u16(res.status().as_u16()).unwrap();
        let bytes = res.bytes().await.unwrap();
        eprintln!(
            "p3r plugins {token} {method} {path} -> {status} in {:?}",
            started.elapsed()
        );
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

/// Every contract op tagged `plugins`, `plugin-packages` or `plugin-host`,
/// with its path parameters filled in.
fn plugin_ops() -> Vec<(String, String)> {
    let spec: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../contract/openapi.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let mut ops = Vec::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            if matches!(
                op["tags"][0].as_str(),
                Some("plugins" | "plugin-packages" | "plugin-host")
            ) {
                let path = path
                    .replace("{name}", "weather")
                    .replace("{id}", "00000000-0000-4000-8000-000000000000")
                    .replace("{*}", "k");
                let path = fill_rest(&path);
                ops.push((method.to_uppercase(), path));
            }
        }
    }
    ops
}

/// Any other `{param}` becomes `x`.
fn fill_rest(path: &str) -> String {
    path.split('/')
        .map(|seg| if seg.starts_with('{') { "x" } else { seg })
        .collect::<Vec<_>>()
        .join("/")
}

/// `HOME/.octipus/legacy-plugins` with two plugins, a directory without a
/// manifest, one with a manifest that is not an object and a stray file.
fn write_legacy_plugins(home: &Path) {
    let root = home.join(".octipus/legacy-plugins");
    for d in ["weather", "audit", "empty", "broken"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::write(
        root.join("weather/plugin.json"),
        json!({
            "name": "weather", "version": "2.1.0", "description": "Forecasts",
            "author": "ops", "main": "index.js",
            "tools": [{ "name": "old", "description": "ignored", "parameters": {} }],
            "capabilities": { "tools": [
                { "name": "forecast", "description": "Daily", "parameters": { "type": "object" }, "handler": "f" }
            ] }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join("audit/plugin.json"),
        r#"{"name":"audit","capabilities":{"tools":null},"tools":[{"name":"scan"}]}"#,
    )
    .unwrap();
    std::fs::write(root.join("broken/plugin.json"), "[1, 2]").unwrap();
    std::fs::write(root.join("stray.json"), "{}").unwrap();
}

/// Parent side: prepare an isolated `HOME` and run this test again in it.
fn run_in_isolated_home() {
    let home = tempfile::tempdir().unwrap();
    write_legacy_plugins(home.path());
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "legacy_plugins_list_read_and_reload_stay_native",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(CHILD, home.path())
    .env("HOME", home.path())
    .stdin(Stdio::null())
    .stdout(Stdio::inherit())
    .stderr(Stdio::inherit());
    // Keep the user's Docker client config (context, credentials).
    if std::env::var_os("DOCKER_CONFIG").is_none()
        && let Some(real) = std::env::var_os("HOME")
    {
        cmd.env("DOCKER_CONFIG", Path::new(&real).join(".docker"));
    }
    let started = Instant::now();
    let status = cmd.status().unwrap();
    eprintln!("p3r plugins child run took {:?}", started.elapsed());
    assert!(status.success(), "child test failed: {status}");
}

async fn assert_native_with_artifact_host(pool: &PgPool, upstream: &str) {
    sqlx::query(
        "INSERT INTO settings (key, value, value_type, category)
         VALUES ('artifacts.host', 'https://artifacts.example.test', 'string', 'artifacts'),
                ('oauth.publicUrl', 'https://app.example.test', 'string', 'oauth')",
    )
    .execute(pool)
    .await
    .unwrap();
    let (base, server) = serve(pool, upstream).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_mins(1))
        .build()
        .unwrap();
    let url = format!("{base}/api/plugins");
    for (host, expected) in [
        ("ARTIFACTS.example.test:443", StatusCode::NOT_FOUND),
        ("app.example.test", StatusCode::OK),
    ] {
        let response = client
            .get(&url)
            .header("host", host)
            .header("x-forwarded-host", "artifacts.example.test")
            .bearer_auth("root")
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, expected, "{host}: {body}");
        let body: Value = serde_json::from_str(&body).unwrap();
        if expected == StatusCode::NOT_FOUND {
            assert_eq!(body, json!({"error": "Not found"}));
        } else {
            assert_eq!(body["plugins"].as_array().unwrap().len(), 2);
        }
    }

    sqlx::query("UPDATE workspaces SET is_default = false WHERE user_id = $1::uuid")
        .bind(ADMIN)
        .execute(pool)
        .await
        .unwrap();
    // `ensureDefaultWorkspace` promotes the `default`-slug workspace natively.
    let response = client.get(&url).bearer_auth("root").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let promoted: bool = sqlx::query_scalar(
        "SELECT is_default FROM workspaces WHERE user_id = $1::uuid AND slug = 'default'",
    )
    .bind(ADMIN)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(promoted);
    server.abort();
}

async fn assert_all_plugin_operations_are_native(client: &Client) {
    let ops = plugin_ops();
    assert_eq!(ops.len(), 82, "contract changed; recheck the plugin flip");
    let started = Instant::now();
    for (method, path) in &ops {
        // The authorized listing fetches the public index. Check its native
        // permission boundary using the seeded member, as in the recording.
        let token = if path == "/api/plugin-packages/marketplace" {
            "bob"
        } else {
            "root"
        };
        let (st, body) = client.send(token, method, path).await;
        assert_ne!(
            st,
            StatusCode::IM_A_TEAPOT,
            "{method} {path} reached Node: {body}"
        );
    }
    eprintln!(
        "{} native plugin requests in {:?}",
        ops.len(),
        started.elapsed()
    );
}

/// Methods and paths no plugin route declares stay native too (D14): HEAD
/// runs the GET route (Hono), OPTIONS is the CORS preflight, any other
/// undeclared method or unknown sub-path is Node's 404 after its pipeline.
async fn assert_undeclared_methods_stay_native(client: &Client) {
    let ops = plugin_ops();
    let not_found = json!({ "error": "Not found" }).to_string();
    let mut paths: Vec<&String> = ops.iter().map(|(_, p)| p).collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        let token = if path == "/api/plugin-packages/marketplace" {
            "bob"
        } else {
            "root"
        };
        let declared: Vec<&str> = ops
            .iter()
            .filter(|(_, p)| p == path)
            .map(|(m, _)| m.as_str())
            .collect();
        let (st, body) = client.send(token, "HEAD", path).await;
        assert_ne!(st, StatusCode::IM_A_TEAPOT, "HEAD {path} reached Node");
        assert!(body.is_empty(), "HEAD {path} carried a body: {body}");
        if !declared.contains(&"GET") {
            assert_eq!(st, StatusCode::NOT_FOUND, "HEAD {path}");
        }

        // Anonymous, as a browser preflight: answered before the auth guard.
        let res = client
            .http
            .request(reqwest::Method::OPTIONS, format!("{}{path}", client.base))
            .header("origin", "http://localhost:3008")
            .header("access-control-request-headers", "content-type")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 204, "OPTIONS {path}");
        let h = res.headers();
        assert_eq!(
            h["access-control-allow-methods"],
            "GET,POST,PUT,PATCH,DELETE,OPTIONS"
        );
        assert_eq!(h["access-control-allow-headers"], "content-type");
        assert_eq!(h["access-control-max-age"], "86400");
        assert_eq!(h["access-control-allow-origin"], "http://localhost:3008");

        for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            if declared.contains(&method) {
                continue;
            }
            let (st, body) = client.send(token, method, path).await;
            assert_eq!(
                (st, body.as_str()),
                (StatusCode::NOT_FOUND, not_found.as_str()),
                "{method} {path}"
            );
        }
    }
    for path in [
        "/api/plugin-host/nope",
        "/api/plugins/weather/nope/deeper",
        "/api/plugin-packages/a/b/c/d",
        "/api/plugin-ui",
    ] {
        let (st, body) = client.send("root", "DELETE", path).await;
        assert_eq!(
            (st, body.as_str()),
            (StatusCode::NOT_FOUND, not_found.as_str()),
            "DELETE {path}"
        );
    }
    // The pipeline still runs first: anonymous is refused by the auth guard.
    let res = client
        .http
        .delete(format!("{}/api/plugins", client.base))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 401);
}

#[tokio::test]
async fn legacy_plugins_list_read_and_reload_stay_native() {
    let Some(home) = std::env::var_os(CHILD) else {
        run_in_isolated_home();
        return;
    };
    let home = Path::new(&home);
    assert_eq!(std::env::var_os("HOME").as_deref(), Some(home.as_os_str()));
    let legacy = home.join(".octipus/legacy-plugins");

    let (pg, _url, pool) = common::start_pg().await;
    seed(&pool).await;
    let hits = Arc::new(AtomicUsize::new(0));
    let (upstream, stub) = node_stub(Arc::clone(&hits)).await;
    let (base, server) = serve(&pool, &upstream).await;
    let c = Client {
        http: reqwest::Client::builder()
            .timeout(Duration::from_mins(1))
            .build()
            .unwrap(),
        base,
    };

    // List: the two plugins with a manifest object, in directory order,
    // each disabled with the reason; `main` only on the single read.
    let weather_card = json!({
        "name": "weather", "version": "2.1.0", "description": "Forecasts", "author": "ops",
        "directory": legacy.join("weather").to_string_lossy(),
        "tools": [{ "name": "forecast", "description": "Daily", "parameters": { "type": "object" } }],
        "disabled": true, "disabledReason": REASON,
    });
    let audit_card = json!({
        "name": "audit",
        "directory": legacy.join("audit").to_string_lossy(),
        "tools": [{ "name": "scan" }],
        "disabled": true, "disabledReason": REASON,
    });
    let (st, list) = c.call("root", "GET", "/api/plugins").await;
    assert_eq!(st, StatusCode::OK, "{list}");
    assert_eq!(list, json!({ "plugins": [audit_card, weather_card] }));

    // Detail: the same card plus `main`.
    let (st, one) = c.call("root", "GET", "/api/plugins/weather").await;
    assert_eq!(st, StatusCode::OK, "{one}");
    let mut expected = weather_card.clone();
    expected["main"] = json!("index.js");
    assert_eq!(one, expected);

    // Unknown name: Node's 200 with `error`. A directory name is not a plugin name.
    for name in ["nope", "broken", "empty"] {
        let (st, body) = c.call("root", "GET", &format!("/api/plugins/{name}")).await;
        assert_eq!(
            (st, body),
            (
                StatusCode::OK,
                json!({ "error": format!("Plugin \"{name}\" not found") })
            )
        );
    }

    // Reload: nothing is loaded, known or not.
    for name in ["weather", "nope"] {
        let (st, body) = c
            .call("root", "POST", &format!("/api/plugins/{name}/reload"))
            .await;
        assert_eq!(
            (st, body),
            (
                StatusCode::NOT_FOUND,
                json!({
                    "error": format!("Failed to reload plugin: Plugin \"{name}\" is not loaded"),
                    "restored": false,
                })
            )
        );
    }

    // A non-admin is refused on every route before anything is read.
    let denied = json!({ "error": "Admin access required" });
    for (method, path) in [
        ("GET", "/api/plugins"),
        ("GET", "/api/plugins/weather"),
        ("GET", "/api/plugins/nope"),
        ("POST", "/api/plugins/weather/reload"),
    ] {
        let (st, body) = c.call("bob", method, path).await;
        assert_eq!(
            (st, &body),
            (StatusCode::FORBIDDEN, &denied),
            "{method} {path}"
        );
    }

    assert_all_plugin_operations_are_native(&c).await;
    assert_undeclared_methods_stay_native(&c).await;
    assert_native_with_artifact_host(&pool, &upstream).await;

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a request fell back to Node"
    );

    server.abort();
    stub.abort();
    pool.close().await;
    drop(pg);
}
