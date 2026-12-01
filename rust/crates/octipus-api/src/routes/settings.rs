//! `/api/settings` (src/api/routes/settings.ts) over `SettingsService`
//! (src/config/settings-service.ts): the registry, setting reads and writes,
//! batch, reset and the setup flag.
//!
//! A write does what `SettingsService.set` does: the `settings` row, the
//! shared cache key `settings:<key>` (60 s), then `settings:changed` with
//! `{key, value, oldValue, updatedBy}`, which Node's subscriber applies like
//! its own write (`localCache`, hot-reload handlers). The front then waits
//! for its own listener ([`Live::settle`](crate::pipeline::settings::Live)),
//! so the next native read sees the write, as Node's `localCache` does.
//!
//! The host-bound routes (egress, execution environments, companion
//! maintenance, CLI tools) are in [`super::settings_host`].
//!
//! Node keeps what Rust does not own yet ([`to_node`]): any read of a system
//! vault secret that exists (reads update access tracking), every write of a
//! vault-backed secret, `artifacts.host`, `workspace.rootPath`, keys whose
//! boot-schema check Rust does not reproduce, the environment and
//! maintenance runtime probes ([`super::settings_host::to_node`]), and
//! bodies that are not plain JSON of the route's shape.

use std::sync::Arc;

use axum::Extension;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use octipus_core::config::Env;
use octipus_db::{kv, pubsub};
use octipus_models::js;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::AppState;
use crate::pipeline::settings::{Settings, deserialize, truthy};
use crate::pipeline::{Failure, Native, Principal, Reply};
use crate::settings_registry::{Def, Registry, registry};

const MASK: &str = "••••••••";
const MODULES_SETTING: &str = "modules.enabled";
const MODULES_ELSEWHERE: &str = "Modules are switched in Settings → Modules (PUT /api/modules/:id)";
const ENVIRONMENTS_SETTING: &str = "security.executionEnvironments";
const ENVIRONMENTS_ELSEWHERE: &str =
    "Manage execution environments in Settings → Environments & Access";
const SETUP_KEY: &str = "_system.setupComplete";
pub(crate) const ADMIN_REQUIRED: &str = "Admin access required";
/// `CACHE_TTL` of `SettingsService`.
const CACHE_TTL_SECS: i64 = 60;
/// Largest body the front reads to decide; a larger one is Node's.
const BODY_LIMIT: usize = 1 << 20;

// ── hand-over ────────────────────────────────────────────────────────────

