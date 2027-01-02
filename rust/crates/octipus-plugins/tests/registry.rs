//! The plugin server registry on a real Postgres (P3r-b):
//!
//! - the Reader, installed and enabled through the Rust service, starts in
//!   the registry, lists its declared tools, and its calls answer as Node's
//!   Reader did: the same results and the same stamped requests to one fake
//!   host API (saved answers);
//! - so does a `package`, a separate program in bwrap behind its egress proxy
//!   (`fixtures/host-plugin`);
//! - the isolation suites' success and refusal paths that run through the
//!   start check: sandbox (sandbox.isolation.test.ts), in-process
//!   (in-process.isolation.test.ts), and the installed-package half of
//!   remote.isolation.test.ts (changed files, signature file, revoked key).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use crate::common as wasm_common;
use crate::db_common as common;
use crate::saved;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::{Pg, repo_root};
use octipus_plugins::contributions::{BindFuture, ContributionBinder, Disposer};
use octipus_plugins::declarations::SandboxHost;
use octipus_plugins::integrity::CONTENT_MISMATCH_PROBLEM;
use octipus_plugins::registry::{PluginServers, RegistryConfig, RegistryHost, server_id};
use octipus_plugins::service::{
    Change, HostState, InstallOptions, NoHost, PluginConfig, PluginPackageError, PluginPackages,
    PluginVault, SIGNATURE_FILE_CHANGED_PROBLEM,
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

/// Records every binding and disposal; a command name can be "taken", the installer "not an admin".
#[derive(Default)]
struct Binder {
    log: Arc<Mutex<Vec<String>>>,
    taken: Mutex<bool>,
    not_admin: Mutex<bool>,
}

impl Binder {
    fn disposer(&self, what: String) -> Disposer {
        let log = self.log.clone();
        self.log.lock().unwrap().push(format!("bind {what}"));
        Box::new(move || log.lock().unwrap().push(format!("dispose {what}")))
    }
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl ContributionBinder for Binder {
    fn bind_command<'a>(
        &'a self,
        pkg: &'a str,
        decl: &'a Value,
    ) -> BindFuture<'a, Result<Disposer, String>> {
        Box::pin(async move {
            let name = decl["name"].as_str().unwrap();
            if *self.taken.lock().unwrap() {
                return Err(format!("/{name} is taken by another command"));
            }
            Ok(self.disposer(format!("{pkg} command:{name}")))
        })
    }
    fn bind_schedule(&self, pkg: &str, decl: &Value, installed_by: Option<&str>) -> Disposer {
        self.disposer(format!(
            "{pkg} schedule:{} as {}",
            decl["id"].as_str().unwrap(),
            installed_by.unwrap_or("-")
        ))
    }
    fn bind_event<'a>(
        &'a self,
        pkg: &'a str,
        decl: &'a Value,
    ) -> BindFuture<'a, Result<Disposer, String>> {
        Box::pin(async move {
            Ok(self.disposer(format!(
                "{pkg} event:{}:{}",
                decl["on"].as_str().unwrap(),
                decl["tool"].as_str().unwrap()
            )))
        })
    }
    fn bind_context(&self, pkg: &str, _: &Value) -> Disposer {
        self.disposer(format!("{pkg} context"))
    }
    fn bind_role<'a>(
        &'a self,
        pkg: &'a str,
        decl: &'a Value,
        prompt: &'a str,
    ) -> BindFuture<'a, Result<Disposer, String>> {
        Box::pin(async move {
            Ok(self.disposer(format!(
                "{pkg} role:{} ({} chars)",
                decl["id"].as_str().unwrap(),
                prompt.len()
            )))
        })
    }
    fn is_active_admin<'a>(&'a self, _: &'a str) -> BindFuture<'a, bool> {
        Box::pin(async move { !*self.not_admin.lock().unwrap() })
    }
}

