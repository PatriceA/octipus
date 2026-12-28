//! Install consent on a real Postgres (Docker, label `octipus-rust-test=1`,
//! removed on drop): a preview staged, refused for another hash (409) while
//! it stays usable, installed for the hash shown; then a consent to the
//! installed package for a hash its files do not have is a 409 naming the
//! actual hash (consent.ts `installPreview`, `consentToInstalled`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../octipus-db/tests/common/mod.rs"]
mod common;

use common::{Pg, repo_root};
use octipus_plugins::declarations::SandboxHost;
use octipus_plugins::service::{
    Change, ConsentRequest, InstallOptions, NoHost, PluginConfig, PluginPackageError,
    PluginPackages, PluginVault,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const ACTOR: &str = "11111111-1111-4111-8111-111111111111";

struct NoVault;

impl PluginVault for NoVault {
    async fn system_secret_names(&self) -> Result<Vec<String>, PluginPackageError> {
        Ok(Vec::new())
    }
    async fn set_system_secret(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &[&str],
    ) -> Result<(), PluginPackageError> {
        Ok(())
    }
    async fn delete_system_secret(&self, _: &str) -> Result<(), PluginPackageError> {
        Ok(())
    }
    async fn system_secret(&self, _: &str) -> Result<Option<String>, PluginPackageError> {
        Ok(None)
    }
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

fn request(hash: &str, accepted: Vec<String>) -> ConsentRequest {
    ConsentRequest {
        content_hash: hash.to_owned(),
        accepted,
        enable: false,
        settings: None,
        secrets: Map::new(),
    }
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn consent_refuses_another_hash_and_installs_the_one_shown() {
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
    let cfg = PluginConfig {
        workspace_root: workspace.path().to_path_buf(),
        bundled_root: None,
        require_signature: false,
        trusted_publishers: Vec::new(),
        revoked_keys: Vec::new(),
        sandbox: SandboxHost {
            required: true,
            runner: Some("bwrap".into()),
            unavailable: None,
        },
        extensions_dir: None,
    };
    let svc = PluginPackages::new(pool.clone(), cfg, NoHost, NoVault);
    let area = workspace.path().join("plugin-previews").join("p1");
    let staged = svc
        .stage_preview(
            package.path(),
            ACTOR,
            &InstallOptions::default(),
            &area,
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    assert!(staged.view.contains_key("previewId") && staged.view.contains_key("expiresAt"));
    let required: Vec<String> = octipus_plugins::service::required_consent_ids(&staged.items);
    assert!(!required.is_empty(), "a new package asks for consent");

    // Another hash: 409, and nothing is spent.
    let other = format!("sha256:{}", "0".repeat(64));
    let err = svc
        .check_staged(&staged, &mut request(&other, required.clone()))
        .unwrap_err();
    assert_eq!(err.code, "conflict", "{}", err.message);
    // An item not agreed: 409 incomplete.
    let err = svc
        .check_staged(&staged, &mut request(&staged.content_hash, Vec::new()))
        .unwrap_err();
    assert_eq!(err.code, "incomplete", "{}", err.message);

    let mut ok = request(&staged.content_hash, required);
    svc.check_staged(&staged, &mut ok).unwrap();
    let done = svc.install_staged(&staged, ok, ACTOR, "p1").await.unwrap();
    assert_eq!(done["name"], "wasm-echo");
    assert_eq!(done["contentHash"], json!(staged.content_hash));
    assert_eq!(done["enabled"], false);

    // Consent to the installed package for a hash its files do not have.
    let err = svc
        .consent_to_installed("wasm-echo", request(&other, Vec::new()), ACTOR)
        .await
        .unwrap_err();
    assert_eq!(err.code, "conflict");
    assert_eq!(
        err.details.get("actualHash"),
        Some(&json!(staged.content_hash)),
        "{}",
        err.message
    );
    let view = svc.consent_view("wasm-echo").await.unwrap();
    assert_eq!(view["contentHash"], json!(staged.content_hash));

    // Killed during an upgrade: the new files are there, the row is not.
    let target = svc.package_dir("wasm-echo");
    let aside = target.with_file_name("wasm-echo.previous-1-a");
    let unpacking = target.with_file_name(".installing-1-a");
    let files = |dir: &std::path::Path| std::fs::read(dir.join("echo.wasm")).ok();
    let good = files(&target);
    std::fs::rename(&target, &aside).unwrap();
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("echo.wasm"), "newer").unwrap();
    std::fs::create_dir(&unpacking).unwrap();
    let note = |name: &str, what: &Value| {
        let path = target.with_file_name(name);
        std::fs::write(&path, what.to_string()).unwrap();
        path
    };
    let was_on = note("wasm-echo.begun-1-a", &json!({"on": staged.content_hash}));
    let began = note("half.begun-1-a", &json!({"new": true}));
    sqlx::query(
        "INSERT INTO plugin_packages (name, version, manifest, settings)
         SELECT unnest(ARRAY['half', 'unpinned']), version, manifest, settings FROM plugin_packages",
    )
    .execute(&pool)
    .await
    .unwrap();
    // An install that is still at work is left alone.
    let working = std::fs::File::open(&began).unwrap();
    working.lock().unwrap();
    svc.repair_interrupted().await.unwrap();
    assert!(began.exists());
    assert_eq!(svc.installed().await.unwrap().len(), 3);
    drop(working);
    svc.repair_interrupted().await.unwrap();
    assert_eq!((files(&target), aside.exists()), (good.clone(), false));
    let rows = svc.installed().await.unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    // Without a note its files may only be on a disk that is not there today.
    assert_eq!(names, ["unpinned", "wasm-echo"]);
    assert!(rows[1].enabled && !was_on.exists() && !began.exists());
    // What the admin decides later counts more than what a failure left.
    let off = Change {
        enabled: Some(false),
        ..Default::default()
    };
    let was_on = note("wasm-echo.begun-1-b", &json!({"on": staged.content_hash}));
    svc.configure("wasm-echo", &off, ACTOR).await.unwrap();
    assert!(!was_on.exists());
    // Killed after it: only the old files are left over.
    std::fs::create_dir(&aside).unwrap();
    std::fs::write(aside.join("echo.wasm"), "older").unwrap();
    // One may still be unpacking elsewhere; a day later it is not.
    assert!(unpacking.exists());
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_hours(48);
    std::fs::File::open(&unpacking)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    svc.repair_interrupted().await.unwrap();
    assert_eq!((files(&target), aside.exists()), (good, false));
    assert!(!unpacking.exists());

    let missing = svc.consent_view("nope").await.unwrap_err();
    assert_eq!(missing.message, "Plugin package not found: nope");
    pool.close().await;
    drop(pg);
}