/// Whether Node answers this `/api/settings…` request. `rest` is the path
/// after `/api/settings`. Decided before the pipeline, so no counter moves.
pub(crate) async fn to_node(
    native: &Native,
    method: &Method,
    rest: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> bool {
    let db = &native.db;
    let Some(reg) = registry() else { return true };
    let segments: Vec<&str> = rest.strip_prefix('/').unwrap_or(rest).split('/').collect();
    // Percent escapes: Node decodes the parameter; keep one decoder.
    if rest.contains('%') {
        return true;
    }
    match (method.as_str(), segments.as_slice()) {
        ("GET", [""]) => vault_rows(db, reg.registry.iter()).await,
        ("GET", ["category", category]) => vault_rows(db, reg.by_category(category)).await,
        (
            _,
            [
                "execution-environments"
                | "companion-maintenance"
                | "cli-tools"
                | "cli-tools-kubeconfig",
                ..,
            ],
        ) => super::settings_host::to_node(native, method, &segments, headers, body).await,
        ("GET", [key]) => vault_rows(db, reg.def(key).into_iter()).await,
        ("PUT", ["batch"]) => match json_body(headers, body) {
            Some(Value::Object(b)) => match b.get("settings") {
                Some(Value::Object(s)) => s.keys().any(|k| node_writes(reg, k)),
                _ => true,
            },
            _ => true,
        },
        ("PUT", [key]) => {
            node_writes(reg, key)
                || !matches!(json_body(headers, body), Some(Value::Object(b)) if b.contains_key("value"))
        }
        ("POST", [key, "reset"]) => node_writes(reg, key),
        _ => false,
    }
}

/// A write of `key` needs Node: the vault, a host check, or a schema check
/// Rust does not run.
fn node_writes(reg: &Registry, key: &str) -> bool {
    key == "artifacts.host"
        || key == "workspace.rootPath"
        || reg
            .def(key)
            .is_some_and(|d| d.node_checked() || (d.is_secret && d.vault_name.is_some()))
}

/// Whether the front reads the body to decide ([`to_node`]).
pub(crate) fn reads_body(method: &Method, rest: &str) -> bool {
    *method == Method::PUT
        || (*method == Method::POST
            && rest.starts_with("/execution-environments/")
            && rest.ends_with("/test"))
}

/// `application/json` body as `JSON.parse` gives it, else `None`.
pub(crate) fn json_body(headers: &HeaderMap, body: &[u8]) -> Option<Value> {
    let ct = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if !ct.to_ascii_lowercase().starts_with("application/json") {
        return None;
    }
    serde_json::from_slice(body).ok().map(js::normalize)
}

/// An active system vault row exists for one of these definitions' secrets
/// (`getSystemSecret` would decrypt it and record the access). A database
/// error also leaves the request to Node.
async fn vault_rows<'a>(db: &PgPool, defs: impl Iterator<Item = &'a Def>) -> bool {
    let names: Vec<&str> = defs
        .filter(|d| d.is_secret)
        .filter_map(|d| d.vault_name.as_deref())
        .collect();
    if names.is_empty() {
        return false;
    }
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM vault WHERE user_id = 'system' AND scope = 'system' AND is_active AND name = ANY($1))",
    )
    .bind(&names)
    .fetch_one(db)
    .await
    .unwrap_or(true)
}

/// Content length the front may buffer to decide, `None` when it may not.
pub(crate) fn bufferable(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n <= BODY_LIMIT)
}

// ── reads ────────────────────────────────────────────────────────────────

pub(crate) struct Ctx<'a> {
    pub(crate) db: &'a PgPool,
    native: &'a Native,
    reg: &'static Registry,
    snap: Arc<Settings>,
}

pub(crate) async fn ctx(state: &AppState) -> Result<Ctx<'_>, Failure> {
    let native = state
        .native
        .as_ref()
        .ok_or_else(|| Failure::internal("native route without a database"))?;
    let reg = registry().ok_or_else(|| Failure::internal("settings registry unreadable"))?;
    let snap = native
        .settings()
        .current()
        .await
        .ok_or_else(|| Failure::internal("no settings snapshot"))?;
    Ok(Ctx {
        db: &native.db,
        native,
        reg,
        snap,
    })
}

fn is_admin(p: &Principal) -> bool {
    p.user.as_ref().is_some_and(|u| u.is_admin)
}

fn env<'a>(c: &Ctx<'a>) -> &'a Env {
    c.native.settings().env()
}

