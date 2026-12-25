//! `/api/settings` (src/api/routes/settings.ts) over `SettingsService`
//! (src/config/settings-service.ts): the registry, setting reads and writes,
//! batch, reset and the setup flag.
//!
//! A write does what `SettingsService.set` does: the `settings` row, the
//! shared cache key `settings:<key>` (60 s), then `settings:changed` with
//! `{key, value, oldValue, updatedBy}`, which Node's subscriber applies like
//! its own write (`localCache`, hot-reload handlers). A secret key
//! (`artifacts.tokenSecret`, …) is not cached and its event is `{key,
//! updatedBy}` only: a listener reloads the row instead. The front then waits
//! for its own listener ([`Live::settle`](crate::pipeline::settings::Live)),
//! so the next native read sees the write, as Node's `localCache` does.
//!
//! The host-bound routes (egress, execution environments, companion
//! maintenance, CLI tools) are in [`super::settings_host`].
//!
//! A vault-backed secret is read and written natively over the vault
//! ([`super::vault`]): a read decrypts it and counts the access like
//! `getSystemSecret`, a write is `setSystemSecret` and then `set` of its
//! vault name.
//!
//! Every boot schema `set` checks is reproduced ([`Def::set_error`],
//! [`crate::host_schema::boot_schema`]), and so are `artifacts.host`
//! ([`artifact_host_refusal`]) and a relative `workspace.rootPath`
//! (`path.resolve` against this process's working directory). Bodies arrive
//! as the JSON of Node's `parseBody` value (`node_body`) and are checked
//! against the route schema (422). Resets are native: every default passes
//! its schema or gets the refusal Rust reproduces.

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

use octipus_security::vault::VaultKeyRow;

use super::vault;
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
const ROOT_PATH: &str = "workspace.rootPath";
const ARTIFACT_HOST: &str = "artifacts.host";
/// `tags` of a secret the settings page stores in the vault.
const SECRET_TAGS: [&str; 2] = ["system", "settings-ui"];
pub(crate) const ADMIN_REQUIRED: &str = "Admin access required";
/// `CACHE_TTL` of `SettingsService`.
const CACHE_TTL_SECS: i64 = 60;

/// `HOST_HEADER_RE` (src/core/artifacts/settings.ts).
static HOST_HEADER: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)*|\[[0-9a-f:.]+\])(?::(\d{1,5}))?$").ok()
});

/// `normalizeHost`: lower case, default ports dropped; `None` when not a host.
fn normalize_host(raw: &str) -> Option<String> {
    let value = crate::host_schema::js_trim(raw).to_lowercase();
    let caps = HOST_HEADER.as_ref()?.captures(&value)?;
    match caps.get(1).map(|p| p.as_str()) {
        Some(port @ ("80" | "443")) => Some(value[..value.len() - port.len() - 1].to_owned()),
        _ => Some(value),
    }
}

