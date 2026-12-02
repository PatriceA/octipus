//! The vault side of the `data` tool group ([`octipus_tools::data`]):
//! `listConnections` (src/tools/data/index.ts) over `Vault.list`, and
//! `Vault.getForAgent` with its `canAccessByName` checks
//! (src/security/vault.ts). Reads go through the vault route's `getByName`,
//! so a read is counted and audited as Node counts and audits it.

use std::sync::Arc;

use octipus_security::vault::VaultKeys;
use octipus_tools::data::{CONNECTION_TAG, Connection, DataHost};
use sqlx::PgPool;

use crate::routes::vault::{get_by_name, infer_scope};

/// `getVault()` for the `data` group.
#[derive(Clone)]
pub struct VaultDataHost {
    db: PgPool,
    keys: Arc<VaultKeys>,
}

impl VaultDataHost {
    #[must_use]
    pub fn new(db: PgPool, keys: Arc<VaultKeys>) -> Self {
        Self { db, keys }
    }

    /// `canAccessByName(owner, name, { toolId: 'data', agentId })`.
    async fn can_access(&self, owner: &str, name: &str, agent: &str) -> Result<bool, String> {
        if owner == "system" && name == RESERVED {
            return Ok(false);
        }
        let ok: Option<bool> = sqlx::query_scalar(
            "SELECT coalesce(expires_at >= clock_timestamp(), true)
                AND (coalesce(cardinality(allowed_skills), 0) = 0 OR 'data' = ANY(allowed_skills))
                AND (coalesce(cardinality(allowed_agents), 0) = 0 OR ($4 <> '' AND $4 = ANY(allowed_agents)))
             FROM vault WHERE name = $1 AND user_id = $2 AND scope = $3::vault_scope AND is_active LIMIT 1",
        )
        .bind(name)
        .bind(owner)
        .bind(infer_scope(owner))
        .bind(agent)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        Ok(ok == Some(true))
    }
}

/// `RESERVED_SECRET_NAMES`: never listed, never readable here.
const RESERVED: &str = "federation.identity";

impl DataHost for VaultDataHost {
    async fn connections(
        &self,
        user_id: &str,
        workspace_id: Option<&str>,
    ) -> Result<Vec<Connection>, String> {
        // The user's rows (and the workspace's), then the system's; the
        // first of each name; `localeCompare` order (ICU root collation).
        let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
            r#"SELECT name, description, scope FROM (
                 SELECT DISTINCT ON (name) name, description, scope::text AS scope FROM (
                   SELECT name, description, scope, 0 AS ord FROM vault
                    WHERE user_id = $1 AND is_active AND $3 = ANY(tags)
                      AND (scope = $2::vault_scope
                           OR ($4::uuid IS NOT NULL AND scope = 'workspace' AND workspace_id = $4::uuid))
                      AND ($2 <> 'system' OR name <> $5)
                   UNION ALL
                   SELECT name, description, scope, 1 FROM vault
                    WHERE user_id = 'system' AND scope = 'system' AND is_active AND $3 = ANY(tags)
                      AND name <> $5
                 ) s ORDER BY name, ord
               ) d ORDER BY name COLLATE "und-x-icu""#,
        )
        .bind(user_id)
        .bind(infer_scope(user_id))
        .bind(CONNECTION_TAG)
        .bind(workspace_id)
        .bind(RESERVED)
        .fetch_all(&self.db)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(name, description, scope)| Connection {
                name,
                description,
                scope,
            })
            .collect())
    }

    async fn get_for_agent(
        &self,
        user_id: &str,
        agent_id: &str,
        name: &str,
    ) -> Result<Option<String>, String> {
        if !user_id.is_empty()
            && user_id != "system"
            && self.can_access(user_id, name, agent_id).await?
            && let Some(v) = get_by_name(&self.db, &self.keys, user_id, name)
                .await
                .map_err(|e| e.to_string())?
        {
            return Ok(Some(v));
        }
        if self.can_access("system", name, agent_id).await? {
            return get_by_name(&self.db, &self.keys, "system", name)
                .await
                .map_err(|e| e.to_string());
        }
        Ok(None)
    }
}