impl Ctx<'_> {
    /// `SettingsService.get`: `localCache`, else the stored row, else the
    /// registry default or `null`.
    pub(crate) async fn get(&self, key: &str) -> Result<Value, Failure> {
        if let Some(v) = self.snap.service.get(key) {
            return Ok(v.clone());
        }
        // ponytail: skips Node's 60 s miss memo and shared-cache read; both
        // only differ for a row written behind the service's back.
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT value, value_type FROM settings WHERE key = $1")
                .bind(key)
                .fetch_optional(self.db)
                .await?;
        Ok(match row {
            Some((raw, t)) => deserialize(&raw, &t),
            None => self
                .reg
                .def(key)
                .map_or(Value::Null, |d| d.default_value(env(self))),
        })
    }

    /// The listed value: a vault secret's presence (only reached when no
    /// row exists, see [`to_node`]), a stored secret masked when `mask`.
    async fn shown(&self, def: &Def, mask: bool) -> Result<Value, Failure> {
        if def.is_secret && def.vault_name.is_some() {
            return Ok(Value::from(""));
        }
        let value = self.get(&def.key).await?;
        Ok(if def.is_secret && mask {
            Value::from(if truthy(&value) { MASK } else { "" })
        } else {
            value
        })
    }

    async fn entry(&self, def: &Def, mask: bool, with_category: bool) -> Result<Value, Failure> {
        let mut e = Map::new();
        e.insert("key".into(), def.key.clone().into());
        e.insert("value".into(), self.shown(def, mask).await?);
        e.insert("valueType".into(), def.value_type.clone().into());
        e.insert("description".into(), def.description.clone().into());
        e.insert("defaultValue".into(), def.default_value(env(self)));
        e.insert("isSecret".into(), def.is_secret.into());
        if with_category {
            e.insert("category".into(), def.category.clone().into());
        }
        if let Some(c) = &def.constraints {
            e.insert("constraints".into(), c.clone());
        }
        Ok(Value::Object(e))
    }
}

fn admin_required() -> Reply {
    Reply::ok(json!({ "error": ADMIN_REQUIRED }))
}

/// `GET /api/settings`: every category's settings, secrets masked.
pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if !is_admin(&p) {
        return Ok(admin_required());
    }
    let c = ctx(&state).await?;
    let mut grouped = Map::new();
    for category in &c.reg.categories {
        let mut entries = vec![];
        for def in c.reg.by_category(category) {
            entries.push(c.entry(def, true, true).await?);
        }
        grouped.insert(category.clone(), Value::Array(entries));
    }
    Ok(Reply::ok(
        json!({ "settings": grouped, "categories": c.reg.categories }),
    ))
}

/// `GET /api/settings/category/:category`. Node masks only vault secrets here.
pub(crate) async fn category(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(category): Path<String>,
) -> Result<Reply, Failure> {
    if !is_admin(&p) {
        return Ok(admin_required());
    }
    let c = ctx(&state).await?;
    let mut settings = vec![];
    for def in c.reg.by_category(&category) {
        settings.push(c.entry(def, false, false).await?);
    }
    if settings.is_empty() {
        return Ok(Reply::ok(
            json!({ "error": format!("Unknown category: {category}") }),
        ));
    }
    Ok(Reply::ok(
        json!({ "category": category, "settings": settings }),
    ))
}

/// `GET /api/settings/registry`: the definitions that are not retired.
pub(crate) async fn registry_list(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    if !is_admin(&p) {
        return Ok(admin_required());
    }
    let c = ctx(&state).await?;
    let entries: Vec<Value> = c
        .reg
        .registry
        .iter()
        .filter(|d| d.retired.is_none())
        .map(|d| {
            let mut e = Map::new();
            e.insert("key".into(), d.key.clone().into());
            e.insert("category".into(), d.category.clone().into());
            e.insert("valueType".into(), d.value_type.clone().into());
            e.insert("defaultValue".into(), d.default_value(env(&c)));
            e.insert("description".into(), d.description.clone().into());
            e.insert("isSecret".into(), d.is_secret.into());
            if let Some(k) = &d.constraints {
                e.insert("constraints".into(), k.clone());
            }
            Value::Object(e)
        })
        .collect();
    Ok(Reply::ok(
        json!({ "registry": entries, "categories": c.reg.categories }),
    ))
}

/// `GET /api/settings/:key` (retired keys included, like `getSettingDefinition`).
pub(crate) async fn get_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(key): Path<String>,
) -> Result<Reply, Failure> {
    if !is_admin(&p) {
        return Ok(Reply::status(
            StatusCode::FORBIDDEN,
            json!({ "error": ADMIN_REQUIRED }),
        ));
    }
    let c = ctx(&state).await?;
    let Some(def) = c.reg.def(&key) else {
        return Ok(Reply::status(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown setting \"{key}\"") }),
        ));
    };
    Ok(Reply::ok(c.entry(def, true, true).await?))
}

