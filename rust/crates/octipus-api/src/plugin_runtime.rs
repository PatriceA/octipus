//! The plugin package runtime of this front: the package service
#![allow(dead_code)] // ponytail: used once the plugin routes mount (292b58ab); remove then
//! (`octipus_plugins::service`, P3r-a), the server registry
//! (`octipus_plugins::registry`, P3r-b) and the host API tokens (P3r-c),
//! built once per front on first use and shared by every plugin route
//! (`/api/plugin-packages/*`, `/api/plugin-host/*`, `/api/plugin-ui/*`,
//! `/api/plugins/{name}/…`).
//!
//! Node keeps all of this per process (install previews, host tokens, live
//! servers); with the Rust front as the only backend (D14) one instance per
//! front is the same.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use octipus_plugins::contributions::{BindFuture, ContributionBinder, Disposer};
use octipus_plugins::declarations::SandboxHost;
use octipus_plugins::registry::{PluginServers, RegistryConfig, RegistryHost};
use octipus_plugins::service::{PluginConfig, PluginPackageError, PluginPackages, PluginVault};
use octipus_plugins::trust::TrustedPublisher;
use octipus_plugins::wasm::Limits;
use octipus_security::vault::VaultKeyRow;
use octipus_tools::egress_proxy::ProxyOptions;
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool};

use crate::AppState;
use crate::pipeline::{Failure, Native};
use crate::routes::plugin_market::Trust;
use crate::routes::vault;

/// The package service as this front runs it.
pub(crate) type Service = PluginPackages<RegistryHost<Trust>, ApiVault>;

/// One front's plugin runtime.
pub(crate) struct PluginRuntime {
    pub(crate) svc: Arc<Service>,
    pub(crate) servers: Arc<PluginServers>,
}

