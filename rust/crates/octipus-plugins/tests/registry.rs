//! The plugin server registry on a real Postgres (P3r-b):
//!
//! - the Reader, installed and enabled through the Rust service, starts in
//!   the registry, lists its declared tools, and its calls answer as Node's
//!   Reader does: the wasm Reader (`rust/plugins/reader`) and Node's
//!   (`plugins/reader`, `node server.mjs`, run here as a `package` in bwrap
//!   behind its egress proxy; Node only as the reference) get the same
//!   answers from one fake host API, and both reach it stamped;
//! - the isolation suites' success and refusal paths that run through the
//!   start check: sandbox (sandbox.isolation.test.ts), in-process
//!   (in-process.isolation.test.ts), and the installed-package half of
//!   remote.isolation.test.ts (changed files, signature file, revoked key).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "common/mod.rs"]
mod wasm_common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{Pg, repo_root};
use octipus_plugins::declarations::SandboxHost;
use octipus_plugins::integrity::CONTENT_MISMATCH_PROBLEM;
use octipus_plugins::registry::{PluginServers, RegistryConfig, server_id};
use octipus_plugins::service::{
    Change, InstallOptions, PluginConfig, PluginPackageError, PluginPackages, PluginVault,
    SIGNATURE_FILE_CHANGED_PROBLEM,
};
use octipus_plugins::testing::{FakeHost, Seen};
use octipus_plugins::wasm::Limits;
use octipus_tools::egress_proxy::ProxyOptions;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const ACTOR: &str = "11111111-1111-4111-8111-111111111111";
const ALL: [&str; 4] = ["web:read", "model:complete", "notes:write", "tasks:write"];

/// A vault with values (the server's environment reads them).
#[derive(Default)]
struct MemVault(Mutex<HashMap<String, String>>);

impl PluginVault for &MemVault {
    async fn system_secret_names(&self) -> Result<Vec<String>, PluginPackageError> {
        Ok(self.0.lock().unwrap().keys().cloned().collect())
    }
    async fn set_system_secret(
        &self,
        name: &str,
        value: &str,
        _: &str,
        _: &[&str],
    ) -> Result<(), PluginPackageError> {
        self.0.lock().unwrap().insert(name.into(), value.into());
        Ok(())
    }
    async fn delete_system_secret(&self, name: &str) -> Result<(), PluginPackageError> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }
    async fn system_secret(&self, name: &str) -> Result<Option<String>, PluginPackageError> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }
}

async fn migrated(url: &str) -> PgPool {
    let pool = PgPool::connect(url).await.unwrap();
    let migrations = octipus_db::read_migrations(&repo_root().join("src/db/migrations")).unwrap();
    octipus_db::migrate(&mut pool.acquire().await.unwrap(), &migrations)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, email) VALUES ($1::uuid, 'admin', 'admin@example.test')",
    )
    .bind(ACTOR)
    .execute(&pool)
    .await
    .unwrap();
    pool
}

/// A second migrated database on the same server.
async fn another_db(pg: &Pg, first: &PgPool, name: &str) -> PgPool {
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(first)
        .await
        .unwrap();
    let url = pg
        .url
        .rsplit_once('/')
        .map(|(base, _)| format!("{base}/{name}"))
        .unwrap();
    migrated(&url).await
}

fn sandbox(required: bool, runner: Option<&str>) -> SandboxHost {
    SandboxHost {
        required,
        runner: runner.map(str::to_owned),
        unavailable: runner.is_none().then(|| "bwrap not found".to_owned()),
    }
}

fn config(workspace: &Path, sandbox: SandboxHost) -> PluginConfig {
    PluginConfig {
        workspace_root: workspace.to_path_buf(),
        bundled_root: Some(repo_root().join("plugins")),
        require_signature: false,
        trusted_publishers: Vec::new(),
        revoked_keys: Vec::new(),
        sandbox,
        extensions_dir: None,
    }
}

/// The `octipus-egress-bridge` launcher, built into the workspace target directory.
fn launcher() -> PathBuf {
    let ws = wasm_common::workspace();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = std::process::Command::new(cargo)
        .args([
            "build",
            "-q",
            "-p",
            "octipus-tools",
            "--bin",
            "octipus-egress-bridge",
        ])
        .current_dir(&ws)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "building the egress bridge launcher failed"
    );
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| ws.join("target"), PathBuf::from);
    let path = target.join("debug/octipus-egress-bridge");
    assert!(path.is_file(), "{}", path.display());
    path
}