/// `GET /api/settings/setup-status` (public).
pub(crate) async fn setup_status(State(state): State<Arc<AppState>>) -> Result<Reply, Failure> {
    let c = ctx(&state).await?;
    Ok(Reply::ok(
        json!({ "setupComplete": truthy(&c.get(SETUP_KEY).await?) }),
    ))
}

// ── writes ───────────────────────────────────────────────────────────────

impl Ctx<'_> {
    /// `SettingsService.set`. `Ok(Err(text))` is what `set` throws for a
    /// refused value; the caller reports it like Node's `catch`.
    async fn set(
        &self,
        key: &str,
        value: Value,
        user_id: &str,
    ) -> Result<Result<(), String>, Failure> {
        let def = self.reg.def(key);
        if let Some(d) = def {
            match d.set_error(&value) {
                Ok(Some(err)) => return Ok(Err(err)),
                Ok(None) => {}
                Err(_) => {
                    return Err(Failure::internal(format!(
                        "{key}: Node-checked setting reached the front"
                    )));
                }
            }
        }
        self.store(key, value, user_id).await.map(Ok)
    }

    /// `SettingsService.set` after its checks: the row, the shared cache key,
    /// then `settings:changed`. Callers that write a Node-checked key give a
    /// value the key's boot schema accepts.
    pub(crate) async fn store(
        &self,
        key: &str,
        value: Value,
        user_id: &str,
    ) -> Result<(), Failure> {
        let def = self.reg.def(key);
        let old = self.get(key).await?;
        let text = serialize(&value);
        let value_type = def.map_or("string", |d| d.value_type.as_str());
        let category = def.map_or("general", |d| d.category.as_str());
        let description = def.map(|d| d.description.as_str());
        let default = def.map(|d| match d.default_value(env(self)) {
            Value::String(s) => s,
            v => js::stringify(&v),
        });
        let is_secret = def.is_some_and(|d| d.is_secret);
        // Node selects, then updates or inserts; the upsert writes the same row.
        let written = sqlx::query(
            "INSERT INTO settings (key, value, value_type, category, description, default_value, is_secret, updated_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(key)
        .bind(&text)
        .bind(value_type)
        .bind(category)
        .bind(description)
        .bind(default.as_deref())
        .bind(is_secret)
        .bind(user_id)
        .execute(self.db)
        .await;
        if let Err(sqlx::Error::Database(_)) = &written {
            // Drizzle's DrizzleQueryError text for the statement Node ran.
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM settings WHERE key = $1)")
                    .bind(key)
                    .fetch_one(self.db)
                    .await?;
            let message = if exists {
                let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
                format!(
                    "Failed query: update \"settings\" set \"value\" = $1, \"updated_by\" = $2, \"updated_at\" = $3 where \"settings\".\"key\" = $4\nparams: {text},{user_id},{at},{key}"
                )
            } else {
                format!(
                    "Failed query: insert into \"settings\" (\"id\", \"key\", \"value\", \"value_type\", \"category\", \"description\", \"default_value\", \"is_secret\", \"updated_by\", \"created_at\", \"updated_at\") values (default, $1, $2, $3, $4, $5, $6, $7, $8, default, default)\nparams: {key},{text},{value_type},{category},{},{},{is_secret},{user_id}",
                    description.unwrap_or_default(),
                    default.as_deref().unwrap_or_default(),
                )
            };
            return Err(Failure::Internal(message));
        }
        written?;
        self.publish(key, &text, &value, &old, user_id).await
    }

    /// The shared cache key, then `settings:changed` (both `set` and `update`).
    async fn publish(
        &self,
        key: &str,
        text: &str,
        value: &Value,
        old: &Value,
        user_id: &str,
    ) -> Result<(), Failure> {
        kv::set(self.db, &format!("settings:{key}"), text, CACHE_TTL_SECS).await?;
        let event = json!({ "key": key, "value": value, "oldValue": old, "updatedBy": user_id });
        pubsub::publish(self.db, "settings:changed", &event).await?;
        Ok(())
    }

    /// `SettingsService.update`: `change` transforms the stored value under a
    /// row lock (the row is created with the default first). `Ok(Err(text))`
    /// is what `change` threw; nothing is written then. `change` returns a
    /// value the key's boot schema accepts.
    pub(crate) async fn update(
        &self,
        key: &str,
        user_id: &str,
        change: impl FnOnce(Value) -> Result<Value, String>,
    ) -> Result<Result<Value, String>, Failure> {
        let def = self.reg.def(key);
        let default = def.map_or(Value::Null, |d| d.default_value(env(self)));
        let mut tx = self.db.begin().await?;
        sqlx::query(
            "INSERT INTO settings (key, value, value_type, category) VALUES ($1, $2, $3, $4)
             ON CONFLICT (key) DO NOTHING",
        )
        .bind(key)
        .bind(serialize(&default))
        .bind(def.map_or("json", |d| d.value_type.as_str()))
        .bind(def.map_or("general", |d| d.category.as_str()))
        .execute(&mut *tx)
        .await?;
        let (raw, value_type): (String, String) =
            sqlx::query_as("SELECT value, value_type FROM settings WHERE key = $1 FOR UPDATE")
                .bind(key)
                .fetch_one(&mut *tx)
                .await?;
        let old = deserialize(&raw, &value_type);
        let value = match change(old.clone()) {
            Ok(v) => v,
            Err(err) => {
                tx.rollback().await?;
                return Ok(Err(err));
            }
        };
        let text = serialize(&value);
        sqlx::query(
            "UPDATE settings SET value = $1, updated_by = $2, updated_at = now() WHERE key = $3",
        )
        .bind(&text)
        .bind(user_id)
        .bind(key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.publish(key, &text, &value, &old, user_id).await?;
        Ok(Ok(value))
    }

    async fn audit(
        &self,
        user_id: &str,
        resource_id: &str,
        details: &Value,
    ) -> Result<(), Failure> {
        self.audit_as(user_id, "setting", resource_id, details)
            .await
    }

    /// `auditRepository.log({ action: 'settings_changed', resourceType, … })`.
    pub(crate) async fn audit_as(
        &self,
        user_id: &str,
        resource_type: &str,
        resource_id: &str,
        details: &Value,
    ) -> Result<(), Failure> {
        sqlx::query(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details)
             VALUES ($1, 'settings_changed', $2, $3, $4::jsonb)",
        )
        .bind(user_id)
        .bind(resource_type)
        .bind(resource_id)
        .bind(js::stringify(details))
        .execute(self.db)
        .await?;
        Ok(())
    }

    /// The front's own listener has applied the writes (see module docs).
    pub(crate) async fn settle(&self) {
        self.native.settings().settle().await;
    }
}

