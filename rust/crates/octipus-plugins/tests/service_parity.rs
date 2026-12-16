//! The plugin package service against Node's on a real Postgres: the same
//! steps (bundled Reader, the echo fixture's install, settings, secrets,
//! enable, disable, upgrade, uninstall, approvals and their refusals) run by
//! Node's service (`tests/service-peer.ts`) on one database and by
//! [`PluginPackages`] on another, migrated alike; each step's outcome and the
//! rows left in `plugin_packages`, the `plugin_package` audit rows and the
//! vault's system secrets must be equal. Then the Reader's view must equal
//! Node's recorded one in `conformance/baseline/57-plugins-recording.json`
//! (`tests/fixtures/reader_view_baseline.json`), and an in-process package
//! must list disabled with its reason.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use common::{Pg, node_command, repo_root};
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
    async fn delete_system_secret(&self, name: &str) -> Result<(), PluginPackageError> {
        self.0.lock().unwrap().retain(|r| r.0 != name);
        Ok(())
    }
}

async fn migrated(url: &str) -> PgPool {
    let pool = PgPool::connect(url).await.unwrap();
    let migrations = octipus_db::read_migrations(&repo_root().join("src/db/migrations")).unwrap();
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

fn outcome<T>(step: &str, r: Result<T, PluginPackageError>) -> Value {
    match r {
        Ok(_) => json!({ "step": step, "ok": true }),
        Err(e) => {
            json!({ "step": step, "code": e.code, "message": e.message, "problems": e.problems })
        }
    }
}

/// Times and the per-side workspace path are not compared.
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
        bundled_root: Some(repo_root().join("plugins")),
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
    repo_root().join("src/plugins/packages/fixtures/echo-plugin")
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
    results.push(outcome(
        "install reader",
        svc.install_bundled("reader", ACTOR, false).await,
    ));
    let views = svc.list_packages().await;
    let reader_view = views
        .as_ref()
        .ok()
        .and_then(|v| v.iter().find(|x| x["name"] == "reader").cloned())
        .unwrap_or(Value::Null);
    results.push(outcome("view", views));
    results.push(outcome(
        "install reader again",
        svc.install_bundled("reader", ACTOR, false).await,
    ));
    results.push(outcome(
        "install echo",
        svc.install_from_directory(&echo_dir(), ACTOR, &InstallOptions::default())
            .await,
    ));
    results.push(outcome(
        "enable without settings",
        svc.configure("echo-plugin", &enable(true), ACTOR).await,
    ));
    results.push(outcome(
        "bad settings",
        svc.configure("echo-plugin", &settings(json!({ "region": "mars" })), ACTOR)
            .await,
    ));
    results.push(outcome(
        "settings",
        svc.configure("echo-plugin", &settings(json!({ "region": "eu" })), ACTOR)
            .await,
    ));
    results.push(outcome(
        "secret",
        svc.set_secret("echo-plugin", "ECHO_TOKEN", Some("t0ken"), ACTOR)
            .await,
    ));
    let vault_seen = vault.rows();
    results.push(outcome(
        "undeclared secret",
        svc.set_secret("echo-plugin", "NOPE", Some("x"), ACTOR)
            .await,
    ));
    results.push(outcome(
        "enable",
        svc.configure("echo-plugin", &enable(true), ACTOR).await,
    ));
    results.push(outcome(
        "remove required secret while enabled",
        svc.set_secret("echo-plugin", "ECHO_TOKEN", None, ACTOR)
            .await,
    ));
    results.push(outcome(
        "disable",
        svc.configure("echo-plugin", &enable(false), ACTOR).await,
    ));
    let upgrade = InstallOptions {
        upgrade: true,
        ..InstallOptions::default()
    };
    results.push(outcome(
        "upgrade",
        svc.install_from_directory(&echo_dir(), ACTOR, &upgrade)
            .await,
    ));
    let approve_true = Change {
        approve_content: Some(json!(true)),
        ..Change::default()
    };
    results.push(outcome(
        "approve content true",
        svc.configure("echo-plugin", &approve_true, ACTOR).await,
    ));
    results.push(outcome(
        "remove secret",
        svc.set_secret("echo-plugin", "ECHO_TOKEN", None, ACTOR)
            .await,
    ));
    results.push(outcome(
        "uninstall echo",
        svc.uninstall("echo-plugin", ACTOR).await,
    ));
    let scopes = |v: Value| Change {
        approve_host_scopes: Some(v),
        ..Change::default()
    };
    results.push(outcome(
        "undeclared scope",
        svc.configure("reader", &scopes(json!(["mail:send"])), ACTOR)
            .await,
    ));
    results.push(outcome(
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
    ));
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
    let node_db = migrated(&pg.url).await;
    sqlx::query("CREATE DATABASE rust_side")
        .execute(&node_db)
        .await
        .unwrap();
    let rust_url = pg
        .url
        .rsplit_once('/')
        .map(|(base, _)| format!("{base}/rust_side"))
        .unwrap();
    let rust_db = migrated(&rust_url).await;

    let node_ws = tempfile::tempdir().unwrap();
    let rust_ws = tempfile::tempdir().unwrap();
    let mut cmd = node_command(
        &pg.url,
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/service-peer.ts"),
    );
    cmd.current_dir(repo_root())
        .env("WORKSPACE_PATH", node_ws.path())
        .env("LOG_LEVEL", "fatal")
        .arg(ACTOR)
        .arg(echo_dir());
    let out = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "Node peer failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let node: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("peer output: {e}: {}", String::from_utf8_lossy(&out.stdout)));
    let rust = rust_side(rust_db.clone(), rust_ws.path()).await;

    let n = |k: &str| normalize(&node[k], &node_ws.path().display().to_string());
    let r = |k: &str| normalize(&rust[k], &rust_ws.path().display().to_string());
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
        node["vaultSeen"].as_array().map(Vec::len),
        Some(1),
        "Node stored the secret"
    );

    // The Reader's view: Node's live one, and the conformance recording.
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
    let inproc = repo_root().join("src/plugins/packages/fixtures/inproc-plugin");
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

    node_db.close().await;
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
        .install_from_directory(
            &repo_root().join("src/plugins/packages/fixtures/inproc-plugin"),
            ACTOR,
            &InstallOptions::default(),
        )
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
