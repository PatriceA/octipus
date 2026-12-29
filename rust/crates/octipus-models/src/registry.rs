//! The database side of the model layer, ported from
//! `src/models/model-registry.ts` (row lookups), `cost-tracker.ts` (pricing
//! row query, `cost_log` insert, usage aggregates), `model-key.ts` (whose
//! key a row runs on), the providers' install key order (`getApiKey`) and
//! `capability-detect.ts` (`detectCapabilitiesForUndetectedRows`).
//!
//! Reads go to the database every time. Node keeps rows for 5 minutes and
//! usage stats for 1 minute in the shared `kv_store`; Rust does not read that
//! cache, it only deletes Node's row keys after its own writes, so Node never
//! serves a row Rust changed from its cache.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{PoisonError, RwLock};

use serde::Serialize;
use serde_json::{Map, Value};
// Every dynamic statement below is built from constant fragments; values
// are bound.
use sqlx::{AssertSqlSafe, PgPool, Row, postgres::PgRow};

use crate::cost::{CostEntry, PricingModel, UsageOptions, cost_entry, pick_pricing_model};

/// The `ext/` namespace of extension-registered rows (`EXTENSION_MODEL_PREFIX`).
pub const EXTENSION_MODEL_PREFIX: &str = "ext/";

/// `isExtensionModelName`.
#[must_use]
pub fn is_extension_model_name(name: &str) -> bool {
    name.starts_with(EXTENSION_MODEL_PREFIX)
}

/// The provider of a row that a plugin serves
/// (`docs/PLUGIN-PACKAGES.md#model-providers`). Such a row answers only where
/// an admin binds it: as a lane's primary model or its executor. Every lookup
/// here that chooses a model by name, by default or from a list leaves it
/// out; [`ModelRegistry::get_model_for_topic`] and
/// [`ModelRegistry::get_bound_plugin_model`] are the ways to it.
pub const PLUGIN_PROVIDER: &str = "plugin";

/// The `plugin/` namespace of those rows.
pub const PLUGIN_MODEL_PREFIX: &str = "plugin/";

/// The row name (and model id) of `model` of the package `package`.
#[must_use]
pub fn plugin_model_name(package: &str, model: &str) -> String {
    format!("{PLUGIN_MODEL_PREFIX}{package}/{model}")
}

/// Whether `name` is in the `plugin/` namespace.
#[must_use]
pub fn is_plugin_model_name(name: &str) -> bool {
    name.starts_with(PLUGIN_MODEL_PREFIX)
}

/// The condition that leaves plugin rows out of a lookup.
const NOT_PLUGIN: &str = "provider <> 'plugin'";

/// One model a package's manifest declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginModel {
    /// The declared provider it belongs to.
    pub provider: String,
    /// The model's own id, as the plugin gets it.
    pub id: String,
    pub context_window: i32,
    pub max_tokens: i32,
    pub supports_tools: bool,
    /// The highest protection level the package may receive.
    pub max_protection: u8,
}

/// An installed package's declared models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginModels {
    pub package: String,
    pub enabled: bool,
    pub models: Vec<PluginModel>,
}

/// One `model_config` row.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[allow(clippy::struct_excessive_bools)] // the table's columns
#[serde(rename_all = "camelCase")]
pub struct ModelConfigRow {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub model_id: String,
    pub endpoint: Option<String>,
    pub api_key_ref: Option<String>,
    pub org_id: Option<String>,
    pub owner_user_id: Option<String>,
    pub max_tokens: i32,
    pub context_window: i32,
    pub supports_vision: bool,
    pub supports_audio_input: bool,
    pub supports_tools: bool,
    pub supports_streaming: bool,
    pub default_temperature: Option<f64>,
    pub default_top_p: Option<f64>,
    pub default_max_tokens: Option<i32>,
    pub topics: Option<Vec<String>>,
    pub priority: i32,
    pub topic_roles: Value,
    pub cost_per_input_token: f64,
    pub cost_per_output_token: f64,
    pub is_enabled: bool,
    pub is_default: bool,
    pub metadata: Value,
    /// Not a column: the workspace of the conversation set this model
    /// ([`crate::workspace`]), which the page shows with the run.
    #[serde(skip)]
    pub from_workspace: bool,
}

impl ModelConfigRow {
    /// Who pays for a background job on this row: the install, unless it is
    /// somebody's own model.
    #[must_use]
    pub const fn job_funding(&self) -> crate::Funding {
        if self.owner_user_id.is_some() {
            crate::Funding::Own
        } else {
            crate::Funding::Install
        }
    }

    /// The columns pricing reads.
    #[must_use]
    pub fn pricing(&self) -> PricingModel {
        PricingModel {
            name: self.name.clone(),
            provider: self.provider.clone(),
            cost_per_input_token: self.cost_per_input_token,
            cost_per_output_token: self.cost_per_output_token,
            metadata: self.metadata.clone(),
        }
    }

    /// `isPersonalModel`.
    #[must_use]
    pub const fn is_personal(&self) -> bool {
        self.owner_user_id.is_some()
    }