/// The admin's id, or the `Admin access required` answer.
fn admin_id(p: &Principal) -> Result<&str, Reply> {
    match &p.user {
        Some(u) if u.is_admin => Ok(&u.id),
        _ => Err(admin_required()),
    }
}

/// `SettingsService.serialize`.
fn serialize(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        v => js::stringify(v),
    }
}

/// The parsed body (shape checked by [`to_node`]).
pub(crate) fn body(bytes: &Bytes) -> Result<Map<String, Value>, Failure> {
    match serde_json::from_slice(bytes).map(js::normalize) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(Failure::Validation("body".into())),
    }
}

/// The refusals `PUT /:key` and `PUT /batch` share before writing.
fn refused(reg: &Registry, key: &str) -> Option<String> {
    if reg.def(key).is_none() {
        return Some(format!("Unknown setting: {key}"));
    }
    match key {
        ENVIRONMENTS_SETTING => Some(ENVIRONMENTS_ELSEWHERE.into()),
        MODULES_SETTING => Some(MODULES_ELSEWHERE.into()),
        _ => None,
    }
}

/// `PUT /api/settings/:key` `{ value }`.
pub(crate) async fn put_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(key): Path<String>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut b = body(&bytes)?;
    let user = match admin_id(&p) {
        Ok(u) => u,
        Err(reply) => return Ok(reply),
    };
    let c = ctx(&state).await?;
    if let Some(err) = refused(c.reg, &key) {
        return Ok(Reply::ok(json!({ "error": err })));
    }
    let value = b.remove("value").unwrap_or(Value::Null);
    let written = c.set(&key, value, user).await?;
    c.settle().await;
    if let Err(err) = written {
        return Ok(Reply::ok(json!({ "error": err })));
    }
    let is_secret = c.reg.def(&key).is_some_and(|d| d.is_secret);
    c.audit(user, &key, &json!({ "key": key, "isSecret": is_secret }))
        .await?;
    Ok(Reply::ok(json!({ "success": true, "key": key })))
}

