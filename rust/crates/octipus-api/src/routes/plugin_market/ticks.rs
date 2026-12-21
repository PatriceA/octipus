//! The cron tick's marketplace work (src/plugins/packages/marketplace-updates.ts):
//! the daily update check, which notifies the admins once per new version
//! (`plugin_update_notices`), and the revocation catch-up with the hourly
//! freshness check. [`crate::plugin_ticks`] holds the per-process markers.

use std::sync::Arc;

use octipus_plugins::marketplace::{MARKETPLACE_REGISTRY, MarketplaceSettings};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::index::{list_updates, marketplace_freshness, notify_stale};
use super::trust::{Ctx, catch_up_revocations, notify_admins};
use crate::AppState;

async fn ctx(state: &Arc<AppState>) -> Result<Ctx, String> {
    let rt = state.plugins().await.map_err(|f| f.to_string())?;
    Ctx::new(Arc::clone(&rt.svc))
        .await
        .map_err(|e| e.to_string())
}

/// `notifyUpdates(updates)`: notify the admins of each update not notified
/// before (once per name and version, across instances). Returns how many
/// were new.
///
/// # Errors
/// A database failure.
pub(crate) async fn notify_updates(db: &PgPool, updates: &[Value]) -> Result<usize, sqlx::Error> {
    let mut sent = 0;
    for u in updates {
        let s = |k: &str| u[k].as_str().unwrap_or_default();
        let fresh: Option<String> = sqlx::query_scalar(
            "INSERT INTO plugin_update_notices (name, version) VALUES ($1, $2) ON CONFLICT DO NOTHING RETURNING name",
        )
        .bind(s("name"))
        .bind(s("latest"))
        .fetch_optional(db)
        .await?;
        if fresh.is_none() {
            continue;
        }
        sent += 1;
        let changes = match u["diff"]["changes"].as_array() {
            _ if u["diff"].is_null() => "its permissions are not listed".to_owned(),
            Some(c) if !c.is_empty() => c
                .iter()
                .map(|c| {
                    format!(
                        "{} {}",
                        c["change"].as_str().unwrap_or_default(),
                        c["text"].as_str().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
            _ => "it asks for nothing new".to_owned(),
        };
        let from = if s("registry") == MARKETPLACE_REGISTRY {
            "the Octipus marketplace"
        } else {
            s("registry")
        };
        notify_admins(
            db,
            "plugin_update",
            &format!("Plugin update: {} {}", s("name"), s("latest")),
            &format!(
                "{} {} is available from {from} (installed: {}). Permissions: {changes}. Upgrades are never automatic.",
                s("name"),
                s("latest"),
                s("installed")
            ),
            json!({
                "name": u["name"], "installed": u["installed"], "latest": u["latest"],
                "registry": u["registry"], "widened": u["diff"].get("widened").cloned().unwrap_or(Value::Null),
            }),
        )
        .await;
    }
    Ok(sent)
}

/// `notifyUpdates()` of `listUpdates()`.
///
/// # Errors
/// The runtime, a registry read or the database failing.
pub(crate) async fn update_check(state: &Arc<AppState>) -> Result<usize, String> {
    let ctx = ctx(state).await?;
    let updates = list_updates(&ctx).await.map_err(|e| e.to_string())?;
    notify_updates(&ctx.db, &updates)
        .await
        .map_err(|e| e.to_string())
}

/// `catchUpRevocations`, then (when `freshness`) `notifyStale` of a ready
/// marketplace's freshness at `now_ms`.
///
/// # Errors
/// The runtime or the database failing.
pub(crate) async fn revocation_tick(
    state: &Arc<AppState>,
    now_ms: i64,
    freshness: bool,
) -> Result<(), String> {
    let ctx = ctx(state).await?;
    catch_up_revocations(&ctx)
        .await
        .map_err(|e| e.to_string())?;
    if freshness && let MarketplaceSettings::Ready { url, .. } = &ctx.p.marketplace {
        let late = marketplace_freshness(&ctx.db, url, now_ms)
            .await
            .map_err(|e| e.to_string())?;
        notify_stale(&ctx.db, &late)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