    fn from_row(r: &PgRow) -> Result<Self, sqlx::Error> {
        let json = |col: &str| -> Result<Value, sqlx::Error> {
            let text: Option<String> = r.try_get(col)?;
            text.map_or(Ok(Value::Null), |t| {
                serde_json::from_str(&t).map_err(|e| sqlx::Error::Decode(Box::new(e)))
            })
        };
        Ok(Self {
            id: r.try_get("id")?,
            name: r.try_get("name")?,
            provider: r.try_get("provider")?,
            model_id: r.try_get("model_id")?,
            endpoint: r.try_get("endpoint")?,
            api_key_ref: r.try_get("api_key_ref")?,
            org_id: r.try_get("org_id")?,
            owner_user_id: r.try_get("owner_user_id")?,
            max_tokens: r.try_get("max_tokens")?,
            context_window: r.try_get("context_window")?,
            supports_vision: r.try_get("supports_vision")?,
            supports_audio_input: r.try_get("supports_audio_input")?,
            supports_tools: r.try_get("supports_tools")?,
            supports_streaming: r.try_get("supports_streaming")?,
            default_temperature: r
                .try_get::<Option<f32>, _>("default_temperature")?
                .map(real),
            default_top_p: r.try_get::<Option<f32>, _>("default_top_p")?.map(real),
            default_max_tokens: r.try_get("default_max_tokens")?,
            topics: r.try_get("topics")?,
            priority: r.try_get("priority")?,
            topic_roles: json("topic_roles")?,
            cost_per_input_token: real(r.try_get("cost_per_input_token")?),
            cost_per_output_token: real(r.try_get("cost_per_output_token")?),
            is_enabled: r.try_get("is_enabled")?,
            is_default: r.try_get("is_default")?,
            metadata: json("metadata")?,
            from_workspace: false,
        })
    }
}

/// `/^[\da-f]{8}(-[\da-f]{4}){3}-[\da-f]{12}$/i`.
pub(crate) fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// A `real` column as Node reads it: postgres.js parses the float4's
/// shortest decimal text (`0.4`), not its exact binary value (`0.4000000059…`).
fn real(v: f32) -> f64 {
    v.to_string().parse().unwrap_or_else(|_| f64::from(v))
}

/// Every `model_config` column, uuids and JSON as text.
const COLS: &str = "id::text AS id, name, provider, model_id, endpoint, api_key_ref,
    org_id::text AS org_id, owner_user_id::text AS owner_user_id, max_tokens, context_window,
    supports_vision, supports_audio_input, supports_tools, supports_streaming,
    default_temperature, default_top_p, default_max_tokens, topics, priority,
    topic_roles::text AS topic_roles, cost_per_input_token, cost_per_output_token,
    is_enabled, is_default, metadata::text AS metadata";

/// `ModelRegistry` and `CostTracker` over one pool, with the in-memory
/// extension rows (`extension-models.ts`).
#[derive(Debug)]
pub struct ModelRegistry {
    db: PgPool,
    extensions: RwLock<HashMap<String, ModelConfigRow>>,
}