/// `PUT /api/settings/batch` `{ settings }`.
pub(crate) async fn batch(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut b = body(&bytes)?;
    let user = match admin_id(&p) {
        Ok(u) => u,
        Err(reply) => return Ok(reply),
    };
    let c = ctx(&state).await?;
    let Some(Value::Object(settings)) = b.remove("settings") else {
        return Err(Failure::Validation("body".into()));
    };
    let mut errors = Map::new();
    let mut updated: Vec<String> = vec![];
    for (key, value) in settings {
        if let Some(err) = refused(c.reg, &key) {
            errors.insert(key, err.into());
            continue;
        }
        // Node catches each entry's throw, storage failures included, and goes on.
        match c.set(&key, value, user).await {
            Ok(Ok(())) => updated.push(key),
            Ok(Err(err)) => {
                errors.insert(key, err.into());
            }
            Err(failure) => {
                errors.insert(key, failure.to_string().into());
            }
        }
    }
    c.settle().await;
    if !updated.is_empty() {
        c.audit(
            user,
            "batch",
            &json!({ "keys": updated, "errorCount": errors.len() }),
        )
        .await?;
    }
    let mut out = Map::new();
    out.insert("updated".into(), json!(updated));
    if !errors.is_empty() {
        out.insert("errors".into(), Value::Object(errors));
    }
    Ok(Reply::ok(Value::Object(out)))
}

/// `POST /api/settings/:key/reset`.
pub(crate) async fn reset(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(key): Path<String>,
) -> Result<Reply, Failure> {
    let user = match admin_id(&p) {
        Ok(u) => u,
        Err(reply) => return Ok(reply),
    };
    let c = ctx(&state).await?;
    let Some(def) = c.reg.def(&key) else {
        return Ok(Reply::ok(
            json!({ "error": format!("Unknown setting: {key}") }),
        ));
    };
    if key == MODULES_SETTING {
        return Ok(Reply::ok(json!({ "error": MODULES_ELSEWHERE })));
    }
    let default = def.default_value(env(&c));
    let written = c.set(&key, default.clone(), user).await?;
    c.settle().await;
    if let Err(err) = written {
        return Ok(Reply::ok(json!({ "error": err })));
    }
    c.audit(user, &key, &json!({ "action": "reset", "key": key }))
        .await?;
    Ok(Reply::ok(
        json!({ "success": true, "key": key, "value": default }),
    ))
}

/// `POST /api/settings/setup-complete`.
pub(crate) async fn setup_complete(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
) -> Result<Reply, Failure> {
    let user = match admin_id(&p) {
        Ok(u) => u,
        Err(reply) => return Ok(reply),
    };
    let c = ctx(&state).await?;
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    // Not a registry key: no check can refuse it.
    let _ = c.set(SETUP_KEY, Value::from(now), user).await?;
    c.settle().await;
    Ok(Reply::ok(json!({ "success": true })))
}
