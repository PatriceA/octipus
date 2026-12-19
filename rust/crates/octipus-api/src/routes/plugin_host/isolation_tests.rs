//! KI #67: whatever its isolation mode, a plugin reaches only its own data
//! and the host capabilities its call was granted.
//!
//! - sandbox (`package` in bwrap, `wasm` in wasmtime): its requests carry
//!   the egress proxy's stamp for its package; the stamp, the token and the
//!   store are all bound to that one package (and the store to one user);
//! - remote (a package installed from a URL runs in the same sandbox), and
//!   any caller outside the package's proxy: a leaked live token is useless
//!   without the stamp key only that proxy holds;
//! - in-process (a hooks component): no egress key is ever registered for
//!   it, so even a token minted under its name opens nothing
//!   (`PluginServers::call` hands a hooks runner no grant at all, and the
//!   component's own files/network/environment refusals are
//!   `octipus-plugins/tests/registry.rs` `in_process_suite`).
#![allow(clippy::unwrap_used, clippy::expect_used)] // tests: a panic fails the test

use axum::http::StatusCode;
use octipus_tools::egress_proxy::{EgressKey, HOST_API_EGRESS_HEADER, HOST_API_EGRESS_KEY_HEADER};
use serde_json::{Value, json};

use super::tests::{USER, WS, app, grant, send, start_pg_as};
use super::{mint_host_token, now_ms};

const USER2: &str = "7a000000-0000-4000-8000-000000000002";
const WS2: &str = "7b000000-0000-4000-8000-000000000002";

fn token(plugin: &str, user: &str, scopes: &[&str]) -> String {
    let (t, _) = mint_host_token(grant(plugin, user, scopes), 30_000, now_ms()).unwrap();
    format!("Bearer {t}")
}

