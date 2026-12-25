//! The plugin package service against Node's on a real Postgres: the same
//! steps (bundled Reader, the echo fixture's install, settings, secrets,
//! enable, disable, upgrade, uninstall, approvals and their refusals) run by
//! [`PluginPackages`]; each step's outcome and the rows left in
//! `plugin_packages`, the `plugin_package` audit rows and the vault's system
//! secrets must be the ones saved from Node. Then the Reader's view must
//! equal Node's, and the one recorded over HTTP
//! (`tests/fixtures/reader_view_baseline.json`), and an in-process package
//! must list disabled with its reason.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;
#[path = "../../octipus-tools/tests/common/saved.rs"]
mod saved;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use common::{Pg, repo_root};
use octipus_plugins::declarations::SandboxHost;
use octipus_plugins::service::{
    Change, InstallOptions, NoHost, PackageRow, PluginConfig, PluginPackageError, PluginPackages,
    PluginVault,
};
use serde_json::{Value, json};
use sqlx::PgPool;

const ACTOR: &str = "11111111-1111-4111-8111-111111111111";

/// The vault calls, as system rows: name, description, tags.
#[derive(Default)]
struct Recorded(Mutex<Vec<(String, String, Vec<String>)>>);

impl Recorded {
    fn rows(&self) -> Vec<Value> {
        let mut rows: Vec<Value> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(n, d, t)| json!({ "name": n, "description": d, "tags": t }))
            .collect();
        rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        rows
    }
}

impl PluginVault for &Recorded {
    async fn system_secret_names(&self) -> Result<Vec<String>, PluginPackageError> {
        Ok(self.0.lock().unwrap().iter().map(|r| r.0.clone()).collect())
    }
    async fn set_system_secret(
        &self,
        name: &str,
        _value: &str,
        description: &str,
        tags: &[&str],
    ) -> Result<(), PluginPackageError> {
        let mut rows = self.0.lock().unwrap();
        rows.retain(|r| r.0 != name);
        rows.push((
            name.to_owned(),
            description.to_owned(),
            tags.iter().map(|t| (*t).to_owned()).collect(),
        ));
        Ok(())
    }
    async fn system_secret(&self, _name: &str) -> Result<Option<String>, PluginPackageError> {
        Ok(None)
    }
    async fn delete_system_secret(&self, name: &str) -> Result<(), PluginPackageError> {
        self.0.lock().unwrap().retain(|r| r.0 != name);
        Ok(())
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
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO users (id, username, email) VALUES ('{ACTOR}', 'admin', 'admin@example.test')"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool
}

async fn rows(pool: &PgPool, sql: &str) -> Vec<Value> {
    let text: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT to_jsonb(t)::text FROM ({sql}) t"
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    text.iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect()
}

/// A step's outcome and the `plugin_packages` rows right after it.
async fn outcome<T>(pool: &PgPool, step: &str, r: Result<T, PluginPackageError>) -> Value {
    let mut v = match r {
        Ok(_) => json!({ "step": step, "ok": true }),
        Err(e) => {
            json!({ "step": step, "code": e.code, "message": e.message, "problems": e.problems })
        }
    };
    v["packages"] = json!(rows(pool, "SELECT * FROM plugin_packages ORDER BY name").await);
    v
}

/// Times and the workspace path are not compared.
fn normalize(v: &Value, workspace: &str) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| {
                    let time = k.ends_with("_at") || k.ends_with("At");
                    (
                        k.clone(),
                        if time && !x.is_null() {
                            json!("<time>")
                        } else {
                            normalize(x, workspace)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(|x| normalize(x, workspace)).collect()),
        Value::String(s) => Value::String(s.replace(workspace, "<workspace>")),
        other => other.clone(),
    }
}

/// `want` with the recording's placeholders matching any value.
fn matches(want: &Value, got: &Value, path: &str, diffs: &mut Vec<String>) {
    match (want, got) {
        (Value::String(w), _)
            if ["<time>", "<redacted>", "<num>"].contains(&w.as_str())
                || w.starts_with("<uuid:") => {}
        (Value::String(w), Value::String(g)) if w.contains("<hex>") => {
            let (pre, post) = w.split_once("<hex>").unwrap();
            let mid = g.strip_prefix(pre).and_then(|r| r.strip_suffix(post));
            if !mid.is_some_and(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_hexdigit())) {
                diffs.push(format!("{path}: want {w}, got {g}"));
            }
        }
        (Value::Object(w), Value::Object(g)) => {
            let keys: std::collections::BTreeSet<&String> = w.keys().chain(g.keys()).collect();
            for k in keys {
                matches(
                    w.get(k).unwrap_or(&Value::Null),
                    g.get(k).unwrap_or(&Value::Null),
                    &format!("{path}.{k}"),
                    diffs,
                );
                if w.contains_key(k) != g.contains_key(k) {
                    diffs.push(format!("{path}.{k}: present on one side only"));
                }
            }
        }
        (Value::Array(w), Value::Array(g)) if w.len() == g.len() => {
            for (i, (a, b)) in w.iter().zip(g).enumerate() {
                matches(a, b, &format!("{path}[{i}]"), diffs);
            }
        }
        _ if want == got => {}
        _ => diffs.push(format!("{path}: want {want}, got {got}")),
    }
}