/// A sample package of `tests/fixtures`.
fn sample(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

async fn migrated(url: &str) -> PgPool {
    let pool = PgPool::connect(url).await.unwrap();
    let migrations =
        octipus_db::read_migrations(&repo_root().join(octipus_db::MIGRATIONS_DIR)).unwrap();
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

/// A second migrated database on the same server, named after the first.
async fn another_db(pg: &Pg, first: &PgPool, name: &str) -> PgPool {
    let url = format!("{}_{name}", pg.url);
    let db = url.rsplit('/').next().unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
        .execute(first)
        .await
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

/// The `octipus-egress-bridge` launcher. `OCTIPUS_TEST_LAUNCHER` names the one
/// of a workspace build; a run without it builds it, as nothing else would.
fn launcher() -> PathBuf {
    if let Some(built) = std::env::var_os("OCTIPUS_TEST_LAUNCHER") {
        let built = PathBuf::from(built);
        assert!(built.is_file(), "{}", built.display());
        return built;
    }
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

/// The service's host: the registry, with no marketplace trust.
fn registry_host(reg: &Arc<PluginServers>) -> RegistryHost<NoHost> {
    RegistryHost {
        servers: reg.clone(),
        trust: NoHost,
    }
}

fn registry(host_api: Option<SocketAddr>, launcher: Option<PathBuf>) -> Arc<PluginServers> {
    registry_with(host_api, launcher, Arc::new(Binder::default()))
}

fn registry_with(
    host_api: Option<SocketAddr>,
    launcher: Option<PathBuf>,
    binder: Arc<Binder>,
) -> Arc<PluginServers> {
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
            binder,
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
    std::fs::create_dir(dir.join("ui")).unwrap();
    for file in std::fs::read_dir(src.join("ui")).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), dir.join("ui").join(file.file_name())).unwrap();
    }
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
async fn the_reader_and_a_sandboxed_package_run_through_the_registry() {
    assert!(
        octipus_tools::shell::sandbox::detect_runner().is_some(),
        "this test needs bwrap or firejail"
    );
    let pg = Pg::migrated();
    let wasm_db = migrated(&pg.url).await;
    let package_db = another_db(&pg, &wasm_db, "package_side").await;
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
        registry_host(&wasm_reg),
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

    // A separate program as a sandboxed `package` behind its proxy.
    let package_ws = tempfile::tempdir().unwrap();
    let package_reg = registry(Some(api), Some(launcher()));
    let package_svc = PluginPackages::new(
        package_db.clone(),
        config(package_ws.path(), sandbox(true, Some("bwrap"))),
        registry_host(&package_reg),
        &vault,
    );
    package_svc
        .install_from_directory(&sample("host-plugin"), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    package_svc
        .configure("host-plugin", &enable_with_scopes(&["web:read"]), ACTOR)
        .await
        .unwrap();

    for (reg, svc, runtime, name, listing) in [
        (
            &wasm_reg,
            &wasm_svc,
            "wasm",
            "reader",
            "Reader (plugin reader), 4 tools",
        ),
        (
            &package_reg,
            &package_svc,
            "package",
            "host-plugin",
            "Host (test fixture) (plugin host-plugin), 1 tool",
        ),
    ] {
        // Before a sync nothing runs; the view says so.
        assert!(
            !svc.package_view(name).await.unwrap()["connected"]
                .as_bool()
                .unwrap()
        );
        reg.sync_with(svc).await.unwrap();
        let state = reg.servers();
        assert_eq!(state.len(), 1, "{state:?}");
        assert_eq!(state[0].id, server_id(name));
        assert_eq!(state[0].runtime, runtime);
        assert!(state[0].connected, "{runtime}: {:?}", state[0].problem);
        assert_eq!(state[0].problem, None);
        assert_eq!(reg.listing(&server_id(name)).as_deref(), Some(listing));
        let view = svc.package_view(name).await.unwrap();
        assert_eq!(view["connected"], true, "{view}");
        assert_eq!(view["problem"], Value::Null, "{view}");
    }

    // The tool registry lists the declared tools, in manifest order, with the manifest's words.
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(staged.path().join("reader/octipus-plugin.json")).unwrap(),
    )
    .unwrap();
    // The manifest as Postgres keeps it: jsonb orders keys by length.
    let names = ["read_url", "save_note", "create_tasks", "reader_action"];
    let listed = wasm_reg.tools();
    assert_eq!(listed.len(), names.len());
    for (tool, name) in listed.iter().zip(names) {
        let declared = &manifest["tools"][name];
        assert_eq!(tool.server_id, "plugin-reader");
        assert_eq!(tool.name, name);
        assert_eq!(json!(tool.effect), declared["effect"], "{name}");
        assert_eq!(json!(tool.description), declared["description"], "{name}");
    }

    // Each call: Node's result and its requests to the host API, stamped live.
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
        let requests: Vec<Value> = wasm_seen
            .iter()
            .map(|s| {
                json!({
                    "method": s.method, "path": s.path, "auth": s.auth,
                    "body": s.body, "egress": s.egress,
                })
            })
            .collect();
        assert_eq!(
            json!({ "result": wasm, "requests": requests }),
            saved::saved("reader-calls", &format!("{tool} {args}")),
            "{tool} {args}"
        );
    }
    // The separate program gets through its proxy, stamped as itself.
    host.clear();
    let r = package_reg
        .call(
            &package_svc,
            &server_id("host-plugin"),
            "read_url",
            &json!({ "url": "https://news.example.com/a" }),
            Some(grant(&["web:read"])),
        )
        .await
        .unwrap();
    assert_eq!(r["content"][0]["text"], "A plan", "{r}");
    let seen = host.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].path, "/api/plugin-host/web/read");
    assert_eq!(seen[0].body, json!({ "url": "https://news.example.com/a" }));
    assert_eq!(seen[0].egress, Some(("host-plugin".to_owned(), true)));
    assert_eq!(seen[0].auth.as_deref(), Some("Bearer ocph_test"));

    // Without a grant the call reaches no host, on either runtime.
    host.clear();
    for (reg, svc, name) in [
        (&wasm_reg, &wasm_svc, "reader"),
        (&package_reg, &package_svc, "host-plugin"),
    ] {
        let r = reg
            .call(
                svc,
                &server_id(name),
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
    for (reg, svc, name) in [
        (&wasm_reg, &wasm_svc, "reader"),
        (&package_reg, &package_svc, "host-plugin"),
    ] {
        svc.configure(
            name,
            &Change {
                enabled: Some(false),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap();
        // Before the owner's sync stops it, a call is already refused and
        // reaches no host: the runner was built for the enabled row.
        let before = host.seen().len();
        let refused = reg
            .call(
                svc,
                &server_id(name),
                "read_url",
                &json!({ "url": "https://x.example.com" }),
                Some(grant(&ALL)),
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains(&format!("{name} is disabled")),
            "{refused}"
        );
        assert_eq!(host.seen().len(), before);
        reg.sync_with(svc).await.unwrap();
        let state = &reg.servers()[0];
        assert!(
            !state.enabled && !state.connected && state.problem.is_none(),
            "{state:?}"
        );
        assert!(reg.tools().is_empty());
        // Uninstalled: gone.
        svc.uninstall(name, ACTOR).await.unwrap();
        reg.sync_with(svc).await.unwrap();
        assert!(reg.servers().is_empty());
    }
}

/// sandbox.isolation.test.ts and the echo fixture: settings and secrets in
/// the environment, undeclared tools hidden, the sandbox rules at start.
#[tokio::test(flavor = "multi_thread")]
async fn the_start_check_enforces_the_sandbox_and_the_approved_content() {
    let pg = Pg::migrated();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let echo = sample("echo-plugin");

    // plugins.sandbox off: a local package runs unwrapped, and is said to.
    let reg = registry(None, None);
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        registry_host(&reg),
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
    reg.sync_with(&svc).await.unwrap();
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
    // It runs from the copy verified against the approved hash, not the live directory.
    let hash: String =
        sqlx::query_scalar("SELECT content_hash FROM plugin_packages WHERE name = 'echo-plugin'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        env["cwd"],
        ws.path()
            .join("plugin-snapshots/echo-plugin")
            .join(hash.trim_start_matches("sha256:"))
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
    reg.sync_with(&svc).await.unwrap();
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
        registry_host(&reg),
        &vault,
    );
    reg.sync_with(&required).await.unwrap();
    reg.sync_with(&required).await.unwrap();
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
    reg.sync_with(&svc).await.unwrap();
    assert!(reg.servers()[0].connected);
    let dir = ws.path().join("plugin-packages/echo-plugin");
    // Within the call check's TTL, changed live files still cannot change
    // what runs: the server runs from the copy verified at start.
    let original = std::fs::read(dir.join("server.py")).unwrap();
    std::fs::write(dir.join("server.py"), "raise SystemExit(3)\n").unwrap();
    let ran = reg
        .call(
            &svc,
            "plugin-echo-plugin",
            "echo",
            &json!({ "text": "hi" }),
            None,
        )
        .await
        .unwrap();
    assert_ne!(ran["isError"], json!(true), "{ran}");
    std::fs::write(dir.join("server.py"), original).unwrap();
    std::fs::write(dir.join("planted.mjs"), "// not approved").unwrap();
    // The service's change signal invalidates the call check before the owner
    // refreshes the tool list.
    registry_host(&reg).sync().await;
    assert!(reg.servers()[0].connected);
    let refused = reg
        .call(
            &svc,
            "plugin-echo-plugin",
            "echo",
            &json!({ "text": "hi" }),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        octipus_plugins::PluginError::Load(ref problem) if problem == CONTENT_MISMATCH_PROBLEM
    ));
    reg.sync_with(&svc).await.unwrap();
    reg.sync_with(&svc).await.unwrap();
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
    reg.sync_with(&svc).await.unwrap();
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
    reg.sync_with(&svc).await.unwrap();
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
    reg.sync_with(&svc).await.unwrap();
    assert_eq!(
        reg.servers()[0].problem.as_deref(),
        Some(SIGNATURE_FILE_CHANGED_PROBLEM)
    );
}

/// What a server wrote when it broke is for administrators, with its logins
/// masked: a caller only learns that it broke.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_words_of_a_server_do_not_reach_a_caller() {
    const SERVER: &str = r#"
import json, os, sys
broken = os.path.join(os.environ["OCTIPUS_PLUGIN_DATA_DIR"], "broken")
def die():
    sys.exit('Traceback: {"password": "hunter2pass"}')
if os.path.exists(broken):
    die()
for line in sys.stdin:
    msg = json.loads(line)
    answer = {"jsonrpc": "2.0", "id": msg.get("id"), "result": {}}
    if msg["method"] == "tools/list":
        answer["result"] = {"tools": [{"name": n} for n in ("crash", "refuse")]}
    if msg["method"] == "tools/call" and msg["params"]["name"] == "crash":
        open(broken, "w").close()
        die()
    if msg["method"] == "tools/call":
        answer["error"] = {"code": -32602, "message": "no such garden, password=hunter2pass" + " x" * 9000}
    if "id" in msg:
        print(json.dumps(answer), flush=True)
"#;
    let pg = Pg::migrated();
    let pool = migrated(&pg.url).await;
    let (ws, source) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let manifest = json!({
        "name": "breaker", "version": "1.0.0", "apiVersion": "1.0.0",
        "title": "Breaker", "description": "Breaks",
        "server": { "command": "python3", "args": ["server.py"] },
        "tools": {
            "crash": { "effect": "read", "description": "Break" },
            "refuse": { "effect": "read", "description": "Refuse" }
        },
    });
    std::fs::write(
        source.path().join("octipus-plugin.json"),
        manifest.to_string(),
    )
    .unwrap();
    std::fs::write(source.path().join("server.py"), SERVER).unwrap();
    let vault = MemVault::default();
    let reg = registry(None, None);
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        registry_host(&reg),
        &vault,
    );
    svc.install_from_directory(source.path(), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    let on = Change {
        enabled: Some(true),
        ..Change::default()
    };
    svc.configure("breaker", &on, ACTOR).await.unwrap();
    reg.sync_with(&svc).await.unwrap();
    assert!(reg.servers()[0].connected, "{:?}", reg.servers()[0]);

    let call = async |tool: &str| {
        reg.call(&svc, "plugin-breaker", tool, &json!({}), None)
            .await
            .unwrap_err()
            .to_string()
    };
    // Its answer to the call is no last word.
    let refused = call("refuse").await;
    assert!(refused.contains("no such garden"), "{refused}");
    assert!(!refused.contains("hunter2pass"), "{refused}");
    assert!(refused.len() < 1_100, "{refused}");
    // A crash in a call, then one at the start.
    assert_eq!(call("crash").await, octipus_plugins::BROKEN);
    reg.sync_with(&svc).await.unwrap();
    assert!(!reg.servers()[0].connected);
    assert_eq!(
        call("crash").await,
        format!("plugin-breaker is not running: {}", octipus_plugins::BROKEN)
    );
    let view = svc.package_view("breaker").await.unwrap();
    let problem = view["problem"].as_str().unwrap();
    assert!(problem.contains("Traceback"), "{problem}");
    assert!(!problem.contains("hunter2pass"), "{problem}");
}

/// in-process.isolation.test.ts on this host (D14): an in-process package
/// installs and lists, but never gets a server and never starts.
#[tokio::test(flavor = "multi_thread")]
async fn an_in_process_package_never_gets_a_server() {
    let pg = Pg::migrated();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let reg = registry(None, None);
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(true, Some("bwrap"))),
        registry_host(&reg),
        &vault,
    );
    let inproc = sample("inproc-plugin");
    svc.install_from_directory(&inproc, ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    // Even marked enabled by hand (a row Node wrote), nothing starts.
    sqlx::query("UPDATE plugin_packages SET enabled = true WHERE name = 'inproc'")
        .execute(&pool)
        .await
        .unwrap();
    reg.sync_with(&svc).await.unwrap();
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

/// contributions.isolation.test.ts: nothing binds before its contributions
/// are approved; then every kind binds in Node's order, the prompt section
/// is fenced for the roles it names, a command that cannot bind is retried
/// on the next sync, and disabling disposes in reverse order.
#[tokio::test(flavor = "multi_thread")]
async fn contributions_bind_only_as_approved_and_unbind_in_reverse() {
    let pg = Pg::migrated();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let binder = Arc::new(Binder::default());
    let reg = registry_with(None, None, binder.clone());
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        registry_host(&reg),
        &vault,
    );
    let contrib = sample("contrib-plugin");
    svc.install_from_directory(&contrib, ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    let refused = svc
        .configure(
            "contrib-plugin",
            &Change {
                enabled: Some(true),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, "conflict");
    let hash = refused.details["contributionsHash"].clone();
    svc.configure(
        "contrib-plugin",
        &Change {
            approve_contributions: Some(hash.clone()),
            enabled: Some(true),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    reg.sync_with(&svc).await.unwrap();
    assert!(reg.servers()[0].connected, "{:?}", reg.servers()[0].problem);
    let pkg = "contrib-plugin";
    assert_eq!(
        binder.take(),
        [
            format!("bind {pkg} context"),
            format!("bind {pkg} command:greet"),
            format!("bind {pkg} schedule:tick as {ACTOR}"),
            format!("bind {pkg} schedule:write-tick as {ACTOR}"),
            format!("bind {pkg} event:chat.response:hello"),
            format!("bind {pkg} event:document.failed:boom"),
        ]
    );
    let (bound, problems) = registry_host(&reg).contribution_binding(pkg).unwrap();
    assert_eq!(
        bound,
        [
            "prompt",
            "context",
            "command:greet",
            "schedule:tick",
            "schedule:write-tick",
            "event:chat.response:hello",
            "event:document.failed:boom"
        ]
    );
    assert!(problems.is_empty(), "{problems:?}");
    // The prompt section: for the roles it names, fenced, counted in the view.
    let sections = reg.prompt_sections("general");
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].0, "plugin-prompt:contrib-plugin");
    assert!(
        sections[0]
            .1
            .starts_with("\n\n<plugin-prompt plugin=\"contrib-plugin\">\nThird-party text"),
        "{}",
        sections[0].1
    );
    assert!(sections[0].1.ends_with("\n</plugin-prompt>"));
    assert!(reg.prompt_sections("coder").is_empty());
    let view = svc.package_view(pkg).await.unwrap();
    assert_eq!(view["contributions"]["prompt"]["bound"], true, "{view}");
    assert_eq!(view["contributions"]["commands"][0]["bound"], true);
    let text = std::fs::read_to_string(contrib.join("prompt.md")).unwrap();
    assert_eq!(
        view["contributions"]["prompt"]["chars"],
        json!(text.trim().encode_utf16().count())
    );

    // Unchanged: a sync binds nothing again.
    reg.sync_with(&svc).await.unwrap();
    assert!(binder.take().is_empty());

    // Disabled: everything disposed, last bound first; the section is gone.
    svc.configure(
        pkg,
        &Change {
            enabled: Some(false),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    reg.sync_with(&svc).await.unwrap();
    assert_eq!(
        binder.take(),
        [
            format!("dispose {pkg} event:document.failed:boom"),
            format!("dispose {pkg} event:chat.response:hello"),
            format!("dispose {pkg} schedule:write-tick as {ACTOR}"),
            format!("dispose {pkg} schedule:tick as {ACTOR}"),
            format!("dispose {pkg} command:greet"),
            format!("dispose {pkg} context"),
        ]
    );
    assert!(reg.prompt_sections("general").is_empty());
    assert_eq!(registry_host(&reg).contribution_binding(pkg), None);

    // A command name taken: the rest binds, the problem is listed; the next sync tries again.
    *binder.taken.lock().unwrap() = true;
    svc.configure(
        pkg,
        &Change {
            enabled: Some(true),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    reg.sync_with(&svc).await.unwrap();
    let (bound, problems) = registry_host(&reg).contribution_binding(pkg).unwrap();
    assert!(!bound.contains(&"command:greet".to_owned()), "{bound:?}");
    assert_eq!(problems, ["commands: /greet is taken by another command"]);
    *binder.taken.lock().unwrap() = false;
    binder.take();
    reg.sync_with(&svc).await.unwrap();
    let log = binder.take();
    assert_eq!(
        log.first().map(String::as_str),
        Some("dispose contrib-plugin event:document.failed:boom")
    );
    assert!(
        log.contains(&format!("bind {pkg} command:greet")),
        "{log:?}"
    );
    assert!(
        registry_host(&reg)
            .contribution_binding(pkg)
            .unwrap()
            .1
            .is_empty()
    );

    // Approved contributions that no longer match: nothing binds.
    sqlx::query("UPDATE plugin_packages SET approved_contributions_hash = 'sha256:0000' WHERE name = 'contrib-plugin'")
        .execute(&pool)
        .await
        .unwrap();
    reg.sync_with(&svc).await.unwrap();
    let (bound, problems) = registry_host(&reg).contribution_binding(pkg).unwrap();
    assert!(bound.is_empty());
    assert_eq!(
        problems,
        [format!(
            "Not bound: its contributions are not approved (contributions hash {}); review and approve them",
            hash.as_str().unwrap()
        )]
    );
    assert!(reg.prompt_sections("general").is_empty());
}

/// role-contributions.isolation.test.ts: roles bind from approved files only
/// while the installing admin is still an active admin.
#[tokio::test(flavor = "multi_thread")]
async fn roles_bind_only_while_the_installer_is_an_active_admin() {
    let pg = Pg::migrated();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let binder = Arc::new(Binder::default());
    *binder.not_admin.lock().unwrap() = true;
    let reg = registry_with(None, None, binder.clone());
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        registry_host(&reg),
        &vault,
    );
    let fixture = sample("role-plugin");
    let (row, _) = svc
        .install_from_directory(&fixture, ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    let pkg = row.name.clone();
    let hash = svc
        .configure(
            &pkg,
            &Change {
                enabled: Some(true),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap_err()
        .details["contributionsHash"]
        .clone();
    svc.configure(
        &pkg,
        &Change {
            approve_contributions: Some(hash),
            enabled: Some(true),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    reg.sync_with(&svc).await.unwrap();
    let (bound, problems) = registry_host(&reg).contribution_binding(&pkg).unwrap();
    assert!(!bound.iter().any(|k| k.starts_with("role:")), "{bound:?}");
    assert_eq!(
        problems,
        [
            "roles: not added, the admin who installed the package is no longer an active admin; reinstall or upgrade it as an admin"
        ]
    );
    // An active admin again: the next sync binds the roles.
    *binder.not_admin.lock().unwrap() = false;
    reg.sync_with(&svc).await.unwrap();
    let (bound, problems) = registry_host(&reg).contribution_binding(&pkg).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(bound.iter().any(|k| k.starts_with("role:")), "{bound:?}");
    // Files changed since approval: no roles.
    std::fs::write(
        ws.path()
            .join("plugin-packages")
            .join(&pkg)
            .join("planted.txt"),
        "x",
    )
    .unwrap();
    // The binding key is unchanged, so rebind it: disabled, then enabled (by hand: enabling now checks the content).
    svc.configure(
        &pkg,
        &Change {
            enabled: Some(false),
            ..Change::default()
        },
        ACTOR,
    )
    .await
    .unwrap();
    reg.sync_with(&svc).await.unwrap();
    sqlx::query("UPDATE plugin_packages SET enabled = true WHERE name = $1")
        .bind(&pkg)
        .execute(&pool)
        .await
        .unwrap();
    reg.sync_with(&svc).await.unwrap();
    let (bound, problems) = registry_host(&reg).contribution_binding(&pkg).unwrap();
    assert!(!bound.iter().any(|k| k.starts_with("role:")), "{bound:?}");
    assert!(
        problems.contains(
            &"roles: not added, the package files changed since their content was approved"
                .to_owned()
        ),
        "{problems:?}"
    );
}

/// The marketplace's trust reaches the start check through
/// [`RegistryHost::trust`]: a package signed by a key the marketplace
/// endorses starts, the same package without that provider does not, and a
/// revocation stops calls before the next sync.
#[tokio::test(flavor = "multi_thread")]
async fn marketplace_trust_comes_from_the_registry_hosts_trust_provider() {
    use octipus_plugins::service::Revocation;
    use octipus_plugins::signing;
    use octipus_plugins::trust::TrustedPublisher;

    struct Market {
        key: TrustedPublisher,
        revoked: Arc<Mutex<Option<Revocation>>>,
    }
    impl HostState for Market {
        async fn marketplace_publishers(
            &self,
        ) -> Result<Vec<TrustedPublisher>, PluginPackageError> {
            Ok(vec![self.key.clone()])
        }
        async fn package_revocation(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<Revocation>, PluginPackageError> {
            let revoked = self.revoked.lock().unwrap().clone();
            Ok(revoked)
        }
    }

    let pg = Pg::migrated();
    let pool = migrated(&pg.url).await;
    let ws = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    let vault = MemVault::default();
    let dir = wasm_reader_dir(src.path());
    let (private_pem, public_pem, _) = signing::generate_signing_key(None).unwrap();
    let key = signing::read_private_key(&private_pem, None).unwrap();
    signing::sign_package(&dir, &key).unwrap();

    let revoked = Arc::new(Mutex::new(None));
    let reg = registry(None, None);
    let svc = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        RegistryHost {
            servers: reg.clone(),
            trust: Market {
                key: TrustedPublisher {
                    name: "Octipus Marketplace".into(),
                    public_key: public_pem,
                    not_after: None,
                    revoked: false,
                },
                revoked: revoked.clone(),
            },
        },
        &vault,
    );
    svc.install_from_directory(
        &dir,
        ACTOR,
        &InstallOptions {
            origin: Some(json!({ "source": "marketplace" })),
            ..InstallOptions::default()
        },
    )
    .await
    .unwrap();
    svc.configure("reader", &enable_with_scopes(&ALL), ACTOR)
        .await
        .unwrap();
    reg.sync_with(&svc).await.unwrap();
    assert!(reg.servers()[0].connected, "{:?}", reg.servers()[0].problem);

    // Without the trust provider no marketplace key is known: it does not start.
    let bare = PluginPackages::new(
        pool.clone(),
        config(ws.path(), sandbox(false, None)),
        registry_host(&reg),
        &vault,
    );
    reg.sync_with(&bare).await.unwrap();
    let problem = reg.servers()[0].problem.clone().unwrap_or_default();
    assert!(problem.contains("keys.json endorses"), "{problem}");
    reg.sync_with(&svc).await.unwrap();
    assert!(reg.servers()[0].connected, "{:?}", reg.servers()[0].problem);

    // Revoked by the marketplace: the change signal makes the next call check again.
    *revoked.lock().unwrap() = Some(Revocation {
        reason: "compromised".into(),
        since: "2026-12-16T00:00:00.000Z".into(),
    });
    registry_host(&reg).sync().await;
    let refused = reg
        .call(
            &svc,
            "plugin-reader",
            "read_url",
            &json!({ "url": "https://x.example.com" }),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("is revoked by the marketplace (compromised)"),
        "{refused}"
    );
    reg.sync_with(&svc).await.unwrap();
    assert!(!reg.servers()[0].connected);
    pool.close().await;
    drop(pg);
}

// ---------------------------------------------------------------------------
// remote.isolation.test.ts: install from an https tarball, keys on installed
// packages, upgrades, a disabled package whose files changed. The fetch is
// served from a map, as Node's suite mocks `fetchGuarded`.
// ---------------------------------------------------------------------------

mod remote_suite {
    use super::*;
    use octipus_plugins::remote::{
        Fetch, FetchFail, FetchFuture, Fetched, UrlInstall, install_from_url,
    };
    use octipus_plugins::signing;
    use octipus_plugins::trust::TrustedPublisher;

    const NAME: &str = "echo-plugin";
    const SERVER: &str = "plugin-echo-plugin";

    #[derive(Default)]
    struct Served {
        files: Mutex<HashMap<String, Vec<u8>>>,
        fetched: Mutex<Vec<String>>,
    }

    impl Fetch for Served {
        fn get<'a>(&'a self, url: &'a str, max: u64) -> FetchFuture<'a> {
            Box::pin(async move {
                self.fetched.lock().unwrap().push(url.to_owned());
                let body = self.files.lock().unwrap().get(url).cloned();
                match body {
                    Some(b) if b.len() as u64 > max => Err(FetchFail::TooLarge),
                    Some(body) => Ok(Fetched {
                        status: 200,
                        location: None,
                        body,
                    }),
                    None => Ok(Fetched {
                        status: 404,
                        location: None,
                        body: Vec::new(),
                    }),
                }
            })
        }
    }

    struct Key {
        signing: signing::SigningKey,
        public: String,
        id: String,
    }

    fn key() -> Key {
        let (private_pem, public, id) = signing::generate_signing_key(None).unwrap();
        Key {
            signing: signing::read_private_key(&private_pem, None).unwrap(),
            public,
            id,
        }
    }

    fn publisher(name: &str, k: &Key) -> TrustedPublisher {
        TrustedPublisher {
            name: name.into(),
            public_key: k.public.clone(),
            not_after: None,
            revoked: false,
        }
    }

    fn echo_dir() -> PathBuf {
        sample("echo-plugin")
    }

    /// A copy of the fixture at `version`, signed with `key` when given.
    fn fixture(version: Option<&str>, key: Option<&Key>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for e in std::fs::read_dir(echo_dir()).unwrap() {
            let e = e.unwrap();
            std::fs::copy(e.path(), dir.path().join(e.file_name())).unwrap();
        }
        if let Some(v) = version {
            let path = dir.path().join("octipus-plugin.json");
            let mut m: Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            m["version"] = json!(v);
            std::fs::write(&path, m.to_string()).unwrap();
        }
        if let Some(k) = key {
            signing::sign_package(dir.path(), &k.signing).unwrap();
        }
        dir
    }

    /// Serve the fixture's tarball at `url`; its sha256.
    fn serve(served: &Served, url: &str, version: Option<&str>, key: Option<&Key>) -> String {
        let dir = fixture(version, key);
        let entries = octipus_plugins::pack::entries(dir.path()).unwrap();
        let packed =
            octipus_plugins::pack::pack(&entries, NAME, version.unwrap_or("1.0.0")).unwrap();
        served
            .files
            .lock()
            .unwrap()
            .insert(url.into(), packed.tarball);
        format!("sha256:{}", packed.sha256)
    }

    /// A ustar `.tar.gz` of (path, type, data, link) entries, for archives `pack` would never write.
    fn raw_tar_gz(entries: &[(&str, u8, &[u8], &str)]) -> Vec<u8> {
        use std::io::Write;
        let mut tar = Vec::new();
        for (path, kind, data, link) in entries {
            let mut h = [0u8; 512];
            h[..path.len()].copy_from_slice(path.as_bytes());
            h[100..107].copy_from_slice(b"0000644");
            h[108..115].copy_from_slice(b"0000000");
            h[116..123].copy_from_slice(b"0000000");
            h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
            h[136..147].copy_from_slice(b"00000000000");
            h[156] = *kind;
            h[157..157 + link.len()].copy_from_slice(link.as_bytes());
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            h[148..156].copy_from_slice(b"        ");
            let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
            h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            tar.extend_from_slice(&h);
            tar.extend_from_slice(data);
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.resize(tar.len() + 1024, 0);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar).unwrap();
        gz.finish().unwrap()
    }

    fn policy(
        ws: &Path,
        require: bool,
        trusted: Vec<TrustedPublisher>,
        revoked: Vec<String>,
    ) -> PluginConfig {
        PluginConfig {
            require_signature: require,
            trusted_publishers: trusted,
            revoked_keys: revoked,
            ..config(ws, sandbox(false, None))
        }
    }

    type Svc<'a> = PluginPackages<RegistryHost<NoHost>, &'a MemVault>;

    fn service<'a>(
        pool: &PgPool,
        cfg: PluginConfig,
        reg: &Arc<PluginServers>,
        vault: &'a MemVault,
    ) -> Svc<'a> {
        PluginPackages::new(pool.clone(), cfg, registry_host(reg), vault)
    }

    async fn configured(svc: &Svc<'_>) {
        svc.configure(
            NAME,
            &Change {
                settings: Some(json!({ "region": "eu" })),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap();
        svc.set_secret(NAME, "ECHO_TOKEN", Some("tok"), ACTOR)
            .await
            .unwrap();
    }

    async fn set_enabled(svc: &Svc<'_>, on: bool) -> Result<PackageRowAlias, PluginPackageError> {
        svc.configure(
            NAME,
            &Change {
                enabled: Some(on),
                ..Change::default()
            },
            ACTOR,
        )
        .await
    }

    type PackageRowAlias = octipus_plugins::service::PackageRow;

    async fn view_after_sync(reg: &Arc<PluginServers>, svc: &Svc<'_>) -> Value {
        reg.sync_with(svc).await.unwrap();
        svc.package_view(NAME).await.unwrap()
    }

    async fn all_audit(pool: &PgPool, op: &str) -> Vec<Value> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT details::text FROM audit_log WHERE resource_type = 'plugin_package' AND resource_id = $1 AND details->>'op' = $2 ORDER BY created_at")
            .bind(NAME)
            .bind(op)
            .fetch_all(pool)
            .await
            .unwrap();
        rows.iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect()
    }

    /// Nothing of a refused install is left: no row, no files, no unpacked download.
    async fn nothing_left(svc: &Svc<'_>) {
        assert!(svc.installed().await.unwrap().is_empty());
        assert!(!svc.package_dir(NAME).exists());
        let downloads = svc.downloads_root();
        let left: Vec<_> = std::fs::read_dir(&downloads)
            .map(|d| d.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "{left:?}");
    }

    async fn refused(
        svc: &Svc<'_>,
        served: &Served,
        url: &str,
        opts: &UrlInstall,
    ) -> PluginPackageError {
        install_from_url(svc, served, url, ACTOR, opts)
            .await
            .unwrap_err()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remote_install_needs_a_trusted_signature_a_matching_hash_and_a_safe_archive() {
        let pg = Pg::migrated();
        let pool = migrated(&pg.url).await;
        let ws = tempfile::tempdir().unwrap();
        let vault = MemVault::default();
        let reg = registry(None, None);
        let (acme, stranger) = (key(), key());
        let served = Served::default();
        let svc = service(
            &pool,
            policy(ws.path(), false, vec![publisher("Acme", &acme)], vec![]),
            &reg,
            &vault,
        );

        // Signed by a trusted publisher: installed, disabled, its source audited, nothing left unpacked.
        let url = "https://plugins.example.com/echo-1.0.0.tar.gz";
        let sha256 = serve(&served, url, None, Some(&acme));
        let (row, warnings) = install_from_url(
            &svc,
            &served,
            url,
            ACTOR,
            &UrlInstall {
                sha256: Some(sha256),
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            (
                row.name.as_str(),
                row.enabled,
                row.signed_by.as_deref(),
                warnings.len()
            ),
            (NAME, false, Some("Acme"), 0)
        );
        assert_eq!(*served.fetched.lock().unwrap(), [url]);
        let view = svc.package_view(NAME).await.unwrap();
        assert_eq!(view["signature"]["status"], "valid");
        assert_eq!(view["signature"]["publisher"], "Acme");
        assert_eq!(view["signature"]["keyId"], acme.id.as_str());
        let installed = all_audit(&pool, "installed").await;
        let last = installed.last().unwrap();
        assert_eq!(
            (
                last["source"].as_str(),
                last["signedBy"].as_str(),
                last["keyId"].as_str()
            ),
            (Some(url), Some("Acme"), Some(acme.id.as_str()))
        );
        assert_eq!(std::fs::read_dir(svc.downloads_root()).unwrap().count(), 0);
        // An upgrade from a URL replaces it the same way.
        let next = "https://plugins.example.com/echo-1.1.0.tar.gz";
        serve(&served, next, Some("1.1.0"), Some(&acme));
        let (row, _) = install_from_url(
            &svc,
            &served,
            next,
            ACTOR,
            &UrlInstall {
                upgrade: true,
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(row.version, "1.1.0");
        svc.uninstall(NAME, ACTOR).await.unwrap();

        // Unsigned, or signed by an unknown key: refused even with requireSignature off.
        serve(
            &served,
            "https://plugins.example.com/unsigned.tgz",
            None,
            None,
        );
        let e = refused(
            &svc,
            &served,
            "https://plugins.example.com/unsigned.tgz",
            &UrlInstall::default(),
        )
        .await;
        assert_eq!(e.code, "invalid");
        assert!(
            e.message.contains("not signed") && e.message.contains("from a URL"),
            "{}",
            e.message
        );
        nothing_left(&svc).await;
        serve(
            &served,
            "https://plugins.example.com/stranger.tgz",
            None,
            Some(&stranger),
        );
        let e = refused(
            &svc,
            &served,
            "https://plugins.example.com/stranger.tgz",
            &UrlInstall::default(),
        )
        .await;
        assert_eq!(e.code, "invalid");
        assert!(e.message.contains(&stranger.id), "{}", e.message);
        nothing_left(&svc).await;

        // A revoked or expired key is refused.
        let url = "https://plugins.example.com/echo.tgz";
        serve(&served, url, None, Some(&acme));
        let revoked = TrustedPublisher {
            revoked: true,
            ..publisher("Acme", &acme)
        };
        let expired = TrustedPublisher {
            not_after: Some("2020-01-01".into()),
            ..publisher("Acme", &acme)
        };
        for (cfg, word) in [
            (
                policy(ws.path(), false, vec![revoked], vec![]),
                "revoked key",
            ),
            (
                policy(
                    ws.path(),
                    false,
                    vec![publisher("Acme", &acme)],
                    vec![acme.id.clone()],
                ),
                "revoked key",
            ),
            (
                policy(ws.path(), false, vec![expired], vec![]),
                "expired key",
            ),
        ] {
            let e = refused(
                &service(&pool, cfg, &reg, &vault),
                &served,
                url,
                &UrlInstall::default(),
            )
            .await;
            assert!(e.message.contains(word), "{word}: {}", e.message);
        }
        nothing_left(&svc).await;

        // A sha256 mismatch is refused before anything is unpacked; a failed download, plain http too.
        let e = refused(
            &svc,
            &served,
            url,
            &UrlInstall {
                sha256: Some(format!("sha256:{}", "0".repeat(64))),
                ..UrlInstall::default()
            },
        )
        .await;
        assert_eq!(e.code, "invalid");
        assert!(
            e.message.contains(", not to the expected sha256:000")
                && e.message.contains("hashes to sha256:"),
            "{}",
            e.message
        );
        let e = refused(
            &svc,
            &served,
            url,
            &UrlInstall {
                sha256: Some("abc".into()),
                ..UrlInstall::default()
            },
        )
        .await;
        assert!(
            e.message.starts_with("sha256 must be 64 hex digits"),
            "{}",
            e.message
        );
        let e = refused(
            &svc,
            &served,
            "https://plugins.example.com/missing.tgz",
            &UrlInstall::default(),
        )
        .await;
        assert!(e.message.contains("HTTP 404"), "{}", e.message);
        let e = refused(
            &svc,
            &served,
            "http://plugins.example.com/echo.tgz",
            &UrlInstall::default(),
        )
        .await;
        assert!(e.message.contains("Only https"), "{}", e.message);
        nothing_left(&svc).await;

        // An archive with a link or a path out of the package is refused, and nothing escapes.
        let files: Vec<(String, Vec<u8>)> = std::fs::read_dir(echo_dir())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        let with = |extra: (&'static str, u8, &'static [u8], &'static str)| {
            let mut all: Vec<(&str, u8, &[u8], &str)> = files
                .iter()
                .map(|(n, d)| (n.as_str(), b'0', d.as_slice(), ""))
                .collect();
            all.push(extra);
            raw_tar_gz(&all)
        };
        served.files.lock().unwrap().extend([
            (
                "https://plugins.example.com/escape.tgz".to_owned(),
                with(("../../escaped.txt", b'0', b"x", "")),
            ),
            (
                "https://plugins.example.com/link.tgz".to_owned(),
                with(("passwd", b'2', b"", "/etc/passwd")),
            ),
            (
                "https://plugins.example.com/junk.tgz".to_owned(),
                b"not a tarball".to_vec(),
            ),
        ]);
        for (url, word) in [
            ("escape", "leaves the package"),
            ("link", "symbolic link"),
            ("junk", "gzip"),
        ] {
            let e = refused(
                &svc,
                &served,
                &format!("https://plugins.example.com/{url}.tgz"),
                &UrlInstall::default(),
            )
            .await;
            assert_eq!(e.code, "invalid");
            assert!(e.message.contains(word), "{url}: {}", e.message);
        }
        assert!(!ws.path().join("escaped.txt").exists());
        assert!(!ws.path().join("plugin-downloads/escaped.txt").exists());
        nothing_left(&svc).await;
        pool.close().await;
        drop(pg);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn revoked_and_expired_keys_on_installed_packages() {
        let pg = Pg::migrated();
        let pool = migrated(&pg.url).await;
        let ws = tempfile::tempdir().unwrap();
        let vault = MemVault::default();
        let reg = registry(None, None);
        let acme = key();
        let served = Served::default();
        let trusted = || vec![publisher("Acme", &acme)];
        let expired = || {
            vec![TrustedPublisher {
                not_after: Some("2020-01-01T00:00:00Z".into()),
                ..publisher("Acme", &acme)
            }]
        };

        // From a directory: by a revoked key refused; by an expired key installed as unsigned with a warning.
        let dir = fixture(None, Some(&acme));
        let revoked = service(
            &pool,
            policy(
                ws.path(),
                false,
                vec![TrustedPublisher {
                    revoked: true,
                    ..publisher("Acme", &acme)
                }],
                vec![],
            ),
            &reg,
            &vault,
        );
        let e = revoked
            .install_from_directory(dir.path(), ACTOR, &InstallOptions::default())
            .await
            .unwrap_err();
        assert_eq!(e.code, "invalid");
        assert!(e.message.contains("revoked key"), "{}", e.message);
        let svc = service(
            &pool,
            policy(ws.path(), false, expired(), vec![]),
            &reg,
            &vault,
        );
        let (row, warnings) = svc
            .install_from_directory(dir.path(), ACTOR, &InstallOptions::default())
            .await
            .unwrap();
        assert_eq!(row.signed_by, None);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("expired key") && warnings[0].contains("installed as unsigned"),
            "{warnings:?}"
        );
        svc.uninstall(NAME, ACTOR).await.unwrap();

        // Installed from a URL and running.
        let svc = service(
            &pool,
            policy(ws.path(), false, trusted(), vec![]),
            &reg,
            &vault,
        );
        serve(
            &served,
            "https://plugins.example.com/echo.tgz",
            None,
            Some(&acme),
        );
        install_from_url(
            &svc,
            &served,
            "https://plugins.example.com/echo.tgz",
            ACTOR,
            &UrlInstall::default(),
        )
        .await
        .unwrap();
        configured(&svc).await;
        set_enabled(&svc, true).await.unwrap();
        assert_eq!(view_after_sync(&reg, &svc).await["connected"], true);
        let before = all_audit(&pool, "signature_revoked").await.len();

        // requireSignature off: a revoked key still stops it, audited once per package and key.
        let rev = service(
            &pool,
            policy(ws.path(), false, trusted(), vec![acme.id.clone()]),
            &reg,
            &vault,
        );
        let view = rev.package_view(NAME).await.unwrap();
        assert_eq!(
            (
                view["signedBy"].clone(),
                view["signature"]["status"].clone(),
                view["signature"]["publisher"].clone()
            ),
            (Value::Null, json!("revoked"), json!("Acme"))
        );
        let view = view_after_sync(&reg, &rev).await;
        assert_eq!(view["connected"], false);
        let problem = view["problem"].as_str().unwrap();
        assert!(
            problem.contains("revoked key") && problem.contains("does not start"),
            "{problem}"
        );
        reg.sync_with(&rev).await.unwrap();
        assert!(
            reg.call(&rev, SERVER, "echo", &json!({ "text": "x" }), None)
                .await
                .is_err()
        );
        let revoked_rows = all_audit(&pool, "signature_revoked").await;
        assert_eq!(revoked_rows.len(), before + 1);
        assert_eq!(revoked_rows.last().unwrap()["keyId"], acme.id.as_str());
        assert_eq!(revoked_rows.last().unwrap()["publisher"], "Acme");

        // Enabling and approving are refused the same way.
        set_enabled(&rev, false).await.unwrap();
        let e = set_enabled(&rev, true).await.unwrap_err();
        assert_eq!(e.code, "incomplete");
        assert!(e.message.contains("revoked key"), "{}", e.message);
        let hash = view["contentHash"].clone();
        let e = rev
            .configure(
                NAME,
                &Change {
                    approve_content: Some(hash),
                    ..Change::default()
                },
                ACTOR,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, "incomplete");
        assert!(e.message.contains("revoked key"), "{}", e.message);

        // Expired is advice without requireSignature: it runs, and the view says so.
        let exp = service(
            &pool,
            policy(ws.path(), false, expired(), vec![]),
            &reg,
            &vault,
        );
        set_enabled(&exp, true).await.unwrap();
        let view = view_after_sync(&reg, &exp).await;
        assert_eq!(
            (
                view["connected"].clone(),
                view["signature"]["status"].clone()
            ),
            (json!(true), json!("expired"))
        );
        // With requireSignature it stops.
        let strict = service(
            &pool,
            policy(ws.path(), true, expired(), vec![]),
            &reg,
            &vault,
        );
        let view = view_after_sync(&reg, &strict).await;
        assert_eq!(view["connected"], false);
        let problem = view["problem"].as_str().unwrap();
        assert!(
            problem.contains("expired key") && problem.contains("requireSignature"),
            "{problem}"
        );
        pool.close().await;
        drop(pg);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn upgrades_are_bound_to_listing_signer_and_version() {
        let pg = Pg::migrated();
        let pool = migrated(&pg.url).await;
        let ws = tempfile::tempdir().unwrap();
        let vault = MemVault::default();
        let reg = registry(None, None);
        let (acme, stranger) = (key(), key());
        let served = Served::default();
        let svc = service(
            &pool,
            policy(
                ws.path(),
                false,
                vec![publisher("Acme", &acme), publisher("Stranger", &stranger)],
                vec![],
            ),
            &reg,
            &vault,
        );

        // A registry entry is bound to the name and version it lists.
        let url = "https://plugins.example.com/echo.tgz";
        serve(&served, url, None, Some(&acme));
        let e = refused(
            &svc,
            &served,
            url,
            &UrlInstall {
                name: Some("finapi".into()),
                version: Some("1.0.0".into()),
                ..UrlInstall::default()
            },
        )
        .await;
        assert_eq!(e.code, "invalid");
        assert!(
            e.message
                .contains("\"echo-plugin\", not the expected \"finapi\""),
            "{}",
            e.message
        );
        let e = refused(
            &svc,
            &served,
            url,
            &UrlInstall {
                name: Some(NAME.into()),
                version: Some("9.9.9".into()),
                ..UrlInstall::default()
            },
        )
        .await;
        assert!(
            e.message.contains("version 1.0.0, not the expected 9.9.9"),
            "{}",
            e.message
        );
        nothing_left(&svc).await;
        install_from_url(
            &svc,
            &served,
            url,
            ACTOR,
            &UrlInstall {
                name: Some(NAME.into()),
                version: Some("1.0.0".into()),
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        configured(&svc).await;
        set_enabled(&svc, true).await.unwrap();
        assert_eq!(view_after_sync(&reg, &svc).await["connected"], true);

        // A refused upgrade (unsigned, junk) leaves the enabled package enabled and running.
        serve(
            &served,
            "https://plugins.example.com/unsigned.tgz",
            Some("1.5.0"),
            None,
        );
        served.files.lock().unwrap().insert(
            "https://plugins.example.com/junk.tgz".into(),
            b"not a tarball".to_vec(),
        );
        for u in [
            "https://plugins.example.com/unsigned.tgz",
            "https://plugins.example.com/junk.tgz",
        ] {
            let e = refused(
                &svc,
                &served,
                u,
                &UrlInstall {
                    upgrade: true,
                    ..UrlInstall::default()
                },
            )
            .await;
            assert_eq!(e.code, "invalid", "{u}");
            let view = view_after_sync(&reg, &svc).await;
            assert_eq!(
                (
                    view["version"].clone(),
                    view["enabled"].clone(),
                    view["connected"].clone(),
                    view["problem"].clone()
                ),
                (json!("1.0.0"), json!(true), json!(true), Value::Null),
                "{u}"
            );
        }

        // By another key: needs allowSignerChange; refused before anything was touched.
        serve(
            &served,
            "https://plugins.example.com/echo-1.1.0.tgz",
            Some("1.1.0"),
            Some(&stranger),
        );
        let e = refused(
            &svc,
            &served,
            "https://plugins.example.com/echo-1.1.0.tgz",
            &UrlInstall {
                upgrade: true,
                ..UrlInstall::default()
            },
        )
        .await;
        assert_eq!(e.code, "conflict");
        assert!(
            e.message
                .contains("signed by Acme, this upgrade by Stranger")
                && e.message.contains("allowSignerChange"),
            "{}",
            e.message
        );
        let view = view_after_sync(&reg, &svc).await;
        assert_eq!(
            (
                view["version"].clone(),
                view["enabled"].clone(),
                view["connected"].clone()
            ),
            (json!("1.0.0"), json!(true), json!(true))
        );
        // Unsigned from a directory after a signed version: a signer change too.
        let dir = fixture(Some("1.2.0"), None);
        let e = svc
            .install_from_directory(
                dir.path(),
                ACTOR,
                &InstallOptions {
                    upgrade: true,
                    ..InstallOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, "conflict");
        assert!(
            e.message.contains("not signed by a trusted publisher"),
            "{}",
            e.message
        );
        let (row, _) = install_from_url(
            &svc,
            &served,
            "https://plugins.example.com/echo-1.1.0.tgz",
            ACTOR,
            &UrlInstall {
                upgrade: true,
                allow_signer_change: true,
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            (row.version.as_str(), row.signed_by.as_deref()),
            ("1.1.0", Some("Stranger"))
        );
        let upgraded = all_audit(&pool, "upgraded").await;
        assert_eq!(
            upgraded.last().unwrap()["signerChange"],
            json!({ "from": "Acme", "to": "Stranger", "fromKeyId": acme.id, "toKeyId": stranger.id })
        );
        assert_eq!(svc.package_view(NAME).await.unwrap()["enabled"], false);
        // Same key again: no override needed.
        serve(
            &served,
            "https://plugins.example.com/echo-1.1.1.tgz",
            Some("1.1.1"),
            Some(&stranger),
        );
        let (row, _) = install_from_url(
            &svc,
            &served,
            "https://plugins.example.com/echo-1.1.1.tgz",
            ACTOR,
            &UrlInstall {
                upgrade: true,
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(row.version, "1.1.1");

        // A lower version needs allowDowngrade (audited).
        serve(
            &served,
            "https://plugins.example.com/echo-2.0.0.tgz",
            Some("2.0.0"),
            Some(&stranger),
        );
        install_from_url(
            &svc,
            &served,
            "https://plugins.example.com/echo-2.0.0.tgz",
            ACTOR,
            &UrlInstall {
                upgrade: true,
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        serve(
            &served,
            "https://plugins.example.com/echo-rc.tgz",
            Some("2.0.0-rc.1"),
            Some(&stranger),
        );
        let e = refused(
            &svc,
            &served,
            "https://plugins.example.com/echo-rc.tgz",
            &UrlInstall {
                upgrade: true,
                ..UrlInstall::default()
            },
        )
        .await;
        assert_eq!(e.code, "conflict");
        assert!(
            e.message.contains("older than the installed 2.0.0")
                && e.message.contains("allowDowngrade"),
            "{}",
            e.message
        );
        let (row, _) = install_from_url(
            &svc,
            &served,
            "https://plugins.example.com/echo-rc.tgz",
            ACTOR,
            &UrlInstall {
                upgrade: true,
                allow_downgrade: true,
                ..UrlInstall::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(row.version, "2.0.0-rc.1");
        let last = all_audit(&pool, "upgraded").await.pop().unwrap();
        assert_eq!(
            (last["downgrade"].clone(), last["from"].clone()),
            (json!(true), json!("2.0.0"))
        );
        pool.close().await;
        drop(pg);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_disabled_package_whose_files_changed_shows_and_takes_the_actual_hash() {
        let pg = Pg::migrated();
        let pool = migrated(&pg.url).await;
        let ws = tempfile::tempdir().unwrap();
        let vault = MemVault::default();
        let reg = registry(None, None);
        let acme = key();
        let served = Served::default();
        let svc = service(
            &pool,
            policy(ws.path(), false, vec![publisher("Acme", &acme)], vec![]),
            &reg,
            &vault,
        );
        serve(
            &served,
            "https://plugins.example.com/echo.tgz",
            None,
            Some(&acme),
        );
        install_from_url(
            &svc,
            &served,
            "https://plugins.example.com/echo.tgz",
            ACTOR,
            &UrlInstall::default(),
        )
        .await
        .unwrap();
        configured(&svc).await;
        let before = svc.package_view(NAME).await.unwrap();
        assert_eq!(
            (before["problem"].clone(), before["actualHash"].clone()),
            (Value::Null, Value::Null)
        );

        let script = svc.package_dir(NAME).join("server.py");
        let mut text = std::fs::read_to_string(&script).unwrap();
        text.push_str("\n# edited while disabled\n");
        std::fs::write(&script, text).unwrap();
        let view = svc.package_view(NAME).await.unwrap();
        assert!(
            view["problem"].as_str().unwrap().contains("hash mismatch"),
            "{view}"
        );
        let actual = view["actualHash"].as_str().unwrap().to_owned();
        assert!(
            octipus_plugins::integrity::is_content_hash(&actual),
            "{actual}"
        );
        assert_ne!(view["actualHash"], view["contentHash"]);
        let e = set_enabled(&svc, true).await.unwrap_err();
        assert_eq!(e.code, "incomplete");
        assert_eq!(e.details["actualHash"], actual.as_str());

        svc.configure(
            NAME,
            &Change {
                approve_content: Some(json!(actual)),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap();
        set_enabled(&svc, true).await.unwrap();
        let after = view_after_sync(&reg, &svc).await;
        assert_eq!(
            (
                after["contentHash"].clone(),
                after["connected"].clone(),
                after["actualHash"].clone()
            ),
            (json!(actual), json!(true), Value::Null)
        );
        pool.close().await;
        drop(pg);
    }
}

// ---------------------------------------------------------------------------
// in-process.isolation.test.ts for runtime `in-process` as a wasm component
// exporting the hooks world (`wit/in-process.wit`, fixture `fixtures/hooks`):
// approval for the content hash, load and unload with the row, the start
// check, signatures, one code file, and the component's own sandbox.
// ---------------------------------------------------------------------------

mod in_process_suite {
    use super::*;
    use octipus_plugins::PluginError;
    use octipus_plugins::in_process::{Before, HookRuntime};
    use octipus_plugins::service::IN_PROCESS_UNAPPROVED_PROBLEM;
    use octipus_plugins::signing;
    use octipus_plugins::trust::TrustedPublisher;
    use std::time::Duration;

    const NAME: &str = "auditlog";
    const SERVER: &str = "plugin-auditlog";

    /// The hooks fixture as a package directory: its manifest and the built component, at `version`.
    fn hooks_dir(into: &Path, version: &str) -> PathBuf {
        let (src, wasm) = wasm_common::built("crates/octipus-plugins/fixtures/hooks", "hooks");
        let dir = into.join(format!("auditlog-{version}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut m: Value = serde_json::from_str(
            &std::fs::read_to_string(src.join("octipus-plugin.json")).unwrap(),
        )
        .unwrap();
        m["version"] = json!(version);
        std::fs::write(dir.join("octipus-plugin.json"), m.to_string()).unwrap();
        std::fs::copy(wasm, dir.join("hooks.wasm")).unwrap();
        dir
    }

    type Svc<'a> = PluginPackages<RegistryHost<NoHost>, &'a MemVault>;

    fn service<'a>(
        pool: &PgPool,
        cfg: PluginConfig,
        reg: &Arc<PluginServers>,
        vault: &'a MemVault,
    ) -> Svc<'a> {
        PluginPackages::new(pool.clone(), cfg, registry_host(reg), vault)
    }

    async fn content_hash(svc: &Svc<'_>) -> String {
        svc.package_view(NAME).await.unwrap()["contentHash"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn approve(
        svc: &Svc<'_>,
        hash: &str,
    ) -> Result<octipus_plugins::service::PackageRow, PluginPackageError> {
        svc.configure(
            NAME,
            &Change {
                approve_in_process: Some(json!(hash)),
                ..Change::default()
            },
            ACTOR,
        )
        .await
    }

    async fn set_enabled(
        svc: &Svc<'_>,
        on: bool,
    ) -> Result<octipus_plugins::service::PackageRow, PluginPackageError> {
        svc.configure(
            NAME,
            &Change {
                enabled: Some(on),
                ..Change::default()
            },
            ACTOR,
        )
        .await
    }

    /// Whether its tool is registered and its hook fires.
    async fn loaded(reg: &Arc<PluginServers>, svc: &Svc<'_>) -> (bool, bool) {
        let tool = reg
            .tools()
            .iter()
            .any(|t| t.server_id == SERVER && t.name == "audit_count");
        let hooked = matches!(
            reg.tool_before(svc, "files__delete_everything", json!({}))
                .await
                .unwrap(),
            Before::Deny(_)
        );
        (tool, hooked)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn approved_and_enabled_it_hooks_tools_and_unloads_with_its_row() {
        let pg = Pg::migrated();
        let pool = migrated(&pg.url).await;
        let ws = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let vault = MemVault::default();
        let reg = registry(None, None);
        let svc = service(&pool, config(ws.path(), sandbox(true, None)), &reg, &vault);

        // Install leaves it disabled and unapproved; enabling is refused until approved.
        let (row, _) = svc
            .install_from_directory(
                &hooks_dir(src.path(), "1.0.0"),
                ACTOR,
                &InstallOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            (row.enabled, row.in_process_approved_hash.clone()),
            (false, None)
        );
        let hash = row.content_hash.clone().unwrap();
        let view = svc.package_view(NAME).await.unwrap();
        assert_eq!(view["runtime"], "in-process");
        assert_eq!(
            view["inProcess"],
            json!({ "approved": false, "approvedHash": null, "approvedBy": null, "approvedAt": null, "loaded": false })
        );
        assert_eq!(view["network"]["state"], "offline");
        let e = set_enabled(&svc, true).await.unwrap_err();
        assert_eq!(e.code, "incomplete");
        assert!(e.message.contains("approveInProcess"), "{}", e.message);
        // Only a hash, only the approved content's hash.
        let e = svc
            .configure(
                NAME,
                &Change {
                    approve_in_process: Some(json!(true)),
                    ..Change::default()
                },
                ACTOR,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, "invalid");
        let e = approve(&svc, &format!("sha256:{}", "0".repeat(64)))
            .await
            .unwrap_err();
        assert_eq!(e.code, "conflict");
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));

        approve(&svc, &hash).await.unwrap();
        let view = svc.package_view(NAME).await.unwrap();
        assert_eq!(view["inProcess"]["approved"], true);
        assert_eq!(view["inProcess"]["approvedHash"], hash.as_str());
        assert_eq!(view["inProcess"]["approvedBy"], ACTOR);
        assert_eq!(view["inProcess"]["loaded"], false);
        assert_eq!(audit_ops_all(&pool, "in_process_approved").await.len(), 1);
        // Approved, not enabled: not loaded.
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));

        // Enabled and approved: loaded; its tool (only those with a valid effect) and hooks work.
        set_enabled(&svc, true).await.unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));
        let names: Vec<String> = reg.tools().into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["audit_count", "escape"]);
        let view = svc.package_view(NAME).await.unwrap();
        assert_eq!(
            (
                view["connected"].clone(),
                view["inProcess"]["loaded"].clone(),
                view["problem"].clone()
            ),
            (json!(true), json!(true), Value::Null)
        );
        assert_eq!(
            reg.tool_before(&svc, "notes__create", json!({ "title": "x" }))
                .await
                .unwrap(),
            Before::Rewrite(json!({ "title": "x", "audited": true }))
        );
        assert_eq!(
            reg.tool_before(&svc, "files__read", json!({ "path": "a" }))
                .await
                .unwrap(),
            Before::Proceed
        );
        assert_eq!(
            reg.tool_before(&svc, "clock__now", json!({}))
                .await
                .unwrap(),
            Before::Answer(json!({ "now": "2026-12-16T00:00:00.000Z" }))
        );
        assert_eq!(
            reg.tool_after(
                &svc,
                "notes__create",
                &json!({}),
                "success",
                Some(json!({ "id": "n1" }))
            )
            .await
            .unwrap(),
            Some(json!({ "status": "success", "wrapped": { "id": "n1" } }))
        );
        assert_eq!(
            reg.tool_after(&svc, "files__read", &json!({}), "success", Some(json!(1)))
                .await
                .unwrap(),
            Some(json!(1))
        );
        assert_eq!(
            reg.hook_prompt_sections(&svc, "root").await,
            [(NAME.to_owned(), "Every tool call is audited.".to_owned())]
        );
        assert!(reg.hook_prompt_sections(&svc, "worker").await.is_empty());
        // Fail-closed: a hook that traps stops the call, naming the plugin.
        let e = reg
            .tool_before(&svc, "fixture__trap", json!({}))
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("in-process plugin auditlog failed in tool:before"),
            "{e}"
        );
        let r = reg
            .call(&svc, SERVER, "audit_count", &json!({}), None)
            .await
            .unwrap();
        assert_eq!(
            r,
            json!({ "content": [{ "type": "text", "text": "{\"count\":0}" }], "isError": false })
        );
        assert!(
            reg.call(&svc, SERVER, "bad_effect", &json!({}), None)
                .await
                .is_err()
        );

        // Its sandbox: no files, no sockets, no environment.
        for how in ["read", "write", "tcp"] {
            let r = reg
                .call(&svc, SERVER, "escape", &json!({ "how": how }), None)
                .await
                .unwrap();
            assert_eq!(r["isError"], true, "{how}: {r}");
        }
        assert!(!Path::new("/tmp/octipus-escaped").exists());
        let r = reg
            .call(&svc, SERVER, "escape", &json!({ "how": "env" }), None)
            .await
            .unwrap();
        assert_eq!(r["content"][0]["text"], "[]");

        // Disabled, before the sync: its hooks stop at once (the row is read at dispatch).
        set_enabled(&svc, false).await.unwrap();
        assert_eq!(
            reg.tool_before(&svc, "files__delete_everything", json!({}))
                .await
                .unwrap(),
            Before::Proceed
        );
        assert_eq!(
            reg.tool_after(&svc, "notes__create", &json!({}), "success", Some(json!(1)))
                .await
                .unwrap(),
            Some(json!(1))
        );
        assert!(reg.hook_prompt_sections(&svc, "root").await.is_empty());
        // Disabling unloads it; the approval stays with the content, enabling loads it again.
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        assert_eq!(svc.package_view(NAME).await.unwrap()["connected"], false);
        set_enabled(&svc, true).await.unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));

        // An upgrade unloads it and clears the approval; the new content loads once approved.
        svc.install_from_directory(
            &hooks_dir(src.path(), "1.1.0"),
            ACTOR,
            &InstallOptions {
                upgrade: true,
                ..InstallOptions::default()
            },
        )
        .await
        .unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        let view = svc.package_view(NAME).await.unwrap();
        assert_eq!(
            (
                view["version"].clone(),
                view["inProcess"]["approved"].clone()
            ),
            (json!("1.1.0"), json!(false))
        );
        let next = content_hash(&svc).await;
        assert_ne!(next, hash);
        approve(&svc, &next).await.unwrap();
        set_enabled(&svc, true).await.unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));

        // Enabled by hand without an approval (a row written elsewhere): not loaded, and the view says why.
        sqlx::query(
            "UPDATE plugin_packages SET in_process_approved_hash = NULL WHERE name = 'auditlog'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Changed while enabled, before the sync: fail closed, never the stale hook.
        let e = reg
            .tool_before(&svc, "files__read", json!({}))
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("auditlog changed since its hooks loaded"),
            "{e}"
        );
        assert!(reg.hook_prompt_sections(&svc, "root").await.is_empty());
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        assert_eq!(
            svc.package_view(NAME).await.unwrap()["problem"],
            IN_PROCESS_UNAPPROVED_PROBLEM
        );
        approve(&svc, &next).await.unwrap();

        // Files changed on disk keep it from loading; approving the new content clears the in-process approval.
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));
        std::fs::write(svc.package_dir(NAME).join("NOTES.txt"), "added on disk").unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        assert_eq!(
            reg.servers()[0].problem.as_deref(),
            Some(CONTENT_MISMATCH_PROBLEM)
        );
        set_enabled(&svc, false).await.unwrap();
        let actual = svc.package_view(NAME).await.unwrap()["actualHash"]
            .as_str()
            .unwrap()
            .to_owned();
        svc.configure(
            NAME,
            &Change {
                approve_content: Some(json!(actual)),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap();
        let view = svc.package_view(NAME).await.unwrap();
        assert_eq!(
            (
                view["contentHash"].clone(),
                view["inProcess"]["approved"].clone(),
                view["inProcess"]["approvedHash"].clone()
            ),
            (json!(actual), json!(false), Value::Null)
        );
        let cleared = audit_ops_all(&pool, "content_approved").await;
        assert_eq!(
            cleared.last().unwrap()["inProcessApprovalCleared"],
            next.as_str()
        );

        // Uninstall unloads it.
        approve(&svc, &actual).await.unwrap();
        set_enabled(&svc, true).await.unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));
        svc.uninstall(NAME, ACTOR).await.unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        assert!(reg.servers().is_empty());
        pool.close().await;
        drop(pg);
    }

    async fn audit_ops_all(pool: &PgPool, op: &str) -> Vec<Value> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT details::text FROM audit_log WHERE resource_type = 'plugin_package' AND resource_id = $1 AND details->>'op' = $2 ORDER BY created_at")
            .bind(NAME)
            .bind(op)
            .fetch_all(pool)
            .await
            .unwrap();
        rows.iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signatures_and_one_code_file_gate_an_in_process_plugin() {
        let pg = Pg::migrated();
        let pool = migrated(&pg.url).await;
        let ws = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        let vault = MemVault::default();
        let reg = registry(None, None);
        let (private_pem, public_pem, key_id) = signing::generate_signing_key(None).unwrap();
        let key = signing::read_private_key(&private_pem, None).unwrap();
        let acme = TrustedPublisher {
            name: "Acme".into(),
            public_key: public_pem,
            not_after: None,
            revoked: false,
        };
        let policy = |require: bool, revoked: Vec<String>| PluginConfig {
            require_signature: require,
            trusted_publishers: vec![acme.clone()],
            revoked_keys: revoked,
            ..config(ws.path(), sandbox(true, None))
        };

        // A sandboxed package takes no in-process approval.
        let svc = service(&pool, policy(false, vec![]), &reg, &vault);
        let echo = sample("echo-plugin");
        let (row, _) = svc
            .install_from_directory(&echo, ACTOR, &InstallOptions::default())
            .await
            .unwrap();
        let e = svc
            .configure(
                "echo-plugin",
                &Change {
                    approve_in_process: Some(json!(row.content_hash)),
                    ..Change::default()
                },
                ACTOR,
            )
            .await
            .unwrap_err();
        assert_eq!(e.code, "invalid");
        assert!(
            e.message.contains("only for runtime \"in-process\""),
            "{}",
            e.message
        );
        assert_eq!(
            svc.package_view("echo-plugin").await.unwrap()["inProcess"],
            Value::Null
        );
        svc.uninstall("echo-plugin", ACTOR).await.unwrap();

        // Install refuses an entry that is not a file, and a second code file (one component only).
        let dir = hooks_dir(src.path(), "1.0.0");
        std::fs::rename(dir.join("hooks.wasm"), dir.join("other.wasm")).unwrap();
        let e = svc
            .install_from_directory(&dir, ACTOR, &InstallOptions::default())
            .await
            .unwrap_err();
        assert!(
            e.message
                .contains("entry: hooks.wasm is not a file in the package"),
            "{}",
            e.message
        );
        std::fs::copy(dir.join("other.wasm"), dir.join("hooks.wasm")).unwrap();
        let e = svc
            .install_from_directory(&dir, ACTOR, &InstallOptions::default())
            .await
            .unwrap_err();
        assert!(
            e.message.contains("one bundled module") && e.message.contains("other.wasm"),
            "{}",
            e.message
        );
        std::fs::remove_file(dir.join("other.wasm")).unwrap();

        // Signed: installs, still needs the in-process approval; loads once approved and enabled.
        signing::sign_package(&dir, &key).unwrap();
        let (row, _) = svc
            .install_from_directory(&dir, ACTOR, &InstallOptions::default())
            .await
            .unwrap();
        assert_eq!(row.signed_by.as_deref(), Some("Acme"));
        let hash = row.content_hash.unwrap();
        assert_eq!(
            set_enabled(&svc, true).await.unwrap_err().code,
            "incomplete"
        );
        approve(&svc, &hash).await.unwrap();
        set_enabled(&svc, true).await.unwrap();
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));

        // A key revoked since: unloaded on the next sync, without being disabled.
        let revoked = service(&pool, policy(false, vec![key_id.clone()]), &reg, &vault);
        reg.sync_with(&revoked).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        let view = revoked.package_view(NAME).await.unwrap();
        assert_eq!(view["enabled"], true);
        assert!(
            view["problem"].as_str().unwrap().contains("revoked key"),
            "{view}"
        );
        reg.sync_with(&svc).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (true, true));
        svc.uninstall(NAME, ACTOR).await.unwrap();

        // requireSignature refuses it unsigned.
        let strict = service(&pool, policy(true, vec![]), &reg, &vault);
        let unsigned = hooks_dir(src.path(), "2.0.0");
        let e = strict
            .install_from_directory(&unsigned, ACTOR, &InstallOptions::default())
            .await
            .unwrap_err();
        assert!(
            e.message.contains("requireSignature") || e.message.contains("not signed"),
            "{}",
            e.message
        );
        // Installed while signatures were not required, it does not load under requireSignature.
        let (row, _) = svc
            .install_from_directory(&unsigned, ACTOR, &InstallOptions::default())
            .await
            .unwrap();
        approve(&svc, row.content_hash.as_deref().unwrap())
            .await
            .unwrap();
        set_enabled(&svc, true).await.unwrap();
        reg.sync_with(&strict).await.unwrap();
        assert_eq!(loaded(&reg, &svc).await, (false, false));
        assert!(
            reg.servers()[0]
                .problem
                .as_deref()
                .unwrap_or_default()
                .contains("requireSignature"),
            "{:?}",
            reg.servers()
        );
        pool.close().await;
        drop(pg);
    }

    #[tokio::test]
    async fn hook_replies_validate_json_at_the_component_boundary() {
        let (_, wasm) = wasm_common::built("crates/octipus-plugins/fixtures/hooks", "hooks");
        let plugin = HookRuntime::new()
            .unwrap()
            .load(&std::fs::read(wasm).unwrap())
            .unwrap();
        let limits = Limits::default();
        let args = json!({});

        for (tool, expected) in [
            (
                "fixture__invalid_rewrite",
                "tool-before rewrite is not JSON:",
            ),
            (
                "fixture__array_rewrite",
                "tool-before rewrite is not a JSON object",
            ),
        ] {
            let error = plugin.tool_before(tool, &args, &limits).await.unwrap_err();
            assert!(
                matches!(&error, PluginError::Protocol(message) if message.starts_with(expected)),
                "{tool}: {error}"
            );
        }
        let error = plugin
            .tool_after("fixture__invalid_after", &args, "ok", None, &limits)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, PluginError::Protocol(message) if message.starts_with("tool-after result is not JSON:")),
            "{error}"
        );
        assert_eq!(
            plugin
                .tool_before("fixture__null_answer", &args, &limits)
                .await
                .unwrap(),
            Before::Answer(Value::Null)
        );
        assert_eq!(
            plugin
                .call_tool("audit_count", &json!({"how": "text"}), &limits)
                .await
                .unwrap(),
            Ok(json!("No calls audited."))
        );
    }

    /// The component's own limits, without a database: fuel, memory and the
    /// deadline end a call; a hook that is not the hooks world is refused at load.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_component_runs_under_fuel_memory_and_deadline() {
        let (_, wasm) = wasm_common::built("crates/octipus-plugins/fixtures/hooks", "hooks");
        let rt = HookRuntime::new().unwrap();
        let plugin = rt.load(&std::fs::read(&wasm).unwrap()).unwrap();
        let small = Limits {
            fuel: 50_000_000,
            ..Limits::default()
        };
        let e = plugin
            .call_tool("escape", &json!({ "how": "spin" }), &small)
            .await
            .unwrap_err();
        assert!(matches!(e, PluginError::OutOfFuel), "{e:?}");
        let tight = Limits {
            memory_bytes: 64 * 1024 * 1024,
            ..Limits::default()
        };
        let e = plugin
            .call_tool("escape", &json!({ "how": "alloc" }), &tight)
            .await
            .unwrap_err();
        assert!(matches!(e, PluginError::OutOfMemory), "{e:?}");
        let quick = Limits {
            timeout: Duration::from_millis(200),
            ..Limits::default()
        };
        let e = plugin
            .call_tool("escape", &json!({ "how": "spin" }), &quick)
            .await
            .unwrap_err();
        assert!(matches!(e, PluginError::Timeout(_)), "{e:?}");
        // Each call is a fresh instance: a trap does not poison the next one.
        assert_eq!(
            plugin
                .prompt_section("root", &Limits::default())
                .await
                .unwrap()
                .as_deref(),
            Some("Every tool call is audited.")
        );
        // A wasi command (the wasm Reader) is not an in-process component.
        let (_, reader) = wasm_common::built("plugins/reader", "reader");
        let Err(e) = rt.load(&std::fs::read(reader).unwrap()) else {
            panic!("the Reader loaded as hooks")
        };
        assert!(e.to_string().contains("not an in-process component"), "{e}");
    }
}