fn registry(host_api: Option<SocketAddr>, launcher: Option<PathBuf>) -> Arc<PluginServers> {
    Arc::new(
        PluginServers::new(RegistryConfig {
            host_api,
            launcher,
            socket_parent: None,
            proxy: ProxyOptions {
                decide: Arc::new(|_| None),
                resolve: Arc::new(|name: String| {
                    Box::pin(octipus_models::ssrf::system_resolve(name))
                }),
                is_private: octipus_models::ssrf::is_private_ip,
            },
            limits: Limits::default(),
        })
        .unwrap(),
    )
}

fn enable_with_scopes(scopes: &[&str]) -> Change {
    Change {
        approve_host_scopes: Some(json!(scopes)),
        enabled: Some(true),
        ..Change::default()
    }
}

/// The wasm Reader as a package directory: its manifest and the built component.
fn wasm_reader_dir(into: &Path) -> PathBuf {
    let (src, wasm) = wasm_common::built("plugins/reader", "reader");
    let dir = into.join("reader");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        src.join("octipus-plugin.json"),
        dir.join("octipus-plugin.json"),
    )
    .unwrap();
    std::fs::copy(wasm, dir.join("reader.wasm")).unwrap();
    dir
}

fn host_answer(req: &Seen) -> (u16, Value) {
    match req.path.as_str() {
        "/api/plugin-host/web/read" => (
            200,
            json!({
                "url": req.body["url"], "title": "A plan", "byline": "Ada", "siteName": "Example News",
                "publishedAt": "2026-11-01T00:00:00Z", "contentHtml": "<p>Buy milk. Call Bob.</p>",
                "textContent": "Buy milk. Call Bob.", "wordCount": 4, "estReadMinutes": 1, "truncated": false,
            }),
        ),
        "/api/plugin-host/model/complete" => (
            200,
            json!({ "output": "- Buy milk\n- Call Bob\n- buy milk", "model": "test" }),
        ),
        "/api/plugin-host/notes" => (200, json!({ "id": "n1", "slug": "a-plan" })),
        "/api/plugin-host/tasks" => (
            200,
            json!({ "id": format!("t-{}", req.body["title"].as_str().unwrap_or("")), "title": req.body["title"], "status": "open" }),
        ),
        _ => (404, json!({ "error": "nope" })),
    }
}

fn grant(scopes: &[&str]) -> Map<String, Value> {
    json!({ "token": "ocph_test", "expiresAt": "2026-12-16T12:00:00.000Z", "scopes": scopes })
        .as_object()
        .unwrap()
        .clone()
}