fn refused(out: &(StatusCode, Value, Option<String>), status: StatusCode, code: &str, why: &str) {
    assert_eq!(
        (out.0, out.1["code"].as_str()),
        (status, Some(code)),
        "{why}: {}",
        out.1
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one container, the three modes
async fn each_isolation_mode_reaches_only_its_own_data_and_grants_issue67() {
    let (_pg, pool) = start_pg_as("isolation").await;
    let store = r#"{"quotaBytes":4096}"#;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, is_admin) VALUES ('{USER}', 'iso1', false), ('{USER2}', 'iso2', false);
         INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind) VALUES
           ('{WS}', '{USER}', 'default', 'Default', 'default', true, 'personal'),
           ('{WS2}', '{USER2}', 'default', 'Default', 'default2', true, 'personal');
         INSERT INTO plugin_packages (name, version, manifest, enabled, settings) VALUES
           ('iso-sandbox', '1.0.0', '{{\"name\":\"iso-sandbox\",\"store\":{store}}}', true, '{{}}'),
           ('iso-remote', '1.0.0', '{{\"name\":\"iso-remote\",\"store\":{store}}}', true, '{{}}'),
           ('iso-inproc', '1.0.0', '{{\"name\":\"iso-inproc\",\"runtime\":\"in-process\",\"entry\":\"hooks.wasm\",\"store\":{store}}}', true, '{{}}');"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let app = app(pool.clone());
    let ip = "10.9.67.1";
    let sandbox_key = EgressKey::register("iso-sandbox");
    let remote_key = EgressKey::register("iso-remote");
    let via = |plugin: &'static str, key: &'static str, bearer: &str| {
        vec![
            (HOST_API_EGRESS_HEADER, plugin),
            (HOST_API_EGRESS_KEY_HEADER, key),
            (
                "authorization",
                Box::leak(bearer.to_owned().into_boxed_str()),
            ),
        ]
    };
    let sk: &'static str = Box::leak(sandbox_key.key().to_owned().into_boxed_str());
    let rk: &'static str = Box::leak(remote_key.key().to_owned().into_boxed_str());

    // ── sandbox: its own entry, under its own stamp and token ──
    let a = token(
        "iso-sandbox",
        USER,
        &["store:read", "store:write", "notes:read"],
    );
    let h_a = via("iso-sandbox", sk, &a);
    let put = json!({"value": "sandbox secret"});
    let out = send(
        &app,
        "PUT",
        "/api/plugin-host/store/k",
        Some(&put),
        &h_a,
        ip,
    )
    .await;
    assert_eq!(
        (out.0, out.1.clone()),
        (StatusCode::OK, json!({"version": 1}))
    );
    let out = send(&app, "GET", "/api/plugin-host/store/k", None, &h_a, ip).await;
    assert_eq!(out.1["value"], "sandbox secret");
    // Capabilities its call was not granted.
    let note = json!({"title": "t"});
    for (m, p, body, scope) in [
        ("POST", "/api/plugin-host/notes", Some(&note), "notes:write"),
        ("POST", "/api/plugin-host/notify", Some(&note), "notify"),
        ("GET", "/api/plugin-host/tasks", None, "tasks:read"),
    ] {
        let out = send(&app, m, p, body, &h_a, ip).await;
        refused(&out, StatusCode::FORBIDDEN, "scope_missing", scope);
        assert_eq!(
            out.1["error"],
            format!("This call's token does not carry the scope {scope}")
        );
    }
    // Another user's call of the same package sees none of the first user's entries.
    let other_user = via(
        "iso-sandbox",
        sk,
        &token("iso-sandbox", USER2, &["store:read", "store:write"]),
    );
    let out = send(
        &app,
        "GET",
        "/api/plugin-host/store/k",
        None,
        &other_user,
        ip,
    )
    .await;
    refused(
        &out,
        StatusCode::NOT_FOUND,
        "not_found",
        "another user's entry",
    );

    // ── remote: another package, the same user ──
    let b = token("iso-remote", USER, &["store:read", "store:write"]);
    let h_b = via("iso-remote", rk, &b);
    let out = send(&app, "GET", "/api/plugin-host/store/k", None, &h_b, ip).await;
    refused(
        &out,
        StatusCode::NOT_FOUND,
        "not_found",
        "another package's entry",
    );
    let out = send(&app, "GET", "/api/plugin-host/store", None, &h_b, ip).await;
    assert_eq!(out.0, StatusCode::OK, "{}", out.1);
    assert!(!out.1.to_string().contains("sandbox secret"), "{}", out.1);
    let out = send(
        &app,
        "PUT",
        "/api/plugin-host/store/k",
        Some(&json!({"value": "remote"})),
        &h_b,
        ip,
    )
    .await;
    assert_eq!(out.0, StatusCode::OK, "its own key k, not the sandbox's");
    // Its token through the other package's proxy, and the reverse.
    let out = send(
        &app,
        "GET",
        "/api/plugin-host/store/k",
        None,
        &via("iso-sandbox", sk, &b),
        ip,
    )
    .await;
    refused(
        &out,
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "remote token via sandbox proxy",
    );
    let out = send(
        &app,
        "GET",
        "/api/plugin-host/store/k",
        None,
        &via("iso-remote", rk, &a),
        ip,
    )
    .await;
    refused(
        &out,
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "sandbox token via remote proxy",
    );
    // Claiming its own name with the other proxy's key, or off-proxy with a live token.
    let out = send(
        &app,
        "GET",
        "/api/plugin-host/store/k",
        None,
        &via("iso-remote", sk, &b),
        ip,
    )
    .await;
    refused(
        &out,
        StatusCode::UNAUTHORIZED,
        "not_via_proxy",
        "another proxy's key",
    );
    let off_proxy = [
        ("authorization", b.as_str()),
        (HOST_API_EGRESS_HEADER, "iso-remote"),
    ];
    let out = send(
        &app,
        "GET",
        "/api/plugin-host/store/k",
        None,
        &off_proxy,
        "10.9.67.2",
    )
    .await;
    refused(
        &out,
        StatusCode::UNAUTHORIZED,
        "not_via_proxy",
        "off-proxy leaked token",
    );

    // ── in-process: no proxy key exists for it, so no token opens anything ──
    let c = token(
        "iso-inproc",
        USER,
        &["store:read", "store:write", "notes:read", "notify"],
    );
    for key in [sk, rk, "guess"] {
        let out = send(
            &app,
            "GET",
            "/api/plugin-host/store/k",
            None,
            &via("iso-inproc", key, &c),
            ip,
        )
        .await;
        refused(
            &out,
            StatusCode::UNAUTHORIZED,
            "not_via_proxy",
            "in-process stamp",
        );
    }
    let out = send(
        &app,
        "GET",
        "/api/plugin-host/store/k",
        None,
        &via("iso-sandbox", sk, &c),
        ip,
    )
    .await;
    refused(
        &out,
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "in-process token via sandbox proxy",
    );

    // Each entry is still where its own package put it, and only there.
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT package_name, user_id::text, value::text FROM plugin_store ORDER BY package_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            ("iso-remote".into(), USER.into(), r#""remote""#.into()),
            (
                "iso-sandbox".into(),
                USER.into(),
                r#""sandbox secret""#.into()
            ),
        ]
    );
    pool.close().await;
}
