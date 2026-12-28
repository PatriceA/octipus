//! The `mcp` route group served by the default native router against a
//! throwaway Postgres: the admin gate, body checks, the `mcp.servers`
//! setting round trip, a live stdio server written in `sh` (handshake,
//! catalog, exposure, toggle) and a Streamable HTTP server. No Node peer:
//! the upstream is unreachable, so any proxying fails the test.
//! Needs Docker; the container carries `octipus-rust-test=1` and is removed
//! at the end (and by the reaper when the process dies).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use octipus_api::pipeline::Native;
use octipus_api::{AppState, router};
use octipus_core::config::Env;
use octipus_security::tokens::{session_cache_key, user_sessions_key};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN: &str = "44444444-4444-4444-8444-444444444444";
const ALICE: &str = "11111111-1111-4111-8111-111111111111";
const SPACE: &str = "77777777-7777-4777-8777-777777777777";

const SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{},"prompts":{}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"E","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"prompts/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"prompts":[{"name":"p"}]}}\n' "$id" ;;
    *'"method":"shutdown"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"; exit 0 ;;
  esac
done
"#;

async fn session(pool: &PgPool, token: &str, user: &str, admin: bool) {
    let now = chrono::Utc::now();
    let iso =
        |d: chrono::DateTime<chrono::Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let value = json!({
        "userId": user, "username": "u", "isAdmin": admin, "createdAt": iso(now),
        "expiresAt": iso(now + chrono::Duration::hours(1)), "lastActivityAt": iso(now),
    });
    let key = session_cache_key(token);
    let hash = key.strip_prefix("session:").unwrap().to_owned();
    for (k, v) in [
        (key, value.to_string()),
        (user_sessions_key(user), json!([hash]).to_string()),
    ] {
        sqlx::query("INSERT INTO kv_store (key, value, expires_at) VALUES ($1, $2, now() + interval '1 day')")
            .bind(k)
            .bind(v)
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let mut req = req.body(body).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn stored(pool: &PgPool) -> Value {
    let (raw, updated_by): (String, Option<String>) =
        sqlx::query_as("SELECT value, updated_by FROM settings WHERE key = 'mcp.servers'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(updated_by, None);
    serde_json::from_str(&raw).unwrap()
}

/// A Streamable HTTP MCP server answering every request with JSON.
async fn http_server() -> String {
    let app = Router::new().route(
        "/mcp",
        axum::routing::post(|axum::Json(msg): axum::Json<Value>| async move {
            let id = msg.get("id").cloned();
            let result = match msg["method"].as_str() {
                Some("initialize") => json!({"capabilities": {"tools": {}}}),
                Some("tools/list") => json!({"tools": [{"name": "remote", "inputSchema": {}}]}),
                Some("shutdown") => json!({}),
                _ => return axum::http::StatusCode::ACCEPTED.into_response(),
            };
            axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/mcp")
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mcp_routes_are_native() {
    let (_pg, _url, pool) = common::start_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin, password_hash) VALUES
           ('{ADMIN}', 'admin', true, 'x'), ('{ALICE}', 'alice', false, NULL);
         INSERT INTO workspaces (id, slug, name, files_dir, kind) VALUES
           ('{SPACE}', 'mcp-team', 'MCP Team', 'mcp-team', 'shared');
         INSERT INTO workspace_members (workspace_id, user_id, role) VALUES
           ('{SPACE}', '{ALICE}', 'owner');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    session(&pool, "admin-token", ADMIN, true).await;
    session(&pool, "alice-token", ALICE, false).await;
    let env: Env = [("MCP_AUTO_START".to_owned(), "true".to_owned())].into();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), env)),
    );
    let app = router(state);
    let a = "admin-token";

    // Space ownership does not grant install-admin access.
    let mut scoped = Request::builder()
        .uri("/api/mcp/servers")
        .header("authorization", "Bearer alice-token")
        .header("x-octipus-workspace", SPACE)
        .body(Body::empty())
        .unwrap();
    scoped
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:5555".parse::<SocketAddr>().unwrap()));
    let response = app.clone().oneshot(scoped).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error": "Admin access required"})
    );

    // The import plan of another program's configuration: admins only, and it
    // creates nothing and repeats no value.
    let import = "/api/onboarding/import";
    let paste =
        json!({"text": "[mcp_servers.docs]\ncommand = \"docs-mcp\"\nenv = { KEY = \"hunter2\" }"});
    for (method, body) in [("GET", None), ("POST", Some(paste.clone()))] {
        let (status, _) = call(&app, method, import, "alice-token", body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method}");
    }
    let (status, plan) = call(&app, "POST", import, a, Some(paste)).await;
    assert_eq!(status, StatusCode::OK, "{plan}");
    assert_eq!(
        plan["servers"],
        json!([{"name": "docs", "source": "Pasted", "exists": false, "needs": ["variable KEY"],
            "server": {"isEnabled": false, "transport": "stdio", "command": "docs-mcp",
                "args": [], "env": {"KEY": ""}, "name": "docs"}}])
    );
    let unreadable = json!({"text": "{not json"});
    let (status, _) = call(&app, "POST", import, a, Some(unreadable)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(call(&app, "GET", import, a, None).await.0, StatusCode::OK);

    // Gate and body checks.
    assert_eq!(
        call(&app, "GET", "/api/mcp/servers", "alice-token", None).await,
        (
            StatusCode::FORBIDDEN,
            json!({"error": "Admin access required"})
        )
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/mcp/servers",
            a,
            Some(json!({"command": "x"}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/mcp/servers",
            a,
            Some(json!({"name": "x", "exposure": "loud"}))
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "exposure must be one of direct, deferred, codemode, hidden; got \"loud\""})
        )
    );
    assert_eq!(
        call(&app, "GET", "/api/mcp/servers", a, None).await,
        (StatusCode::OK, json!({"servers": []}))
    );

    // A stdio server: saved, connected, listed.
    let (status, body) = call(&app, "POST", "/api/mcp/servers", a, Some(json!({"name": "Shell Fake", "command": "sh", "args": ["-c", SERVER], "env": {"SECRET_X": "1"}}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["server"]["id"], "shell-fake");
    assert_eq!(stored(&pool).await[0]["env"], json!({"SECRET_X": "1"}));
    let (_, list) = call(&app, "GET", "/api/mcp/servers", a, None).await;
    let s = &list["servers"][0];
    assert_eq!(
        (
            s["status"].as_str(),
            s["toolCount"].as_u64(),
            s["promptCount"].as_u64(),
            s["transport"].as_str()
        ),
        (Some("connected"), Some(1), Some(1), Some("stdio"))
    );
    assert!(s.get("env").is_none());
    assert_eq!(
        call(&app, "GET", "/api/mcp/tools", a, None).await.1,
        json!({"tools": [{"serverId": "shell-fake", "name": "echo", "description": "E", "inputSchema": {"type": "object"}, "exposure": "codemode"}]})
    );

    // Exposure, per-tool exposure, description.
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/exposure",
            a,
            Some(json!({"exposure": "direct"}))
        )
        .await
        .1,
        json!({"success": true})
    );
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/tools/echo/exposure",
            a,
            Some(json!({"exposure": "hidden"}))
        )
        .await
        .1,
        json!({"success": true})
    );
    let (_, tools) = call(&app, "GET", "/api/mcp/servers/shell-fake/tools", a, None).await;
    assert_eq!(tools["tools"][0]["exposure"], "hidden");
    assert_eq!(tools["prompts"], json!([{"name": "p"}]));
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/tools/echo/exposure",
            a,
            Some(json!({"exposure": null}))
        )
        .await
        .1,
        json!({"success": true})
    );
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/description",
            a,
            Some(json!({"description": "  Echoes.  "}))
        )
        .await
        .1,
        json!({"success": true})
    );
    let row = &stored(&pool).await[0];
    assert_eq!(
        (
            row["exposure"].as_str(),
            row.get("toolExposure"),
            row["description"].as_str()
        ),
        (Some("direct"), None, Some("Echoes."))
    );
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/nope/exposure",
            a,
            Some(json!({}))
        )
        .await,
        (StatusCode::NOT_FOUND, json!({"error": "Server not found"}))
    );

    // The editor: view without secrets, a stale revision, an edit.
    let (_, cfg) = call(&app, "GET", "/api/mcp/servers/shell-fake/config", a, None).await;
    assert_eq!(cfg["server"]["envNames"], json!(["SECRET_X"]));
    assert!(cfg["server"].get("env").is_none());
    let rev = cfg["server"]["revision"].as_str().unwrap().to_owned();
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/config",
            a,
            Some(json!({"revision": "old"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/config",
            a,
            Some(json!({"revision": rev, "bogus": 1}))
        )
        .await,
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Invalid server configuration"})
        )
    );
    assert_eq!(
        call(
            &app,
            "PUT",
            "/api/mcp/servers/shell-fake/config",
            a,
            Some(json!({"revision": rev, "envPatch": {"SECRET_X": null}}))
        )
        .await
        .1,
        json!({"success": true})
    );
    assert_eq!(stored(&pool).await[0].get("env"), Some(&json!({})));

    // Toggle off disconnects; connect of an unknown id.
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/mcp/servers/shell-fake/toggle",
            a,
            Some(json!({"enabled": false}))
        )
        .await
        .1,
        json!({"success": true})
    );
    assert_eq!(
        call(&app, "GET", "/api/mcp/servers", a, None).await.1["servers"][0]["status"],
        "disconnected"
    );
    assert_eq!(
        call(&app, "GET", "/api/mcp/servers/shell-fake/tools", a, None)
            .await
            .1,
        json!({"error": "Server not connected"})
    );
    assert_eq!(
        call(&app, "POST", "/api/mcp/servers/none/connect", a, None).await,
        (StatusCode::OK, json!({"error": "Server not found"}))
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/mcp/servers/none/toggle",
            a,
            Some(json!({"enabled": true}))
        )
        .await
        .1,
        json!({"error": "Server not found"})
    );

    // Streamable HTTP; a dead command reports Node's spawn error.
    let url = http_server().await;
    call(
        &app,
        "POST",
        "/api/mcp/servers",
        a,
        Some(json!({"id": "web", "name": "Web", "transport": "streamable-http", "sseUrl": url})),
    )
    .await;
    assert_eq!(
        call(&app, "GET", "/api/mcp/servers/web/tools", a, None)
            .await
            .1["tools"][0]["name"],
        "remote"
    );
    call(&app, "POST", "/api/mcp/servers", a, Some(json!({"id": "dead", "name": "Dead", "command": "/nonexistent/mcp", "isEnabled": false}))).await;
    assert_eq!(
        call(&app, "POST", "/api/mcp/servers/dead/connect", a, None)
            .await
            .1,
        json!({"error": "spawn /nonexistent/mcp ENOENT"})
    );

    // Circuit breaker views.
    assert_eq!(
        call(&app, "POST", "/api/mcp/circuit/web/reset", a, None)
            .await
            .1,
        json!({"reset": true, "state": {"state": "closed", "failureCount": 0, "cooldownRemainingMs": 0}})
    );
    assert_eq!(
        call(&app, "GET", "/api/mcp/circuit", a, None).await.1["circuits"][0]["serverId"],
        "web"
    );

    assert_eq!(
        call(&app, "POST", "/api/mcp/servers/web/disconnect", a, None).await,
        (StatusCode::OK, json!({"success": true}))
    );
    assert_eq!(
        call(&app, "GET", "/api/mcp/servers/web/tools", a, None).await,
        (StatusCode::OK, json!({"error": "Server not connected"}))
    );
    assert_eq!(
        call(&app, "POST", "/api/mcp/servers/web/connect", a, None).await,
        (StatusCode::OK, json!({"success": true}))
    );

    // Delete disconnects and saves.
    for id in ["shell-fake", "web", "dead"] {
        assert_eq!(
            call(&app, "DELETE", &format!("/api/mcp/servers/{id}"), a, None)
                .await
                .1,
            json!({"deleted": true})
        );
    }
    assert_eq!(
        call(&app, "DELETE", "/api/mcp/servers/web", a, None)
            .await
            .1,
        json!({"deleted": false})
    );
    assert_eq!(stored(&pool).await, json!([]));
}