impl ModelRegistry {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            extensions: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) const fn db(&self) -> &PgPool {
        &self.db
    }

    /// Register an extension row under its `ext/` name (also its model id).
    pub fn register_extension(&self, row: ModelConfigRow) {
        self.extensions
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(row.name.clone(), row);
    }

    /// `getExtensionModel`.
    #[must_use]
    pub fn extension(&self, name: &str) -> Option<ModelConfigRow> {
        self.extensions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    async fn one(
        &self,
        filter: &str,
        binds: &[&str],
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        Ok(self.many(&format!("{filter} LIMIT 1"), binds).await?.pop())
    }

    async fn many(&self, filter: &str, binds: &[&str]) -> Result<Vec<ModelConfigRow>, sqlx::Error> {
        let sql = format!("SELECT {COLS} FROM model_config WHERE {filter}");
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for b in binds {
            q = q.bind(*b);
        }
        q.fetch_all(&self.db)
            .await?
            .iter()
            .map(ModelConfigRow::from_row)
            .collect()
    }

    /// `getModel(name)`: the enabled row with that name (any owner).
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_model(&self, name: &str) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        if is_extension_model_name(name) {
            return Ok(self.extension(name));
        }
        self.one(
            &format!("name = $1 AND is_enabled AND {NOT_PLUGIN}"),
            &[name],
        )
        .await
    }

    /// `getModelAnyState(name)`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_model_any_state(
        &self,
        name: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        if is_extension_model_name(name) {
            return Ok(self.extension(name));
        }
        self.one("name = $1", &[name]).await
    }

    /// `getModelByModelId(modelId, { userId })`: an enabled install row, else
    /// (with a user) that user's own enabled row first by name.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_model_by_model_id(
        &self,
        model_id: &str,
        user_id: Option<&str>,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        if is_extension_model_name(model_id) {
            return Ok(self.extension(model_id));
        }
        let install = self
            .one(
                &format!("model_id = $1 AND is_enabled AND owner_user_id IS NULL AND {NOT_PLUGIN}"),
                &[model_id],
            )
            .await?;
        match (install, user_id) {
            (Some(row), _) => Ok(Some(row)),
            (None, None) => Ok(None),
            (None, Some(user)) => {
                self.one(
                    "model_id = $1 AND is_enabled AND owner_user_id = $2::uuid ORDER BY name",
                    &[model_id, user],
                )
                .await
            }
        }
    }

    /// `getDefaultModel()`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_default_model(&self) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        self.one(
            &format!("is_default AND is_enabled AND owner_user_id IS NULL AND {NOT_PLUGIN}"),
            &[],
        )
        .await
    }

    /// `getModelForTopic(topic)` for an already canonical topic: the
    /// `primary` role, else the legacy `topics` array by priority. No default.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_model_for_topic(
        &self,
        topic: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        if let Some(row) = self
            .one(
                "is_enabled AND owner_user_id IS NULL AND topic_roles->>$1 = 'primary'",
                &[topic],
            )
            .await?
        {
            return Ok(Some(row));
        }
        // A plugin row is bound by its topic role only, never by a tag.
        self.one(
            &format!(
                "is_enabled AND owner_user_id IS NULL AND {NOT_PLUGIN} AND $1 = ANY(topics)
                 ORDER BY priority DESC"
            ),
            &[topic],
        )
        .await
    }

    /// `getBackupModelForTopic(topic)` for an already canonical topic.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_backup_model_for_topic(
        &self,
        topic: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        // Never a plugin row: a backup answers without anyone choosing it.
        self.one(
            &format!(
                "is_enabled AND owner_user_id IS NULL AND {NOT_PLUGIN}
                 AND topic_roles->>$1 = 'backup'"
            ),
            &[topic],
        )
        .await
    }

    /// `getUserBinding(userId, topic)` for an already canonical topic.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_user_binding(
        &self,
        user_id: &str,
        topic: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        self.one(
            "name = (SELECT b.model_name FROM user_model_bindings b
                     WHERE b.user_id = $1::uuid AND b.topic = $2)
             AND owner_user_id = $1::uuid AND is_enabled",
            &[user_id, topic],
        )
        .await
    }

    /// `getAllModels()`: enabled install rows by priority, then name. Not the
    /// plugin rows: callers take any of these.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_all_models(&self) -> Result<Vec<ModelConfigRow>, sqlx::Error> {
        self.many(
            &format!(
                "is_enabled AND owner_user_id IS NULL AND {NOT_PLUGIN}
                 ORDER BY priority DESC, name"
            ),
            &[],
        )
        .await
    }

    /// The enabled plugin row `name`, when an admin has bound it: as some
    /// lane's primary model or as a lane's executor.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_bound_plugin_model(
        &self,
        name: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        self.one(
            "name = $1 AND provider = 'plugin' AND is_enabled AND owner_user_id IS NULL AND (
                 EXISTS (SELECT 1 FROM jsonb_each_text(
                     CASE WHEN jsonb_typeof(topic_roles) = 'object' THEN topic_roles
                          ELSE '{}'::jsonb END) AS r WHERE r.value = 'primary')
                 OR EXISTS (SELECT 1 FROM topics_config c
                            WHERE c.executor_model = model_config.name))",
            &[name],
        )
        .await
    }

    /// Make the plugin rows match the installed packages: a row for every
    /// declared model of an enabled package (unbound, never the default), the
    /// rows of a disabled one kept as they are, every other plugin row gone.
    /// Returns whether anything changed.
    ///
    /// # Errors
    /// Database failure.
    pub async fn reconcile_plugin_models(
        &self,
        packages: &[PluginModels],
    ) -> Result<bool, sqlx::Error> {
        let declared: Vec<String> = packages
            .iter()
            .flat_map(|p| {
                p.models
                    .iter()
                    .map(|m| plugin_model_name(&p.package, &m.id))
            })
            .collect();
        let gone: Vec<(String,)> = sqlx::query_as(
            "DELETE FROM model_config WHERE provider = 'plugin' AND NOT (name = ANY($1))
             RETURNING name",
        )
        .bind(&declared)
        .fetch_all(&self.db)
        .await?;
        let mut changed = !gone.is_empty();
        for (name,) in &gone {
            self.invalidate_node_cache(name, name).await?;
        }
        // A lane's executor names its row. One whose row is gone must not come
        // back with a later package, or version, that takes the name.
        let unbound = sqlx::query(
            "UPDATE topics_config SET executor_model = NULL, updated_at = now()
             WHERE executor_model LIKE 'plugin/%' AND NOT EXISTS (
                 SELECT 1 FROM model_config m WHERE m.name = topics_config.executor_model)",
        )
        .execute(&self.db)
        .await?;
        changed |= unbound.rows_affected() > 0;
        for p in packages.iter().filter(|p| p.enabled) {
            for m in &p.models {
                let name = plugin_model_name(&p.package, &m.id);
                let metadata = serde_json::json!({
                    "plugin": {
                        "package": p.package,
                        "provider": m.provider,
                        "model": m.id,
                        "maxProtection": m.max_protection,
                    },
                    // Nothing to detect: the manifest says what it can do.
                    "capabilitiesDetectedAt": "manifest",
                });
                let written = sqlx::query(
                    "INSERT INTO model_config (name, provider, model_id, context_window,
                        max_tokens, default_max_tokens, supports_vision, supports_tools,
                        supports_streaming, metadata)
                     VALUES ($1, 'plugin', $1, $2, $3, LEAST($3, 16384), false, $4, false,
                        $5::jsonb)
                     ON CONFLICT (name) DO UPDATE SET
                        context_window = excluded.context_window,
                        max_tokens = excluded.max_tokens,
                        default_max_tokens = excluded.default_max_tokens,
                        supports_tools = excluded.supports_tools,
                        metadata = excluded.metadata,
                        updated_at = now()
                     WHERE model_config.provider = 'plugin' AND (
                        model_config.context_window, model_config.max_tokens,
                        model_config.supports_tools, model_config.metadata)
                        IS DISTINCT FROM (excluded.context_window, excluded.max_tokens,
                        excluded.supports_tools, excluded.metadata)",
                )
                .bind(&name)
                .bind(m.context_window)
                .bind(m.max_tokens)
                .bind(m.supports_tools)
                .bind(metadata.to_string())
                .execute(&self.db)
                .await?;
                if written.rows_affected() > 0 {
                    changed = true;
                    self.invalidate_node_cache(&name, &name).await?;
                }
            }
        }
        Ok(changed)
    }

    /// `getAllModelsIncludeDisabled()`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_all_models_include_disabled(
        &self,
    ) -> Result<Vec<ModelConfigRow>, sqlx::Error> {
        self.many(
            "owner_user_id IS NULL ORDER BY is_enabled DESC, priority DESC, name",
            &[],
        )
        .await
    }

    /// `getPersonalModels(userId)`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_personal_models(
        &self,
        user_id: &str,
    ) -> Result<Vec<ModelConfigRow>, sqlx::Error> {
        self.many("owner_user_id = $1::uuid ORDER BY name", &[user_id])
            .await
    }

    /// `getModelsForUser(userId)`: every row `user` may pick — install rows
    /// system-wide or in one of their orgs, and their own — enabled first, by
    /// priority, then name; extension rows after them by name. Only their own
    /// rows when the install's models are not for them.
    ///
    /// # Errors
    /// Database failure (also a `user` that is not a uuid, as in Node).
    pub async fn get_models_for_user(
        &self,
        user: &str,
    ) -> Result<Vec<ModelConfigRow>, sqlx::Error> {
        if !self.may_use_install_models(Some(user)).await? {
            return self.get_personal_models(user).await;
        }
        let mut rows = self
            .many(
                &format!(
                    "{NOT_PLUGIN} AND ((owner_user_id IS NULL AND (org_id IS NULL OR org_id IN
                        (SELECT org_id FROM org_members WHERE user_id = $1::uuid)))
                     OR owner_user_id = $1::uuid)
                     ORDER BY is_enabled DESC, priority DESC, name"
                ),
                &[user],
            )
            .await?;
        // ponytail: byte order where Node uses `localeCompare`; differs only for mixed-case extension names.
        let mut ext: Vec<_> = self
            .extensions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        ext.sort_by(|a, b| a.name.cmp(&b.name));
        rows.extend(ext);
        Ok(rows)
    }

    /// `getModelVisibleTo(name, userId)`: the row named `name` (any state)
    /// when `user` may see it.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_model_visible_to(
        &self,
        name: &str,
        user: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        let row = if is_extension_model_name(name) {
            self.extension(name)
        } else {
            self.one(&format!("name = $1 AND {NOT_PLUGIN}"), &[name])
                .await?
        };
        match row {
            Some(r) if self.is_visible_to(&r, user).await? => Ok(Some(r)),
            _ => Ok(None),
        }
    }

    /// `getModelByModelIdVisibleTo(modelId, userId)`: install rows first,
    /// enabled first, then by name.
    ///
    /// # Errors
    /// Database failure (also a `user` that is not a uuid, as in Node).
    pub async fn get_model_by_model_id_visible_to(
        &self,
        model_id: &str,
        user: &str,
    ) -> Result<Option<ModelConfigRow>, sqlx::Error> {
        if is_extension_model_name(model_id) {
            return self.get_model_visible_to(model_id, user).await;
        }
        let rows = self
            .many(
                &format!(
                    "model_id = $1 AND (owner_user_id IS NULL OR owner_user_id = $2::uuid)
                     AND {NOT_PLUGIN}
                     ORDER BY owner_user_id IS NOT NULL, is_enabled DESC, name"
                ),
                &[model_id, user],
            )
            .await?;
        for row in rows {
            if self.is_visible_to(&row, user).await? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    async fn is_visible_to(&self, row: &ModelConfigRow, user: &str) -> Result<bool, sqlx::Error> {
        if let Some(owner) = &row.owner_user_id {
            return Ok(owner == user);
        }
        if !self.may_use_install_models(Some(user)).await? {
            return Ok(false);
        }
        let Some(org) = &row.org_id else {
            return Ok(true);
        };
        if user == "system" {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM org_members WHERE user_id = $1::uuid AND org_id::text = $2)",
        )
        .bind(user)
        .bind(org)
        .fetch_one(&self.db)
        .await
    }

    /// `mayUseInstallModels(userId)`: system jobs may; otherwise an active
    /// local account that is an admin or has `install_models`. Fails closed
    /// on a missing or non-uuid id. Uncached (Node caches 15 s).
    ///
    /// # Errors
    /// Database failure.
    pub async fn may_use_install_models(&self, user: Option<&str>) -> Result<bool, sqlx::Error> {
        let Some(user) = user else { return Ok(false) };
        if user == "system" {
            return Ok(true);
        }
        if !is_uuid(user) {
            return Ok(false);
        }
        sqlx::query_scalar(
            "SELECT COALESCE((SELECT is_active AND kind = 'local' AND (is_admin OR install_models)
                              FROM users WHERE id = $1::uuid), false)",
        )
        .bind(user)
        .fetch_one(&self.db)
        .await
    }

    /// `getModelsByProvider(provider)`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_models_by_provider(
        &self,
        provider: &str,
    ) -> Result<Vec<ModelConfigRow>, sqlx::Error> {
        self.many(
            &format!(
                "provider = $1 AND is_enabled AND owner_user_id IS NULL AND {NOT_PLUGIN}
                 ORDER BY priority DESC"
            ),
            &[provider],
        )
        .await
    }

    /// `isRegistered(nameOrId, userId)`: an install row or one of the user's own.
    ///
    /// # Errors
    /// Database failure.
    pub async fn is_registered(
        &self,
        name_or_id: &str,
        user_id: &str,
    ) -> Result<bool, sqlx::Error> {
        if is_extension_model_name(name_or_id) {
            return Ok(self.extension(name_or_id).is_some());
        }
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM model_config WHERE (name = $1 OR model_id = $1)
             AND (owner_user_id IS NULL OR owner_user_id = $2::uuid))",
        )
        .bind(name_or_id)
        .bind(user_id)
        .fetch_one(&self.db)
        .await
    }

    /// `isPersonalModelName(name)`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn is_personal_model_name(&self, name: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM model_config WHERE name = $1 AND owner_user_id IS NOT NULL)",
        )
        .bind(name)
        .fetch_one(&self.db)
        .await
    }

    /// Node's cache keys for a row (`invalidateCache`), deleted after a Rust
    /// write so Node re-reads it: the row by name and model id, the default
    /// and every topic key (a cached topic row carries the changed flags).
    /// Node's in-process `notifyCapabilitiesChanged` has no cross-process
    /// equivalent yet.
    ///
    /// # Errors
    /// A `kv_store` delete failing.
    pub async fn invalidate_node_cache(
        &self,
        name: &str,
        model_id: &str,
    ) -> Result<(), sqlx::Error> {
        for key in [
            format!("model:{name}"),
            format!("model:mid:{model_id}"),
            "model:default".to_owned(),
        ] {
            octipus_db::kv::delete(&self.db, &key).await?;
        }
        sqlx::query("DELETE FROM kv_store WHERE key LIKE 'model:topic:%'")
            .execute(&self.db)
            .await?;
        Ok(())
    }

    // ── CostTracker ─────────────────────────────────────────────────────

    /// `CostTracker.pricingModel(name, provider, lookupByModelId)`: the row
    /// named exactly `name`, else the only matching row (install rows by
    /// model id), else the extension row of that name.
    ///
    /// # Errors
    /// Database failure.
    pub async fn pricing_model(
        &self,
        name: &str,
        provider: Option<&str>,
        lookup_by_model_id: bool,
    ) -> Result<Option<PricingModel>, sqlx::Error> {
        let by_id = "(model_id = $1 AND owner_user_id IS NULL)";
        let filter = if lookup_by_model_id {
            by_id.to_owned()
        } else {
            format!("(name = $1 OR {by_id})")
        };
        let rows = match provider {
            Some(p) => {
                self.many(&format!("{filter} AND provider = $2"), &[name, p])
                    .await?
            }
            None => self.many(&filter, &[name]).await?,
        };
        let several = rows.len() > 1;
        let pick = pick_pricing_model(
            rows.iter().map(ModelConfigRow::pricing).collect(),
            name,
            lookup_by_model_id,
        );
        if pick.is_some() || several {
            return Ok(pick);
        }
        Ok(self
            .extension(name)
            .filter(|e| provider.is_none_or(|p| e.provider == p))
            .map(|e| e.pricing()))
    }

    /// `logUsageWithCost` (with `provider` / `lookupByModelId` as Node's
    /// options): prices the call, inserts its `cost_log` row and returns the
    /// row's id with the values inserted.
    ///
    /// # Errors
    /// Database failure.
    pub async fn log_usage_with_cost(
        &self,
        call: &UsageCall<'_>,
        options: UsageOptions,
    ) -> Result<(String, CostEntry), sqlx::Error> {
        let pricing = self
            .pricing_model(call.model_name, call.provider, call.lookup_by_model_id)
            .await?;
        let entry = cost_entry(
            call.user_id,
            call.model_name,
            call.input_tokens,
            call.output_tokens,
            pricing.as_ref(),
            options,
        );
        let id = self.log_usage(&entry).await?;
        Ok((id, entry))
    }

    /// `logUsage(entry)`: one `cost_log` insert. `total_cost` goes in as the
    /// JavaScript number text, so `real` rounds it as it rounds Node's.
    ///
    /// # Errors
    /// Database failure.
    pub async fn log_usage(&self, e: &CostEntry) -> Result<String, sqlx::Error> {
        let int = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let funding = match e.funding {
            crate::Funding::Own => "own",
            crate::Funding::Sponsor => "sponsor",
            crate::Funding::Install => "install",
        };
        sqlx::query_scalar(
            "INSERT INTO cost_log (user_id, session_id, agent_id, model_name, input_tokens,
                output_tokens, cached_input_tokens, cache_creation_tokens, total_cost,
                request_type, metadata, workspace_id, funding)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9::real, $10, $11::jsonb,
                $12::uuid, $13)
             RETURNING id::text",
        )
        .bind(&e.user_id)
        .bind(&e.session_id)
        .bind(&e.agent_id)
        .bind(&e.model_name)
        .bind(int(e.input_tokens))
        .bind(int(e.output_tokens))
        .bind(int(e.cached_input_tokens))
        .bind(int(e.cache_creation_tokens))
        .bind(crate::js::number_to_string(e.total_cost))
        .bind(&e.request_type)
        .bind(crate::js::stringify(&Value::Object(e.metadata.clone())))
        .bind(&e.workspace_id)
        .bind(funding)
        .fetch_one(&self.db)
        .await
    }

    async fn stats(&self, filter: &str, binds: &[&str]) -> Result<UsageStats, sqlx::Error> {
        let sql = format!("SELECT {STATS} FROM cost_log WHERE {filter}");
        let mut q = sqlx::query(AssertSqlSafe(sql));
        for b in binds {
            q = q.bind(*b);
        }
        UsageStats::from_row(&q.fetch_one(&self.db).await?)
    }

    /// `getUserStats(userId, since)`; `since` is an ISO timestamp.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_user_stats(
        &self,
        user_id: &str,
        since: Option<&str>,
    ) -> Result<UsageStats, sqlx::Error> {
        match since {
            Some(s) => {
                self.stats(
                    "user_id = $1::uuid AND created_at >= $2::timestamptz",
                    &[user_id, s],
                )
                .await
            }
            None => self.stats("user_id = $1::uuid", &[user_id]).await,
        }
    }

    /// `getSessionStats(sessionId)`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_session_stats(&self, session_id: &str) -> Result<UsageStats, sqlx::Error> {
        self.stats("session_id = $1::uuid", &[session_id]).await
    }

    /// `getGlobalStats(since)`.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_global_stats(&self, since: Option<&str>) -> Result<UsageStats, sqlx::Error> {
        match since {
            Some(s) => self.stats("created_at >= $1::timestamptz", &[s]).await,
            None => self.stats("TRUE", &[]).await,
        }
    }

    /// `getUserStatsByModel(userId, since)`, by total cost descending.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_user_stats_by_model(
        &self,
        user_id: &str,
        since: Option<&str>,
    ) -> Result<Vec<ModelUsageStats>, sqlx::Error> {
        let sql = format!(
            "SELECT model_name, {STATS} FROM cost_log
             WHERE user_id = $1::uuid AND ($2::timestamptz IS NULL OR created_at >= $2::timestamptz)
             GROUP BY model_name ORDER BY SUM(total_cost) DESC"
        );
        sqlx::query(AssertSqlSafe(sql))
            .bind(user_id)
            .bind(since)
            .fetch_all(&self.db)
            .await?
            .iter()
            .map(|r| {
                Ok(ModelUsageStats {
                    model_name: r.try_get("model_name")?,
                    stats: UsageStats::from_row(r)?,
                })
            })
            .collect()
    }

    /// `getDailyUsage(userId, days)`: since `days` calendar days ago in the
    /// process's local time (`Date.setDate`), per database date.
    ///
    /// # Errors
    /// Database failure.
    pub async fn get_daily_usage(
        &self,
        user_id: &str,
        days: u32,
    ) -> Result<Vec<DailyUsage>, sqlx::Error> {
        let now = chrono::Local::now();
        let since = now
            .checked_sub_days(chrono::Days::new(u64::from(days)))
            .unwrap_or(now)
            .to_rfc3339();
        sqlx::query(
            "SELECT DATE(created_at)::text AS date,
                COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                COALESCE(SUM(total_cost), 0)::float AS cost,
                COUNT(*)::bigint AS requests
             FROM cost_log WHERE user_id = $1::uuid AND created_at >= $2::timestamptz
             GROUP BY DATE(created_at) ORDER BY DATE(created_at)",
        )
        .bind(user_id)
        .bind(since)
        .fetch_all(&self.db)
        .await?
        .iter()
        .map(|r| {
            Ok(DailyUsage {
                date: r.try_get("date")?,
                input_tokens: r.try_get("input_tokens")?,
                output_tokens: r.try_get("output_tokens")?,
                cost: r.try_get("cost")?,
                requests: r.try_get("requests")?,
            })
        })
        .collect()
    }

    // ── capability-detect.ts ────────────────────────────────────────────

    /// `detectCapabilitiesForUndetectedRows()`: for each install row not yet
    /// stamped `capabilitiesDetectedAt`, ask `detect` (Node's `detectInputs`);
    /// on an authoritative answer re-read the row, turn on the flags it now
    /// reads and stamp it. Returns how many rows gained a flag.
    ///
    /// # Errors
    /// Database failure.
    pub async fn detect_capabilities_for_undetected_rows<F, Fut>(
        &self,
        detect: F,
    ) -> Result<usize, sqlx::Error>
    where
        F: Fn(ModelConfigRow) -> Fut,
        Fut: Future<Output = Option<crate::Detection>>,
    {
        let mut changed = 0;
        for listed in self.get_all_models_include_disabled().await? {
            if detected(&listed.metadata) {
                continue;
            }
            let Some(detection) = detect(listed.clone()).await else {
                continue;
            };
            // Re-read right before the write: an edit made meanwhile is kept.
            let Some(row) = self.get_model(&listed.name).await? else {
                continue;
            };
            if detected(&row.metadata) {
                continue;
            }
            let (vision, audio) = crate::upgrade_flags(
                row.supports_vision,
                row.supports_audio_input,
                Some(detection.inputs),
            );
            let (vision, audio) = (vision.is_some(), audio.is_some());
            let mut metadata = match row.metadata {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            metadata.insert(
                "capabilitiesDetectedAt".into(),
                Value::String(
                    chrono::Utc::now()
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string(),
                ),
            );
            sqlx::query(
                "UPDATE model_config SET supports_vision = supports_vision OR $2,
                    supports_audio_input = supports_audio_input OR $3,
                    metadata = $4::jsonb, updated_at = now()
                 WHERE name = $1",
            )
            .bind(&row.name)
            .bind(vision)
            .bind(audio)
            .bind(crate::js::stringify(&Value::Object(metadata)))
            .execute(&self.db)
            .await?;
            self.invalidate_node_cache(&row.name, &row.model_id).await?;
            if vision || audio {
                changed += 1;
                tracing::info!(model = %row.name, vision, audio, "Detected model input capabilities");
            }
        }
        Ok(changed)
    }
}

