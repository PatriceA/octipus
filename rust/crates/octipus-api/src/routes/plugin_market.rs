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