/// `plugins.*` and `workspace.rootPath` as read when the runtime is built.
// ponytail: read once per front; Node re-reads getConfig() per call. Rebuild
// the runtime on a settings change if an operator edits plugins.* live.
fn plugin_config(
    native: &Native,
    service: &std::collections::HashMap<String, Value>,
) -> PluginConfig {
    let get = |k: &str| service.get(k);
    let root = get("workspace.rootPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("./workspace");
    let workspace_root = std::path::absolute(root).unwrap_or_else(|_| PathBuf::from(root));
    let publishers: Vec<TrustedPublisher> = get("plugins.trustedPublishers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let revoked_keys: Vec<String> = get("plugins.revokedKeys")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let env = native.settings().env();
    let home = env.get("HOME").cloned();
    PluginConfig {
        workspace_root,
        bundled_root: bundled_root(env.get("OCTIPUS_BUNDLED_PLUGINS").cloned()),
        require_signature: get("plugins.requireSignature").is_some_and(|v| v == &Value::Bool(true)),
        trusted_publishers: publishers,
        revoked_keys,
        sandbox: sandbox_host(get("plugins.sandbox").and_then(Value::as_str) == Some("off")),
        extensions_dir: home.map(|h| PathBuf::from(h).join(".octipus").join("extensions")),
    }
}

/// `bundledRoot()`: `<install>/plugins`. The install is the directory the
/// front runs in (as Node's `octipusRoot()` is the repository root), unless
/// `OCTIPUS_BUNDLED_PLUGINS` names it.
fn bundled_root(over: Option<String>) -> Option<PathBuf> {
    if let Some(dir) = over.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let dir = std::env::current_dir().ok()?.join("plugins");
    dir.is_dir().then_some(dir)
}

/// `pluginSandboxHost()`: the setting and the runner that works here.
pub(crate) fn sandbox_host(off: bool) -> SandboxHost {
    let detected = octipus_tools::shell::sandbox::detect_runner();
    SandboxHost {
        required: !off,
        runner: detected
            .as_ref()
            .map(|d| format!("{:?}", d.runner).to_lowercase()),
        unavailable: detected.is_none().then(|| {
            "no sandbox runner (bwrap or firejail on Linux, /usr/bin/sandbox-exec on macOS) was found".to_owned()
        }),
    }
}

/// `hostApiTarget()`: `api.host` (loopback when it is a wildcard) and `api.port`.
/// `API_PORT` is what this front listens on when `api.port` is not set.
fn host_api_target(
    service: &std::collections::HashMap<String, Value>,
    env_port: Option<&String>,
) -> Option<SocketAddr> {
    let port = service
        .get("api.port")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
        .or_else(|| env_port?.parse().ok())
        .and_then(|p| u16::try_from(p).ok())?;
    let host = service
        .get("api.host")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ip = match host {
        "" | "0.0.0.0" | "::" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        other => other.parse().ok()?,
    };
    Some(SocketAddr::new(ip, port))
}

impl AppState {
    /// The plugin runtime, built on first use (with its sync loop).
    pub(crate) async fn plugins(self: &Arc<Self>) -> Result<Arc<PluginRuntime>, Failure> {
        self.plugin_runtime
            .get_or_try_init(|| async {
                let native = self
                    .native
                    .as_ref()
                    .ok_or_else(|| Failure::internal("plugin route without a database"))?;
                let snapshot = native
                    .settings()
                    .current()
                    .await
                    .ok_or_else(|| Failure::internal("settings unavailable"))?;
                let cfg = plugin_config(native, &snapshot.service);
                let servers = Arc::new(
                    PluginServers::new(RegistryConfig {
                        host_api: host_api_target(
                            &snapshot.service,
                            native.settings().env().get("API_PORT"),
                        ),
                        launcher: std::env::current_exe().ok(),
                        socket_parent: Some(cfg.workspace_root.join("plugin-run")),
                        proxy: ProxyOptions {
                            decide: Arc::new(|_| None),
                            resolve: Arc::new(|name: String| {
                                Box::pin(octipus_models::ssrf::system_resolve(name))
                            }),
                            is_private: octipus_models::ssrf::is_private_ip,
                        },
                        limits: Limits::default(),
                        binder: Arc::new(ApiBinder {
                            db: native.db.clone(),
                        }),
                    })
                    .map_err(|e| Failure::internal(e.to_string()))?,
                );
                let svc = Arc::new(PluginPackages::new(
                    native.db.clone(),
                    cfg,
                    RegistryHost {
                        servers: Arc::clone(&servers),
                        trust: Trust::new(native.db.clone()),
                    },
                    ApiVault {
                        state: Arc::downgrade(self),
                    },
                ));
                spawn_sync(Arc::clone(&servers), Arc::clone(&svc));
                Ok(Arc::new(PluginRuntime { svc, servers }))
            })
            .await
            .cloned()
    }
}

/// One sync at start, then one after every change the service reports.
fn spawn_sync(servers: Arc<PluginServers>, svc: Arc<Service>) {
    tokio::spawn(async move {
        loop {
            if let Err(err) = servers.sync_with(&svc).await {
                tracing::warn!(%err, "plugin servers could not be synced");
            }
            servers.changed().await;
        }
    });
}

/// The vault's system rows, for package secrets (`getVault()` with owner `system`).
pub(crate) struct ApiVault {
    state: std::sync::Weak<AppState>,
}

fn vault_err(f: &Failure) -> PluginPackageError {
    PluginPackageError::new("internal", format!("{f:?}"))
}

impl ApiVault {
    async fn parts(
        &self,
    ) -> Result<(PgPool, Arc<octipus_security::vault::VaultKeys>), PluginPackageError> {
        let state = self
            .state
            .upgrade()
            .ok_or_else(|| PluginPackageError::new("internal", "front shut down"))?;
        let native = state
            .native
            .as_ref()
            .ok_or_else(|| PluginPackageError::new("internal", "no database"))?;
        let keys = native.vault_keys().await.map_err(|f| vault_err(&f))?;
        Ok((native.db.clone(), keys))
    }
}

impl PluginVault for ApiVault {
    async fn system_secret_names(&self) -> Result<Vec<String>, PluginPackageError> {
        let (db, _) = self.parts().await?;
        Ok(sqlx::query_scalar(
            "SELECT name FROM vault WHERE user_id = 'system' AND scope = 'system' AND is_active",
        )
        .fetch_all(&db)
        .await?)
    }

    async fn set_system_secret(
        &self,
        name: &str,
        value: &str,
        description: &str,
        tags: &[&str],
    ) -> Result<(), PluginPackageError> {
        let (db, keys) = self.parts().await?;
        let tags = || Some(tags.iter().map(|t| (*t).to_owned()).collect::<Vec<_>>());
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT id::text FROM vault
             WHERE name = $1 AND user_id = 'system' AND scope = 'system' AND is_active LIMIT 1",
        )
        .bind(name)
        .fetch_optional(&db)
        .await?;
        if let Some(id) = existing {
            let row = VaultKeyRow {
                scope: "system",
                user_id: "system",
                workspace_id: None,
            };
            let ct = if value.is_empty() {
                None
            } else {
                Some(vault::sealed(&keys, row, value, true).map_err(|f| vault_err(&f))?)
            };
            vault::update_row(
                &db,
                "system",
                &id,
                ct,
                Some(description),
                [tags(), None, None],
            )
            .await
            .map_err(|f| vault_err(&f))?;
            return Ok(());
        }
        let owner = vault::Owner {
            user: "system",
            scope: "system",
            workspace: None,
        };
        vault::store(
            &db,
            &keys,
            owner,
            name,
            value,
            "api_key",
            Some(description),
            [tags(), None, None],
        )
        .await
        .map_err(|f| vault_err(&f))?
        .map(|_| ())
        .ok_or_else(|| {
            PluginPackageError::new(
                "conflict",
                "A vault entry with this name already exists in this scope",
            )
        })
    }

    /// `vault.delete(id, 'system')` of every active system row of that name.
    async fn delete_system_secret(&self, name: &str) -> Result<(), PluginPackageError> {
        let (db, _) = self.parts().await?;
        let ids: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
            "UPDATE vault SET is_active = false, updated_at = {}
             WHERE name = $1 AND user_id = 'system' AND scope = 'system' AND is_active
             RETURNING id::text",
            vault::NOW_MS
        )))
        .bind(name)
        .fetch_all(&db)
        .await?;
        for id in ids {
            vault::audit(&db, "system", "credential_deleted", &id, None)
                .await
                .map_err(|f| vault_err(&f))?;
        }
        Ok(())
    }

    async fn system_secret(&self, name: &str) -> Result<Option<String>, PluginPackageError> {
        let (db, keys) = self.parts().await?;
        Ok(vault::get_by_name(&db, &keys, "system", name)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(?err, name, "Failed to retrieve system secret");
                None
            }))
    }
}