/// `metadata?.capabilitiesDetectedAt` is truthy.
fn detected(metadata: &Value) -> bool {
    metadata
        .get("capabilitiesDetectedAt")
        .is_some_and(crate::js::truthy)
}

/// The required arguments of `logUsageWithCost`.
#[derive(Debug, Clone, Copy)]
pub struct UsageCall<'a> {
    pub user_id: &'a str,
    pub model_name: &'a str,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// `options.provider`: only rows of this provider price the call.
    pub provider: Option<&'a str>,
    /// `options.lookupByModelId`: price by install model id only.
    pub lookup_by_model_id: bool,
}

/// The aggregate columns every usage-stats query selects (Node's select list,
/// with `costSourceAggregates`).
const STATS: &str = "COALESCE(SUM(input_tokens), 0)::bigint AS total_input_tokens,
    COALESCE(SUM(output_tokens), 0)::bigint AS total_output_tokens,
    COALESCE(SUM(total_cost), 0)::float AS total_cost,
    COUNT(*)::bigint AS request_count,
    COALESCE(SUM((metadata->>'estimatedCacheSavings')::float), 0)::float AS estimated_cache_savings,
    COALESCE(SUM(CASE WHEN metadata->>'costSource' = 'reported' THEN total_cost ELSE 0 END), 0)::float AS reported_cost,
    COALESCE(SUM(CASE WHEN COALESCE(metadata->>'costSource', 'estimated') = 'estimated' THEN total_cost ELSE 0 END), 0)::float AS estimated_cost,
    COUNT(*) FILTER (WHERE metadata->>'costSource' = 'unknown')::bigint AS unknown_cost_requests,
    COUNT(*) FILTER (WHERE metadata->>'usageAvailable' = 'false')::bigint AS unknown_usage_requests,
    COALESCE(SUM(cached_input_tokens), 0)::bigint AS cache_read_tokens,
    COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens";