/// `new URL(raw).host`.
fn url_host(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    let host = url.host_str().unwrap_or_default();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// Whether `host` is the host of `public_url` (the app's own origin).
pub(crate) fn matches_app_host(public_url: &str, host: Option<&str>) -> bool {
    let app = url_host(crate::host_schema::js_trim(public_url)).and_then(|h| normalize_host(&h));
    app.is_some() && host.and_then(normalize_host) == app
}

/// Whether the request reached the dedicated artifact origin.
pub(crate) fn matches_artifact_host(
    configured: &str,
    public_url: &str,
    host: Option<&str>,
) -> bool {
    artifact_host_name(configured, public_url)
        .is_some_and(|artifact| host.and_then(normalize_host).as_ref() == Some(&artifact))
}

pub(crate) fn artifact_host_name(configured: &str, public_url: &str) -> Option<String> {
    let configured = crate::host_schema::js_trim(configured);
    let origin = if configured.contains("://") {
        configured.to_owned()
    } else {
        format!("https://{configured}")
    };
    let url = url::Url::parse(&origin).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let normalized = |raw| url_host(raw).and_then(|host| normalize_host(&host));
    let artifact = normalized(url.as_str())?;
    normalized(crate::host_schema::js_trim(public_url))
        .is_some_and(|app| app != artifact)
        .then_some(artifact)
}

/// `artifactHostSettingRefusal(value, requestHost)`: why `value` cannot be
/// `artifacts.host` (not a host, or the host this app is used at: the
/// request's `Host`, or that of `oauth.publicUrl` / `PUBLIC_URL`).
fn artifact_host_refusal(value: &Value, request_host: &str, public_url: &str) -> Option<String> {
    let value = match value {
        Value::Null => return None,
        Value::String(s) if s.is_empty() => return None,
        Value::String(s) => s,
        _ => return Some("artifacts.host must be a host name".into()),
    };
    let not_host = || Some(format!("artifacts.host: \"{value}\" is not a host name"));
    let trimmed = crate::host_schema::js_trim(value);
    let host = if trimmed.is_empty() {
        String::new()
    } else if trimmed.contains("://") {
        match url_host(trimmed) {
            Some(h) => h,
            None => return not_host(),
        }
    } else {
        match url_host(&format!("https://{trimmed}")) {
            Some(h) => h,
            None => return not_host(),
        }
    };
    let Some(candidate) = (!host.is_empty()).then(|| normalize_host(&host)).flatten() else {
        return not_host();
    };
    let public = crate::host_schema::js_trim(public_url);
    let app_hosts = [
        normalize_host(request_host),
        (!public.is_empty())
            .then(|| url_host(public))
            .flatten()
            .and_then(|h| normalize_host(&h)),
    ];
    app_hosts.iter().flatten().any(|h| *h == candidate).then(|| {
        format!("artifacts.host must be a host of its own: \"{host}\" is the address this app is used at, and the artifact host serves no app pages or API")
    })
}

/// Whether the front buffers the body as Node's `parseBody` value.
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

// ── reads ────────────────────────────────────────────────────────────────

pub(crate) struct Ctx<'a> {
    pub(crate) db: &'a PgPool,
    pub(crate) native: &'a Native,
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
        self.stored(key).await
    }

    /// The stored row, else the registry default or `null`: what Node's
    /// `get` reads at boot, before the environment is layered on.
    pub(crate) async fn stored(&self, key: &str) -> Result<Value, Failure> {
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

    /// The listed value: a vault secret's presence, a stored secret masked
    /// when `mask`.
    async fn shown(&self, def: &Def, mask: bool) -> Result<Value, Failure> {
        if let (true, Some(name)) = (def.is_secret, &def.vault_name) {
            let secret = self.system_secret(name).await;
            return Ok(Value::from(if secret.is_some_and(|s| !s.is_empty()) {
                MASK
            } else {
                ""
            }));
        }
        let value = self.get(&def.key).await?;
        Ok(if def.is_secret && mask {
            Value::from(if truthy(&value) { MASK } else { "" })
        } else {
            value
        })
    }

    /// `vault.getSystemSecret(name)`: the decrypted system secret, its access
    /// counted and audited; every failure reads as no secret, like Node's.
    async fn system_secret(&self, name: &str) -> Option<String> {
        let keys = self.native.vault_keys().await.ok()?;
        vault::get_by_name(self.db, &keys, "system", name)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, name, "Failed to retrieve system secret");
                None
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
    pub(crate) async fn set(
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
                // A reset: every default passes its boot schema (Node's
                // probes, `settings_registry` tests).
                Err(_) if value == d.default_value(env(self)) => {}
                Err(_) => {
                    return Err(Failure::internal(format!(
                        "{key}: Node-checked setting reached the front"
                    )));
                }
            }
        }
        if let Err(refused) = self.store(key, value, user_id).await? {
            return Ok(Err(refused));
        }
        // `set` calls its process's hot-reload handlers directly, and a vault
        // secret's handler reads the vault (access count, audit row). Node's
        // own `settings:changed` subscriber then runs the same handlers again
        // (`pubsub` delivers locally too): a second read, with no Node left
        // to make it.
        if let Some(name) = def
            .filter(|d| d.is_secret)
            .and_then(|d| d.vault_name.as_deref())
        {
            self.system_secret(name).await;
            self.system_secret(name).await;
        }
        Ok(Ok(()))
    }

    /// The `try` block of `PUT /:key` and of a batch entry: a vault secret
    /// through `setSystemSecret`, then its vault name through `set` (Node's
    /// hot-reload handlers read the vault on that event); any other key
    /// through `set`.
    async fn write(
        &self,
        key: &str,
        value: Value,
        user_id: &str,
    ) -> Result<Result<(), String>, Failure> {
        let Some((def, name)) = self
            .reg
            .def(key)
            .filter(|d| d.is_secret)
            .and_then(|d| Some((d, d.vault_name.as_deref()?)))
        else {
            return self.set(key, value, user_id).await;
        };
        let Value::String(secret) = &value else {
            return Ok(Err("Secret value must be a string".into()));
        };
        if let Err(err) = self
            .set_system_secret(name, secret, &def.description)
            .await?
        {
            return Ok(Err(err));
        }
        self.set(key, Value::from(name), user_id).await
    }

    /// `vault.setSystemSecret(name, value, { description, tags })`: update the
    /// active system row of that name (the value re-sealed only when not
    /// empty), else store a new `api_key`. `Ok(Err(text))` is what the vault
    /// throws for a Login.
    async fn set_system_secret(
        &self,
        name: &str,
        value: &str,
        description: &str,
    ) -> Result<Result<(), String>, Failure> {
        let keys = self.native.vault_keys().await?;
        set_system_secret(self.db, &keys, name, value, description, &SECRET_TAGS).await
    }

    /// `SettingsService.set` after its checks: the row, the shared cache key,
    /// then `settings:changed`. Callers that write a Node-checked key give a
    /// value the key's boot schema accepts.
    pub(crate) async fn store(
        &self,
        key: &str,
        value: Value,
        user_id: &str,
    ) -> Result<Result<(), String>, Failure> {
        if let Some(refused) = crate::policy::current().refusal(key) {
            return Ok(Err(refused));
        }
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
            // A secret never reaches an error text (logged as `Request error`).
            let text = if is_secret {
                "[redacted]"
            } else {
                text.as_str()
            };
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
        self.publish(key, &text, &value, &old, Some(user_id))
            .await?;
        Ok(Ok(()))
    }

    /// The shared cache key, then `settings:changed` (both `set` and `update`).
    /// A secret key is never cached or published: its cache key is dropped
    /// and the event names only the key, so listeners re-read the row
    /// (`pipeline::settings`).
    async fn publish(
        &self,
        key: &str,
        text: &str,
        value: &Value,
        old: &Value,
        user_id: Option<&str>,
    ) -> Result<(), Failure> {
        let cache = format!("settings:{key}");
        let mut event = if self.reg.def(key).is_some_and(|d| d.is_secret) {
            kv::delete(self.db, &cache).await?;
            json!({ "key": key })
        } else {
            kv::set(self.db, &cache, text, CACHE_TTL_SECS).await?;
            json!({ "key": key, "value": value, "oldValue": old })
        };
        if let Some(user_id) = user_id {
            event["updatedBy"] = Value::from(user_id);
        }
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
        if let Some(refused) = crate::policy::current().refusal(key) {
            return Ok(Err(refused));
        }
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
        let actor = (!user_id.is_empty()).then_some(user_id);
        sqlx::query(
            "UPDATE settings SET value = $1, updated_by = $2, updated_at = now() WHERE key = $3",
        )
        .bind(&text)
        .bind(actor)
        .bind(key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.publish(key, &text, &value, &old, actor).await?;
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
pub(crate) fn serialize(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        v => js::stringify(v),
    }
}

/// The body as an object (`t.Object`/`t.Record`), else the route schema's 422.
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

/// The request's `Host`, then the app's public URL (`oauth.publicUrl`, else
/// `PUBLIC_URL`): what [`artifact_host_refusal`] compares against.
async fn app_hosts(c: &Ctx<'_>, headers: &HeaderMap) -> Result<(String, String), Failure> {
    let request = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let setting = c.get("oauth.publicUrl").await?;
    let setting = setting
        .as_str()
        .map(crate::host_schema::js_trim)
        .unwrap_or_default();
    let public = if setting.is_empty() {
        env(c).get("PUBLIC_URL").cloned().unwrap_or_default()
    } else {
        setting.to_owned()
    };
    Ok((request, public))
}

/// `PUT /api/settings/:key` `{ value }`.
pub(crate) async fn put_one(
    State(state): State<Arc<AppState>>,
    Extension(p): Extension<Principal>,
    Path(key): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Reply, Failure> {
    let mut b = body(&bytes)?;
    // `t.Object({ value: t.Unknown() })`: the key must be present.
    if !b.contains_key("value") {
        return Err(Failure::Validation("body".into()));
    }
    let user = match admin_id(&p) {
        Ok(u) => u,
        Err(reply) => return Ok(reply),
    };
    let c = ctx(&state).await?;
    if let Some(err) = refused(c.reg, &key) {
        return Ok(Reply::ok(json!({ "error": err })));
    }
    let value = b.remove("value").unwrap_or(Value::Null);
    if key == ARTIFACT_HOST {
        let (request, public) = app_hosts(&c, &headers).await?;
        if let Some(err) = artifact_host_refusal(&value, &request, &public) {
            return Ok(Reply::ok(json!({ "error": err })));
        }
    }
    // `resolve(value)`: relative to this process's working directory.
    if let (ROOT_PATH, Some(path)) = (key.as_str(), value.as_str())
        && !std::fs::metadata(octipus_tools::paths::resolve(&[path])).is_ok_and(|m| m.is_dir())
    {
        return Ok(Reply::ok(json!({
            "error": format!("Invalid path: {path} (does not exist or is not a directory)")
        })));
    }
    let written = c.write(&key, value, user).await?;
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
    headers: HeaderMap,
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
        if key == ARTIFACT_HOST {
            let (request, public) = app_hosts(&c, &headers).await?;
            if let Some(err) = artifact_host_refusal(&value, &request, &public) {
                errors.insert(key, err.into());
                continue;
            }
        }
        // Node catches each entry's throw, storage failures included, and goes on.
        match c.write(&key, value, user).await {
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

/// `vault.setSystemSecret(name, value, { description, tags })`: update the
/// active system row of that name (the value re-sealed only when not empty),
/// else store a new `api_key`. `Ok(Err(text))` is what the vault throws for a
/// Login.
pub(crate) async fn set_system_secret(
    db: &PgPool,
    keys: &octipus_security::vault::VaultKeys,
    name: &str,
    value: &str,
    description: &str,
    tags: &[&str],
) -> Result<Result<(), String>, Failure> {
    let tags = || Some(tags.iter().map(|t| (*t).to_owned()).collect());
    let existing: Option<(String, String)> = sqlx::query_as(
        "SELECT id::text, credential_type::text FROM vault
             WHERE name = $1 AND user_id = 'system' AND scope = 'system' AND is_active LIMIT 1",
    )
    .bind(name)
    .fetch_optional(db)
    .await?;
    if let Some((id, kind)) = existing {
        if kind == "login" {
            return Ok(Err(
                "Use Login settings to change a login username or password".into(),
            ));
        }
        let row = VaultKeyRow {
            scope: "system",
            user_id: "system",
            workspace_id: None,
        };
        let ct = if value.is_empty() {
            None
        } else {
            Some(vault::sealed(keys, row, value, true)?)
        };
        vault::update_row(
            db,
            "system",
            &id,
            ct,
            Some(description),
            [tags(), None, None],
            vault::Expiry::Unset,
        )
        .await?;
        return Ok(Ok(()));
    }
    let owner = vault::Owner {
        user: "system",
        scope: "system",
        workspace: None,
    };
    let stored = vault::store(
        db,
        keys,
        owner,
        name,
        value,
        "api_key",
        Some(description),
        [tags(), None, None],
        vault::Expiry::Unset,
    )
    .await?;
    Ok(stored
        .map(|_| ())
        .ok_or_else(|| "A vault entry with this name already exists in this scope".into()))
}

#[cfg(test)]
#[path = "settings_secret_pg.rs"]
mod secret_pg_tests;

#[cfg(test)]
mod qa_tests {
    use super::*;

    /// A write whose boot schema Rust would not check (`Ctx::set`'s
    /// internal error); the routes refuse these three keys before `set`.
    fn node_writes(reg: &Registry, key: &str, value: &Value) -> bool {
        match key {
            ENVIRONMENTS_SETTING | MODULES_SETTING | ARTIFACT_HOST => false,
            _ => reg.def(key).is_some_and(|d| d.set_error(value).is_err()),
        }
    }

    /// Every value of every boot-schema key is checked natively now,
    /// IPv6 zones in address lists included.
    #[test]
    fn settings_writes_stay_native() {
        let reg = registry().unwrap();
        for key in ["security.trustedProxies", "federation.lanCidrs"] {
            for value in [
                json!(["fe80::1%eth0"]),
                json!(["127.0.0.1", "%"]),
                json!([1, "%"]),
            ] {
                assert!(!node_writes(reg, key, &value), "{key} {value}");
            }
        }
        for (key, value) in [
            ("ollama.url", json!("x")),
            ("litellm.proxyUrl", json!("https://p")),
            ("agent.evidenceHooks", json!([{ "name": "t" }])),
            ("security.egressPolicy", json!({ "default": "deny" })),
            ("plugins.marketplace", json!({ "url": "x" })),
            (ARTIFACT_HOST, json!("example.test")),
            (ARTIFACT_HOST, json!(0)),
        ] {
            assert!(!node_writes(reg, key, &value), "{key} {value}");
        }
    }

    #[test]
    fn settings_secret_handover_keeps_invalid_values_native_for_refusal() {
        let reg = registry().unwrap();
        for value in [
            json!("test-fixture"),
            json!(""),
            Value::Null,
            json!(1),
            json!(true),
            json!([]),
            json!({}),
        ] {
            assert!(!node_writes(reg, "litellm.apiKey", &value), "{value}");
        }
        for key in [ENVIRONMENTS_SETTING, MODULES_SETTING] {
            assert!(!node_writes(reg, key, &json!({"invalid": true})), "{key}");
        }
    }

    /// The cases of src/core/artifacts/settings.test.ts, and the refusal texts.
    #[test]
    fn artifact_host_match_requires_a_separate_http_origin() {
        let public = "https://app.example.test";
        let host = Some("ARTIFACTS.example.test:443");
        assert!(matches_artifact_host(
            "artifacts.example.test",
            public,
            host
        ));
        assert!(matches_artifact_host(
            " https://artifacts.example.test/ ",
            public,
            host
        ));
        assert!(!matches_artifact_host(
            "ftp://artifacts.example.test",
            public,
            host
        ));
        assert!(!matches_artifact_host("artifacts.example.test", "", host));
        assert!(!matches_artifact_host(
            "artifacts.example.test",
            "https://artifacts.example.test",
            host
        ));
        assert!(!matches_artifact_host(
            "artifacts.example.test:8443",
            public,
            host
        ));
        assert!(!matches_artifact_host(
            "artifacts.example.test",
            public,
            Some("artifacts.example.test.invalid")
        ));
        assert!(!matches_artifact_host(
            "artifacts.example.test",
            public,
            None
        ));
    }

    #[test]
    fn artifact_host_refusal_follows_node() {
        let public = "https://octi.example.org";
        let own = |v: &str, host: &str| artifact_host_refusal(&json!(v), host, public);
        let lan = own("192.168.1.20:3017", "192.168.1.20:3017").unwrap();
        assert_eq!(
            lan,
            "artifacts.host must be a host of its own: \"192.168.1.20:3017\" is the address this app is used at, and the artifact host serves no app pages or API"
        );
        assert!(
            own("https://LAN-Box.local/", "lan-box.local:443")
                .unwrap()
                .contains("\"lan-box.local\"")
        );
        assert!(own("octi.example.org", "artifacts.example.org").is_some());
        assert_eq!(own("artifacts.example.org", "octi.example.org"), None);
        assert_eq!(own("", "octi.example.org"), None);
        assert_eq!(
            own("not a host", "octi.example.org").unwrap(),
            "artifacts.host: \"not a host\" is not a host name"
        );
        assert_eq!(
            own(" ", "x").unwrap(),
            "artifacts.host: \" \" is not a host name"
        );
        assert_eq!(own("a.test:443", "a.test").map(|_| ()), Some(()));
        assert_eq!(own("http://a.test:80", "a.test:8080"), None);
        for wrong in [json!(0), json!(false), json!([]), json!({})] {
            assert_eq!(
                artifact_host_refusal(&wrong, "x", "").unwrap(),
                "artifacts.host must be a host name"
            );
        }
        assert_eq!(artifact_host_refusal(&Value::Null, "x", ""), None);
        // An unparsable public URL counts as none (Node logs and goes on).
        assert_eq!(
            artifact_host_refusal(&json!("a.test"), "b.test", "not a url"),
            None
        );
    }
}