/// Where contributions bind on this front.
///
/// Roles bind only while the installer is an active admin
/// (`isAdminInDatabase`). Commands, schedules, events and context are refused
/// with a binding problem until the native command registry, scheduler, event
/// bus and turn context take them (owner: the N1 all-native item, see
/// docs/handoffs/292b58ab.md); the package card shows the problem.
struct ApiBinder {
    db: PgPool,
}

const NOT_BOUND: &str = "Plugin contributions of this kind are not bound on this server yet";

impl ContributionBinder for ApiBinder {
    fn bind_command<'a>(
        &'a self,
        _pkg: &'a str,
        _decl: &'a Value,
    ) -> BindFuture<'a, Result<Disposer, String>> {
        Box::pin(async { Err(NOT_BOUND.to_owned()) })
    }

    fn bind_schedule(&self, pkg: &str, _decl: &Value, _installed_by: Option<&str>) -> Disposer {
        tracing::warn!(pkg, "{NOT_BOUND}: schedule");
        Box::new(|| {})
    }

    fn bind_event<'a>(
        &'a self,
        _pkg: &'a str,
        _decl: &'a Value,
    ) -> BindFuture<'a, Result<Disposer, String>> {
        Box::pin(async { Err(NOT_BOUND.to_owned()) })
    }

    fn bind_context(&self, pkg: &str, _decl: &Value) -> Disposer {
        tracing::warn!(pkg, "{NOT_BOUND}: context");
        Box::new(|| {})
    }

    fn bind_role<'a>(
        &'a self,
        _pkg: &'a str,
        _decl: &'a Value,
        _prompt: &'a str,
    ) -> BindFuture<'a, Result<Disposer, String>> {
        Box::pin(async { Err(NOT_BOUND.to_owned()) })
    }

    fn is_active_admin<'a>(&'a self, user_id: &'a str) -> BindFuture<'a, bool> {
        Box::pin(async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM users WHERE id::text = $1 AND is_active AND is_admin)",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await
            .unwrap_or(false)
        })
    }
}