fn config(workspace: &Path) -> PluginConfig {
    PluginConfig {
        workspace_root: workspace.to_path_buf(),
        bundled_root: Some(sample("bundled")),
        require_signature: false,
        trusted_publishers: Vec::new(),
        revoked_keys: Vec::new(),
        sandbox: SandboxHost {
            required: true,
            runner: Some("bwrap".to_owned()),
            unavailable: None,
        },
        extensions_dir: None,
    }
}

fn echo_dir() -> PathBuf {
    sample("echo-plugin")
}

async fn rust_side(pool: PgPool, workspace: &Path) -> Value {
    let vault = Recorded::default();
    let svc = PluginPackages::new(pool.clone(), config(workspace), NoHost, &vault);
    let enable = |on: bool| Change {
        enabled: Some(on),
        ..Change::default()
    };
    let settings = |v: Value| Change {
        settings: Some(v),
        ..Change::default()
    };
    let mut results = Vec::new();
    results.push(
        outcome(
            &pool,
            "install reader",
            svc.install_bundled("reader", ACTOR, false).await,
        )
        .await,
    );
    let views = svc.list_packages().await;
    let reader_view = views
        .as_ref()
        .ok()
        .and_then(|v| v.iter().find(|x| x["name"] == "reader").cloned())
        .unwrap_or(Value::Null);
    results.push(outcome(&pool, "view", views).await);
    results.push(
        outcome(
            &pool,
            "install reader again",
            svc.install_bundled("reader", ACTOR, false).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "install echo",
            svc.install_from_directory(&echo_dir(), ACTOR, &InstallOptions::default())
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "enable without settings",
            svc.configure("echo-plugin", &enable(true), ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "bad settings",
            svc.configure("echo-plugin", &settings(json!({ "region": "mars" })), ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "settings",
            svc.configure("echo-plugin", &settings(json!({ "region": "eu" })), ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "secret",
            svc.set_secret("echo-plugin", "ECHO_TOKEN", Some("t0ken"), ACTOR)
                .await,
        )
        .await,
    );
    let vault_seen = vault.rows();
    results.push(
        outcome(
            &pool,
            "undeclared secret",
            svc.set_secret("echo-plugin", "NOPE", Some("x"), ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "enable",
            svc.configure("echo-plugin", &enable(true), ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "remove required secret while enabled",
            svc.set_secret("echo-plugin", "ECHO_TOKEN", None, ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "disable",
            svc.configure("echo-plugin", &enable(false), ACTOR).await,
        )
        .await,
    );
    let upgrade = InstallOptions {
        upgrade: true,
        ..InstallOptions::default()
    };
    results.push(
        outcome(
            &pool,
            "upgrade",
            svc.install_from_directory(&echo_dir(), ACTOR, &upgrade)
                .await,
        )
        .await,
    );
    let approve_true = Change {
        approve_content: Some(json!(true)),
        ..Change::default()
    };
    results.push(
        outcome(
            &pool,
            "approve content true",
            svc.configure("echo-plugin", &approve_true, ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "remove secret",
            svc.set_secret("echo-plugin", "ECHO_TOKEN", None, ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "uninstall echo",
            svc.uninstall("echo-plugin", ACTOR).await,
        )
        .await,
    );
    let scopes = |v: Value| Change {
        approve_host_scopes: Some(v),
        ..Change::default()
    };
    results.push(
        outcome(
            &pool,
            "undeclared scope",
            svc.configure("reader", &scopes(json!(["mail:send"])), ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "approve scopes",
            svc.configure(
                "reader",
                &scopes(json!([
                    "web:read",
                    "model:complete",
                    "notes:write",
                    "tasks:write"
                ])),
                ACTOR,
            )
            .await,
        )
        .await,
    );
    // The Reader's own lifecycle: what it supports, and what it refuses.
    results.push(
        outcome(
            &pool,
            "reader settings",
            svc.configure("reader", &settings(json!({})), ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "reader undeclared setting",
            svc.configure("reader", &settings(json!({ "mode": "x" })), ACTOR)
                .await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "reader undeclared secret",
            svc.set_secret("reader", "TOKEN", Some("x"), ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "enable reader",
            svc.configure("reader", &enable(true), ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "disable reader",
            svc.configure("reader", &enable(false), ACTOR).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "upgrade reader",
            svc.install_bundled("reader", ACTOR, true).await,
        )
        .await,
    );
    results.push(
        outcome(
            &pool,
            "uninstall reader",
            svc.uninstall("reader", ACTOR).await,
        )
        .await,
    );
    json!({
        "results": results,
        "readerView": reader_view,
        "packages": rows(&pool, "SELECT * FROM plugin_packages ORDER BY name").await,
        "audit": rows(&pool, "SELECT user_id, action, resource_type, resource_id, details FROM audit_log WHERE resource_type = 'plugin_package' ORDER BY created_at, id").await,
        "vaultSeen": vault_seen,
        "vault": vault.rows(),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn service_matches_node_on_postgres() {
    let pg = Pg::start();
    let rust_db = migrated(&pg.url).await;
    let rust_ws = tempfile::tempdir().unwrap();
    let rust = rust_side(rust_db.clone(), rust_ws.path()).await;

    // The Reader's content hash changes with every edit of it: masked. The
    // echo plugin's stays, so the way of hashing is still compared.
    let reader_hash = rust["results"][0]["packages"][0]["content_hash"]
        .as_str()
        .unwrap();
    let n = |k: &str| saved::saved("service", k);
    let r = |k: &str| -> Value {
        let got = normalize(&rust[k], &rust_ws.path().display().to_string()).to_string();
        serde_json::from_str(&got.replace(reader_hash, "<reader hash>")).unwrap()
    };
    for key in ["results", "packages", "audit", "vaultSeen", "vault"] {
        let (want, got) = (n(key), r(key));
        if want != got {
            let (w, g) = (
                serde_json::to_string_pretty(&want).unwrap(),
                serde_json::to_string_pretty(&got).unwrap(),
            );
            panic!("{key} differ\n--- node\n{w}\n--- rust\n{g}");
        }
    }
    assert_eq!(
        n("vaultSeen").as_array().map(Vec::len),
        Some(1),
        "Node stored the secret"
    );

    // The Reader's view: Node's, and the conformance recording.
    let mut diffs = Vec::new();
    matches(&n("readerView"), &r("readerView"), "readerView", &mut diffs);
    assert!(
        diffs.is_empty(),
        "Reader view differs from Node's:\n{}",
        diffs.join("\n")
    );
    let baseline: Value = serde_json::from_str(
        &std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/reader_view_baseline.json"),
        )
        .unwrap(),
    )
    .unwrap();
    matches(
        &baseline["view"],
        &rust["readerView"],
        "baseline",
        &mut diffs,
    );
    assert!(
        diffs.is_empty(),
        "Reader view differs from the baseline:\n{}",
        diffs.join("\n")
    );

    // An in-process package installs, but lists disabled with its reason.
    let inproc_vault = Recorded::default();
    let svc = PluginPackages::new(
        rust_db.clone(),
        config(rust_ws.path()),
        NoHost,
        &inproc_vault,
    );
    let inproc = sample("inproc-plugin");
    let installed: Result<(PackageRow, Vec<String>), _> = svc
        .install_from_directory(&inproc, ACTOR, &InstallOptions::default())
        .await;
    let (row, _) = installed.unwrap();
    let view = svc.package_view(&row.name).await.unwrap();
    assert_eq!(view["enabled"], false);
    assert_eq!(
        view["problem"],
        octipus_plugins::declarations::IN_PROCESS_RUST_PROBLEM
    );
    assert_eq!(view["inProcess"]["loaded"], false);
    let enable = svc
        .configure(
            &row.name,
            &Change {
                enabled: Some(true),
                ..Change::default()
            },
            ACTOR,
        )
        .await
        .unwrap_err();
    assert_eq!(enable.code, "incomplete");
    assert!(enable.message.contains("never loads"), "{}", enable.message);

    rust_db.close().await;
    drop(pg);
}

#[tokio::test]
async fn legacy_cards_ignore_host_state_and_reject_approval_atomically() {
    struct Connected;
    impl octipus_plugins::service::HostState for Connected {
        fn connected(&self, _: &str) -> bool {
            true
        }
        fn server_problem(&self, _: &str) -> Option<String> {
            Some("stale server".into())
        }
    }

    let pg = Pg::start();
    let pool = migrated(&pg.url).await;
    let workspace = tempfile::tempdir().unwrap();
    let extensions = tempfile::tempdir().unwrap();
    std::fs::write(extensions.path().join("legacy.ts"), "").unwrap();
    let mut cfg = config(workspace.path());
    cfg.extensions_dir = Some(extensions.path().to_owned());
    let vault = Recorded::default();
    let svc = PluginPackages::new(pool.clone(), cfg, Connected, &vault);
    svc.install_bundled("reader", ACTOR, false).await.unwrap();
    let (row, _) = svc
        .install_from_directory(&sample("inproc-plugin"), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    let before = svc.list_packages().await.unwrap();
    assert_eq!(before.len(), 3);
    let reader = before.iter().find(|c| c["name"] == "reader").unwrap();
    assert_eq!(reader["connected"], true);
    assert_eq!(reader["problem"], Value::Null);
    let package = before.iter().find(|c| c["name"] == row.name).unwrap();
    assert_eq!(
        package["problem"],
        octipus_plugins::declarations::IN_PROCESS_RUST_PROBLEM
    );
    assert_eq!(package["inProcess"]["loaded"], false);
    let extension = before.last().unwrap();
    assert_eq!(extension["name"], "legacy");
    assert_eq!(extension["origin"]["source"], "extension");
    assert!(extension["problem"].as_str().is_some_and(|s| !s.is_empty()));
    for card in [package, extension] {
        assert_eq!(card["enabled"], false);
        assert_eq!(card["connected"], false);
    }
    for (name, code) in [(row.name.as_str(), "incomplete"), ("reader", "invalid")] {
        let change = Change {
            approve_in_process: Some(json!(true)),
            enabled: Some(true),
            ..Change::default()
        };
        let err = svc.configure(name, &change, ACTOR).await.unwrap_err();
        assert_eq!(err.code, code);
        assert_eq!(svc.list_packages().await.unwrap(), before);
    }
    pool.close().await;
    drop(pg);
}

/// A package whose server needs Node is refused (D14): when it is validated and installed, and,
/// for one installed earlier, when it is enabled and started.
#[tokio::test]
async fn a_node_server_is_refused_at_every_step() {
    use octipus_plugins::declarations::NODE_SERVER_PROBLEM;
    let pg = Pg::start();
    let pool = migrated(&pg.url).await;
    let workspace = tempfile::tempdir().unwrap();
    let vault = Recorded::default();
    let svc = PluginPackages::new(pool.clone(), config(workspace.path()), NoHost, &vault);

    let source = tempfile::tempdir().unwrap();
    let manifest = std::fs::read_to_string(echo_dir().join("octipus-plugin.json"))
        .unwrap()
        .replace("\"python3\"", "\"node\"")
        .replace("server.py", "server.mjs");
    std::fs::write(source.path().join("octipus-plugin.json"), manifest).unwrap();
    std::fs::write(source.path().join("server.mjs"), "").unwrap();
    let checked = svc.validate_directory(source.path()).await.unwrap();
    assert_eq!(
        checked.problems,
        [format!("server.command: {NODE_SERVER_PROBLEM}")]
    );
    let refused = svc
        .install_from_directory(source.path(), ACTOR, &InstallOptions::default())
        .await
        .unwrap_err();
    assert_eq!(refused.code, "invalid");
    assert!(refused.message.ends_with(NODE_SERVER_PROBLEM), "{refused}");
    assert_eq!(svc.list_packages().await.unwrap().len(), 0);

    // One an earlier Octipus installed: listed with the reason, never enabled or started.
    svc.install_from_directory(&echo_dir(), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE plugin_packages SET manifest = jsonb_set(manifest, '{server,command}', '\"node\"')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let view = svc.package_view("echo-plugin").await.unwrap();
    assert_eq!(view["problem"], NODE_SERVER_PROBLEM);
    let enable = Change {
        enabled: Some(true),
        ..Change::default()
    };
    let err = svc
        .configure("echo-plugin", &enable, ACTOR)
        .await
        .unwrap_err();
    assert_eq!(err.code, "incomplete");
    assert!(err.message.ends_with(NODE_SERVER_PROBLEM), "{err}");
    sqlx::query("UPDATE plugin_packages SET enabled = true")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        svc.check_before_start("echo-plugin")
            .await
            .unwrap()
            .as_deref(),
        Some(NODE_SERVER_PROBLEM)
    );
    svc.uninstall("echo-plugin", ACTOR).await.unwrap();
    pool.close().await;
    drop(pg);
}

/// A wasm package runs in wasmtime, so it enables where the host has no OS
/// sandbox runner even though the sandbox is required.
#[tokio::test]
async fn wasm_package_enables_without_an_os_sandbox_runner() {
    let pg = Pg::start();
    let pool = migrated(&pg.url).await;
    let workspace = tempfile::tempdir().unwrap();
    let package = tempfile::tempdir().unwrap();
    std::fs::write(
        package.path().join("octipus-plugin.json"),
        json!({
            "name": "wasm-echo", "version": "1.0.0", "apiVersion": "1.0.0",
            "title": "Wasm echo", "description": "Test fixture", "runtime": "wasm",
            "entry": "echo.wasm", "tools": { "echo": { "effect": "read", "description": "Echo" } }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(package.path().join("echo.wasm"), b"\0asm\x0d\0\x01\0").unwrap();
    let mut cfg = config(workspace.path());
    cfg.sandbox = SandboxHost {
        required: true,
        runner: None,
        unavailable: Some("bwrap: not installed".to_owned()),
    };
    let vault = Recorded::default();
    let svc = PluginPackages::new(pool.clone(), cfg, NoHost, &vault);
    svc.install_from_directory(package.path(), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    let enable = Change {
        enabled: Some(true),
        ..Change::default()
    };
    let row = svc.configure("wasm-echo", &enable, ACTOR).await.unwrap();
    assert!(row.enabled);
    let view = svc.package_view("wasm-echo").await.unwrap();
    assert_eq!(view["enabled"], true);
    assert_eq!(view["problem"], Value::Null);
    assert_eq!(view["network"]["state"], "offline");
    let runtime = view["declarations"]
        .as_array()
        .and_then(|d| d.iter().find(|x| x["id"] == "runtime"))
        .unwrap_or_else(|| panic!("no runtime declaration: {view}"));
    assert_eq!(runtime["detail"], "runtime: wasm", "{runtime}");

    // A package-runtime server on the same host still does not run.
    let echo = svc
        .install_from_directory(&echo_dir(), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    let err = svc
        .configure(&echo.0.name, &enable, ACTOR)
        .await
        .unwrap_err();
    assert!(err.message.contains("Not sandboxed"), "{}", err.message);
    pool.close().await;
    drop(pg);
}

/// Writes the row from inside `configure` (its secrets lookup), as a request
/// running at the same time would: disables the package and drops its scopes.
struct Racing {
    pool: PgPool,
    armed: std::sync::atomic::AtomicBool,
    inner: Recorded,
}

impl PluginVault for &Racing {
    async fn system_secret_names(&self) -> Result<Vec<String>, PluginPackageError> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            sqlx::query("UPDATE plugin_packages SET enabled = false, approved_host_scopes = '[]'::jsonb WHERE name = 'echo-plugin'")
                .execute(&self.pool)
                .await
                .unwrap();
        }
        (&self.inner).system_secret_names().await
    }
    async fn set_system_secret(
        &self,
        name: &str,
        value: &str,
        description: &str,
        tags: &[&str],
    ) -> Result<(), PluginPackageError> {
        (&self.inner)
            .set_system_secret(name, value, description, tags)
            .await
    }
    async fn system_secret(&self, _name: &str) -> Result<Option<String>, PluginPackageError> {
        Ok(None)
    }
    async fn delete_system_secret(&self, name: &str) -> Result<(), PluginPackageError> {
        (&self.inner).delete_system_secret(name).await
    }
}

#[tokio::test]
async fn settings_change_racing_a_revocation_saves_nothing() {
    let pg = Pg::start();
    let pool = migrated(&pg.url).await;
    let workspace = tempfile::tempdir().unwrap();
    let vault = Racing {
        pool: pool.clone(),
        armed: false.into(),
        inner: Recorded::default(),
    };
    let svc = PluginPackages::new(pool.clone(), config(workspace.path()), NoHost, &vault);
    let settings = |region: &str| Change {
        settings: Some(json!({ "region": region })),
        ..Change::default()
    };
    svc.install_from_directory(&echo_dir(), ACTOR, &InstallOptions::default())
        .await
        .unwrap();
    svc.configure("echo-plugin", &settings("eu"), ACTOR)
        .await
        .unwrap();
    svc.set_secret("echo-plugin", "ECHO_TOKEN", Some("t"), ACTOR)
        .await
        .unwrap();
    let enable = Change {
        enabled: Some(true),
        ..Change::default()
    };
    assert!(
        svc.configure("echo-plugin", &enable, ACTOR)
            .await
            .unwrap()
            .enabled
    );

    vault.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = svc
        .configure("echo-plugin", &settings("us"), ACTOR)
        .await
        .unwrap_err();
    assert_eq!(err.code, "conflict", "{}", err.message);
    let row = svc.find_row("echo-plugin").await.unwrap().unwrap();
    assert!(!row.enabled, "the stale write re-enabled the package");
    assert_eq!(row.approved_host_scopes, Some(Vec::new()));
    assert_eq!(row.settings["region"], "eu");
    // Read again, the same change goes through.
    let row = svc
        .configure("echo-plugin", &settings("us"), ACTOR)
        .await
        .unwrap();
    assert_eq!(row.settings["region"], "us");
    assert!(!row.enabled);
    pool.close().await;
    drop(pg);
}