async fn audit_ops(pool: &PgPool, name: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT details->>'op' FROM audit_log WHERE resource_type = 'plugin_package' AND resource_id = $1 AND user_id = 'system' ORDER BY created_at")
        .bind(name)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reader_runs_through_the_registry_and_answers_as_nodes() {
    assert!(
        octipus_tools::shell::sandbox::detect_runner().is_some(),
        "this test needs bwrap or firejail"
    );
    let pg = Pg::start();
    let wasm_db = migrated(&pg.url).await;
    let node_db = another_db(&pg, &wasm_db, "node_side").await;
    let host = FakeHost::start(Arc::new(host_answer)).await.unwrap();
    let api: SocketAddr = host.url.trim_start_matches("http://").parse().unwrap();
    let vault = MemVault::default();

    // The wasm Reader, installed from a directory and enabled with its scopes.
    let wasm_ws = tempfile::tempdir().unwrap();
    let staged = tempfile::tempdir().unwrap();
    let wasm_reg = registry(Some(api), None);
    let wasm_svc = PluginPackages::new(
        wasm_db.clone(),
        config(wasm_ws.path(), sandbox(true, Some("bwrap"))),
        wasm_reg.clone(),
        &vault,
    );
    wasm_svc
        .install_from_directory(
            &wasm_reader_dir(staged.path()),
            ACTOR,
            &InstallOptions::default(),
        )
        .await
        .unwrap();
    wasm_svc
        .configure("reader", &enable_with_scopes(&ALL), ACTOR)
        .await
        .unwrap();

    // Node's Reader, the bundled one, as a sandboxed `package` behind its proxy.
    let node_ws = tempfile::tempdir().unwrap();
    let node_reg = registry(Some(api), Some(launcher()));
    let node_svc = PluginPackages::new(
        node_db.clone(),
        config(node_ws.path(), sandbox(true, Some("bwrap"))),
        node_reg.clone(),
        &vault,
    );
    node_svc
        .install_bundled("reader", ACTOR, false)
        .await
        .unwrap();
    node_svc
        .configure("reader", &enable_with_scopes(&ALL), ACTOR)
        .await
        .unwrap();

    for (reg, svc, runtime) in [
        (&wasm_reg, &wasm_svc, "wasm"),
        (&node_reg, &node_svc, "package"),
    ] {
        // Before a sync nothing runs; the view says so.
        assert!(
            !svc.package_view("reader").await.unwrap()["connected"]
                .as_bool()
                .unwrap()
        );
        reg.sync(svc).await.unwrap();
        let state = reg.servers();
        assert_eq!(state.len(), 1, "{state:?}");
        assert_eq!(state[0].id, "plugin-reader");
        assert_eq!(state[0].runtime, runtime);
        assert!(state[0].connected, "{runtime}: {:?}", state[0].problem);
        assert_eq!(state[0].problem, None);
        assert_eq!(
            reg.listing("plugin-reader").as_deref(),
            Some("Reader (plugin reader), 4 tools")
        );
        let view = svc.package_view("reader").await.unwrap();
        assert_eq!(view["connected"], true, "{view}");
        assert_eq!(view["problem"], Value::Null, "{view}");
    }

    // The tool registry lists the same declared tools, in manifest order, with the manifest's words.
    let listed = |reg: &PluginServers| {
        reg.tools()
            .into_iter()
            .map(|t| (t.server_id, t.name, t.effect, t.description))
            .collect::<Vec<_>>()
    };
    let wasm_tools = listed(&wasm_reg);
    assert_eq!(
        wasm_tools.iter().map(|t| t.1.as_str()).collect::<Vec<_>>(),
        // The manifest as Postgres keeps it (jsonb orders keys by length); Node reads the same row.
        ["read_url", "save_note", "create_tasks", "reader_action"]
    );
    assert_eq!(wasm_tools, listed(&node_reg));

    // Each call: the same result, the same host API requests, both stamped live.
    let calls = [
        ("read_url", json!({ "url": "https://news.example.com/a" })),
        (
            "read_url",
            json!({ "url": "https://news.example.com/a", "includeHtml": true }),
        ),
        ("read_url", json!({ "url": "file:///etc/passwd" })),
        (
            "reader_action",
            json!({ "action": "action_items", "url": "https://news.example.com/a" }),
        ),
        ("reader_action", json!({ "action": "explode", "text": "x" })),
        (
            "save_note",
            json!({ "title": "A plan", "body": "Buy milk.", "url": "https://news.example.com/a" }),
        ),
        (
            "create_tasks",
            json!({ "items": ["Buy milk", "buy  milk", "  Call   Bob "], "url": "https://news.example.com/a", "title": "A plan" }),
        ),
    ];
    for (tool, args) in calls {
        host.clear();
        let wasm = wasm_reg
            .call(
                &wasm_svc,
                &server_id("reader"),
                tool,
                &args,
                Some(grant(&ALL)),
            )
            .await
            .unwrap();
        let wasm_seen = host.seen();
        host.clear();
        let node = node_reg
            .call(
                &node_svc,
                &server_id("reader"),
                tool,
                &args,
                Some(grant(&ALL)),
            )
            .await
            .unwrap();
        let node_seen = host.seen();
        assert_eq!(wasm, node, "{tool} {args}");
        assert_eq!(wasm_seen, node_seen, "{tool} {args}");
        for s in &wasm_seen {
            assert_eq!(s.egress, Some(("reader".to_owned(), true)), "{tool}: {s:?}");
            assert_eq!(s.auth.as_deref(), Some("Bearer ocph_test"));
        }
    }
    // Without a grant the call reaches no host, on either runtime.
    host.clear();
    for (reg, svc) in [(&wasm_reg, &wasm_svc), (&node_reg, &node_svc)] {
        let r = reg
            .call(
                svc,
                "plugin-reader",
                "read_url",
                &json!({ "url": "https://x.example.com" }),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r["isError"], true, "{r}");
    }
    assert!(host.seen().is_empty());
    // An undeclared tool or an unknown server is refused before anything runs.
    assert!(
        wasm_reg
            .call(&wasm_svc, "plugin-reader", "nope", &json!({}), None)
            .await
            .is_err()
    );
    assert!(
        wasm_reg
            .call(&wasm_svc, "plugin-other", "read_url", &json!({}), None)
            .await
            .is_err()
    );

    // Disabled: the server stays registered, stopped, and lists no tools.
    for (reg, svc) in [(&wasm_reg, &wasm_svc), (&node_reg, &node_svc)] {
        svc.configure(
            "reader",
            &Change {
                enabled: Some(false),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap();
        reg.sync(svc).await.unwrap();
        let state = &reg.servers()[0];
        assert!(
            !state.enabled && !state.connected && state.problem.is_none(),
            "{state:?}"
        );
        assert!(reg.tools().is_empty());
        // Uninstalled: gone.
        svc.uninstall("reader", ACTOR).await.unwrap();
        reg.sync(svc).await.unwrap();
        assert!(reg.servers().is_empty());
    }
}

/// sandbox.isolation.test.ts and the echo fixture: settings and secrets in
/// the environment, undeclared tools hidden, the sandbox rules at start.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_check_enforces_the_sandbox_and_the_approved_content() {
    let pg = Pg::start();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let echo = repo_root().join("src/plugins/packages/fixtures/echo-plugin");

    // plugins.sandbox off: a local package runs unwrapped, and is said to.
    let reg = registry(None, None);
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        reg.clone(),
        &vault,
    );
    svc.install_from_directory(&echo, ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    svc.configure(
        "echo-plugin",
        &Change {
            settings: Some(json!({ "region": "eu" })),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    svc.set_secret("echo-plugin", "ECHO_TOKEN", Some("tok-1"), ACTOR)
        .await
        .unwrap();
    svc.configure(
        "echo-plugin",
        &Change {
            enabled: Some(true),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    reg.sync(&svc).await.unwrap();
    let state = &reg.servers()[0];
    assert!(state.connected, "{state:?}");
    // The declared tools only: `undeclared_tool` stays hidden.
    let names: Vec<String> = reg.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["echo", "env_report", "send_letter"]);
    assert!(
        reg.call(
            &svc,
            "plugin-echo-plugin",
            "undeclared_tool",
            &json!({}),
            None
        )
        .await
        .is_err()
    );
    let r = reg
        .call(
            &svc,
            "plugin-echo-plugin",
            "echo",
            &json!({ "text": "hi" }),
            None,
        )
        .await
        .unwrap();
    assert_eq!(r["content"][0]["text"], "hi");
    let r = reg
        .call(&svc, "plugin-echo-plugin", "env_report", &json!({}), None)
        .await
        .unwrap();
    let env: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(env["region"], "eu");
    assert_eq!(env["token"], "tok-1");
    assert_eq!(
        env["cwd"],
        ws.path()
            .join("plugin-packages/echo-plugin")
            .to_string_lossy()
            .as_ref()
    );
    let names: Vec<&str> = env["names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    // Unwrapped with declared hosts: pointed at its proxy (advice only); nothing of the server's own environment.
    for n in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "OCTIPUS_PLUGIN_DATA_DIR",
        "OCTIPUS_SETTING_REGION",
        "ECHO_TOKEN",
        "PATH",
    ] {
        assert!(names.contains(&n), "{n}: {names:?}");
    }
    assert!(
        !names.contains(&"OCTIPUS_HOST_URL"),
        "no host scopes: {names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|n| n.starts_with("DATABASE") || n.starts_with("CARGO")),
        "{names:?}"
    );

    // A marketplace package still requires the sandbox, whatever plugins.sandbox says.
    sqlx::query("UPDATE plugin_packages SET origin = '{\"source\":\"marketplace\"}'::jsonb WHERE name = 'echo-plugin'")
        .execute(&pool)
        .await
        .unwrap();
    reg.sync(&svc).await.unwrap();
    let state = &reg.servers()[0];
    assert!(!state.connected);
    let problem = state.problem.clone().unwrap();
    assert!(
        problem.starts_with("Not sandboxed on this host, so it does not run (a plugin from the marketplace always runs in a sandbox)"),
        "{problem}"
    );
    assert_eq!(
        svc.package_view("echo-plugin").await.unwrap()["problem"],
        Value::String(problem.clone())
    );
    assert!(
        reg.call(&svc, "plugin-echo-plugin", "echo", &json!({}), None)
            .await
            .is_err()
    );
    sqlx::query("UPDATE plugin_packages SET origin = '{\"source\":\"directory\"}'::jsonb WHERE name = 'echo-plugin'")
        .execute(&pool)
        .await
        .unwrap();

    // Required and no runner here: a package enabled earlier does not start, audited once.
    let required = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(true, None)),
        reg.clone(),
        &vault,
    );
    reg.sync(&required).await.unwrap();
    reg.sync(&required).await.unwrap();
    let state = &reg.servers()[0];
    assert!(!state.connected);
    assert_eq!(
        state.problem.as_deref(),
        Some(
            "Not sandboxed on this host, so it does not run (plugins.sandbox is required): bwrap not found"
        )
    );
    // One row per distinct refusal (the marketplace one above, this one); the second sync adds none.
    assert_eq!(
        audit_ops(&pool, "echo-plugin").await,
        ["sandbox_unavailable", "sandbox_unavailable"]
    );

    // Files changed since approval: not started, audited once; calls refused too.
    reg.sync(&svc).await.unwrap();
    assert!(reg.servers()[0].connected);
    let dir = ws.path().join("plugin-packages/echo-plugin");
    std::fs::write(dir.join("planted.mjs"), "// not approved").unwrap();
    // A call within the check's cache window still runs the approved check result; a sync checks again.
    reg.sync(&svc).await.unwrap();
    reg.sync(&svc).await.unwrap();
    let state = &reg.servers()[0];
    assert!(!state.connected);
    assert_eq!(state.problem.as_deref(), Some(CONTENT_MISMATCH_PROBLEM));
    assert_eq!(
        audit_ops(&pool, "echo-plugin").await,
        [
            "sandbox_unavailable",
            "sandbox_unavailable",
            "content_mismatch"
        ]
    );
    std::fs::remove_file(dir.join("planted.mjs")).unwrap();

    // A signature file that was not approved: not started.
    std::fs::write(dir.join("octipus-plugin.sig"), "{}").unwrap();
    reg.sync(&svc).await.unwrap();
    let problem = reg.servers()[0].problem.clone().unwrap();
    assert!(
        problem.ends_with("remove it or sign the package again, then approve its content"),
        "{problem}"
    );
    std::fs::remove_file(dir.join("octipus-plugin.sig")).unwrap();

    // No hash recorded (installed before pinning): pinned on first start, audited, and it runs.
    sqlx::query("UPDATE plugin_packages SET content_hash = NULL WHERE name = 'echo-plugin'")
        .execute(&pool)
        .await
        .unwrap();
    reg.sync(&svc).await.unwrap();
    assert!(reg.servers()[0].connected, "{:?}", reg.servers()[0].problem);
    let pinned: Option<String> =
        sqlx::query_scalar("SELECT content_hash FROM plugin_packages WHERE name = 'echo-plugin'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(pinned.is_some_and(|h| h.starts_with("sha256:")));
    assert_eq!(
        audit_ops(&pool, "echo-plugin").await,
        [
            "sandbox_unavailable",
            "sandbox_unavailable",
            "content_mismatch",
            "signature_file_refused",
            "content_pinned_first_use"
        ]
    );
    // A recorded signature hash with no signature file on disk: the file changed since approval.
    sqlx::query(
        "UPDATE plugin_packages SET signature_hash = 'deadbeef' WHERE name = 'echo-plugin'",
    )
    .execute(&pool)
    .await
    .unwrap();
    reg.sync(&svc).await.unwrap();
    assert_eq!(
        reg.servers()[0].problem.as_deref(),
        Some(SIGNATURE_FILE_CHANGED_PROBLEM)
    );
}

/// in-process.isolation.test.ts on this host (D14): an in-process package
/// installs and lists, but never gets a server and never starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_in_process_package_never_gets_a_server() {
    let pg = Pg::start();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let reg = registry(None, None);
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(true, Some("bwrap"))),
        reg.clone(),
        &vault,
    );
    let inproc = repo_root().join("src/plugins/packages/fixtures/inproc-plugin");
    svc.install_from_directory(&inproc, ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    // Even marked enabled by hand (a row Node wrote), nothing starts.
    sqlx::query("UPDATE plugin_packages SET enabled = true WHERE name = 'inproc'")
        .execute(&pool)
        .await
        .unwrap();
    reg.sync(&svc).await.unwrap();
    assert!(reg.servers().is_empty());
    assert!(reg.tools().is_empty());
    let why = svc.check_before_start("inproc").await.unwrap().unwrap();
    assert!(why.contains("this server never loads"), "{why}");
    let view = svc.package_view("inproc").await.unwrap();
    assert_eq!(view["connected"], false);
    assert!(
        view["problem"].as_str().unwrap().contains("never loads"),
        "{view}"
    );
    // A package that is not installed is refused by name.
    assert_eq!(
        svc.check_before_start("ghost").await.unwrap().as_deref(),
        Some("Plugin package ghost is not installed")
    );
}