/// `UsageStats` as Node's aggregate queries return it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageStats {
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cost: f64,
    pub request_count: i64,
    pub estimated_cache_savings: f64,
    pub reported_cost: f64,
    pub estimated_cost: f64,
    pub unknown_cost_requests: i64,
    pub unknown_usage_requests: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
}

impl UsageStats {
    fn from_row(r: &PgRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            total_input_tokens: r.try_get("total_input_tokens")?,
            total_output_tokens: r.try_get("total_output_tokens")?,
            total_cost: r.try_get("total_cost")?,
            request_count: r.try_get("request_count")?,
            estimated_cache_savings: r.try_get("estimated_cache_savings")?,
            reported_cost: r.try_get("reported_cost")?,
            estimated_cost: r.try_get("estimated_cost")?,
            unknown_cost_requests: r.try_get("unknown_cost_requests")?,
            unknown_usage_requests: r.try_get("unknown_usage_requests")?,
            cache_read_tokens: r.try_get("cache_read_tokens")?,
            cache_creation_tokens: r.try_get("cache_creation_tokens")?,
        })
    }
}

/// `ModelUsageStats`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsageStats {
    pub model_name: String,
    #[serde(flatten)]
    pub stats: UsageStats,
}

/// `DailyUsage`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyUsage {
    pub date: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost: f64,
    pub requests: i64,
}

