//! Marketplace, registries, revocations, listing pins, updates, previews
//! and consent of plugin packages (P3r-d `cc323130`, absorbed by 292b58ab):
//! src/plugins/packages/{marketplace*,index-v2,registry-*,revocations,listing-pins,consent}.ts.

use octipus_plugins::service::HostState;
use sqlx::PgPool;

/// The marketplace's trust as the package service sees it: signing keys
/// accepted from keys.json, revocations in force, contribution last runs.
pub(crate) struct Trust {
    #[allow(dead_code)] // read once the marketplace port lands in this module
    db: PgPool,
}

impl Trust {
    pub(crate) const fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl HostState for Trust {}

/// A registry install request (`RegistryInstallRequest`).
#[allow(dead_code)] // placeholder until the marketplace port of this module
#[allow(clippy::struct_excessive_bools)] // Node's option flags
pub(crate) struct RegistryInstall {
    pub(crate) registry: String,
    pub(crate) name: String,
    pub(crate) version: Option<String>,
    pub(crate) upgrade: bool,
    pub(crate) allow_signer_change: bool,
    pub(crate) allow_downgrade: bool,
    pub(crate) allow_source_change: bool,
    pub(crate) allow_incompatible: bool,
    pub(crate) keep_store_data: bool,
}

/// `installFromRegistry` (lands with the marketplace port of this module).
#[allow(clippy::unused_async, dead_code)]
pub(crate) async fn install_from_registry(
    _rt: &crate::plugin_runtime::PluginRuntime,
    _actor: &str,
    req: &RegistryInstall,
) -> Result<serde_json::Value, octipus_plugins::service::PluginPackageError> {
    Err(octipus_plugins::service::PluginPackageError::new(
        "not_found",
        format!(
            "No registry named {}",
            serde_json::Value::from(req.registry.as_str())
        ),
    ))
}