// ── model-key.ts ────────────────────────────────────────────────────────

/// The sponsor of a sponsored turn (`AgentSponsor`): whose rows it may run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sponsor {
    pub user_id: String,
    pub models: Vec<String>,
}

/// Why a row's key was refused (Node's error classes, same messages).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelKeyError {
    /// `PersonalModelKeyMissingError`.
    #[error("Personal model '{0}' has no API key stored. Add one under Settings → My models.")]
    Missing(String),
    /// `PersonalModelOwnerError`.
    #[error("Model '{0}' is another user's personal model")]
    Owner(String),
    /// A personal row's vault read failed (Node rethrows it).
    #[error("{0}")]
    Vault(String),
}

/// `getVault().getByName(owner, name)`; the owner of the vault implements it.
pub trait KeyVault: Send + Sync {
    fn get_by_name(
        &self,
        owner: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<String>, String>> + Send;
}

/// `assertModelRowOwner(row, requesterId)` inside `sponsor`'s turn (if any).
///
/// # Errors
/// [`ModelKeyError::Owner`] for another user's personal row.
pub fn assert_model_row_owner(
    row: &ModelConfigRow,
    requester: Option<&str>,
    sponsor: Option<&Sponsor>,
) -> Result<(), ModelKeyError> {
    let Some(owner) = row.owner_user_id.as_deref() else {
        return Ok(());
    };
    if Some(owner) == requester {
        return Ok(());
    }
    if sponsor.is_some_and(|s| {
        row.provider != "cli" && s.user_id == owner && s.models.contains(&row.name)
    }) {
        return Ok(());
    }
    Err(ModelKeyError::Owner(row.name.clone()))
}

/// `resolveModelKey(row, requesterId)`: the key in the row owner's vault.
/// An install row whose vault read fails answers `None` (its provider falls
/// back to the env key); a personal row without a key fails.
///
/// # Errors
/// [`ModelKeyError`] as Node throws.
pub async fn resolve_model_key<V: KeyVault>(
    vault: &V,
    row: &ModelConfigRow,
    requester: Option<&str>,
    sponsor: Option<&Sponsor>,
) -> Result<Option<String>, ModelKeyError> {
    assert_model_row_owner(row, requester, sponsor)?;
    let Some(key_ref) = row.api_key_ref.as_deref().filter(|r| !r.is_empty()) else {
        if row.owner_user_id.is_some() && row.provider != "cli" {
            return Err(ModelKeyError::Missing(row.name.clone()));
        }
        return Ok(None);
    };
    let Some(owner) = row.owner_user_id.as_deref() else {
        return Ok(match vault.get_by_name("system", key_ref).await {
            Ok(key) => key,
            Err(err) => {
                tracing::error!(model = %row.name, %err, "Install model key lookup failed; the provider falls back to its env key");
                None
            }
        });
    };
    match vault.get_by_name(owner, key_ref).await {
        Ok(Some(key)) if !key.is_empty() => Ok(Some(key)),
        Ok(_) => Err(ModelKeyError::Missing(row.name.clone())),
        Err(e) => Err(ModelKeyError::Vault(e)),
    }
}

/// The install key of a direct provider (`getApiKey`): its env variable,
/// else its `system` vault entry. `None` for providers without one.
const PROVIDER_KEYS: &[(&str, &str, &str)] = &[
    ("openai", "OPENAI_API_KEY", "openai_api_key"),
    ("anthropic", "ANTHROPIC_API_KEY", "anthropic_api_key"),
    ("gemini", "GEMINI_API_KEY", "gemini_api_key"),
    ("deepseek", "DEEPSEEK_API_KEY", "deepseek_api_key"),
    ("openrouter", "OPENROUTER_API_KEY", "openrouter_api_key"),
    ("mistral", "MISTRAL_API_KEY", "mistral_api_key"),
    ("zai", "ZAI_API_KEY", "zai_api_key"),
    ("moonshot", "MOONSHOT_API_KEY", "moonshot_api_key"),
    ("grok", "XAI_API_KEY", "xai_api_key"),
    ("meta", "META_API_KEY", "meta_api_key"),
];

/// The key a direct provider sends: `options.apiKey` (the row's key) when
/// set, else the provider's `getApiKey()` (env first, then the vault; a
/// failed vault read counts as no key).
pub async fn provider_api_key<V: KeyVault>(
    vault: &V,
    provider: &str,
    row_key: Option<String>,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(k) = row_key.filter(|k| !k.is_empty()) {
        return Some(k);
    }
    let &(_, var, entry) = PROVIDER_KEYS.iter().find(|p| p.0 == provider)?;
    if let Some(k) = env(var).filter(|k| !k.is_empty()) {
        return Some(k);
    }
    match vault.get_by_name("system", entry).await {
        Ok(k) => k.filter(|k| !k.is_empty()),
        Err(err) => {
            tracing::warn!(provider, %err, "vault lookup failed; falling back to env var");
            None
        }
    }
}
