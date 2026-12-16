//! The marketplace's trust in the database: `plugins.*` settings, revocations
//! (revocations.ts), the accepted keys.json (marketplace-keys-file.ts) and
//! what follows a new revocation (revocation-effects.ts).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use octipus_plugins::marketplace::keys as mk;
use octipus_plugins::marketplace::{self as mp, MarketplaceSettings, RevocationRow};
use octipus_plugins::remote::{GuardedFetch, download_https};
use octipus_plugins::service::{HostState, PluginPackageError, Revocation};
use octipus_plugins::signing::sha256_hex;
use octipus_plugins::trust::{SignatureCheck, TrustedPublisher};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};

use crate::plugin_runtime::Service;

pub(crate) type Res<T> = Result<T, PluginPackageError>;
type Persisted = Option<(String, Vec<TrustedPublisher>)>;

const SETTING_KEYS: [&str; 4] = [
    "plugins.marketplace",
    "plugins.registries",
    "plugins.revokedKeys",
    "plugins.trustedPublishers",
];
const MAX_KEYS_FILE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_SIGNATURE_BYTES: u64 = 1024;
pub(crate) const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const KEYS_CACHE: Duration = Duration::from_mins(1);
/// Who the host's own audit rows name (`SYSTEM_USER_ID`).
pub(crate) const SYSTEM_USER_ID: &str = "system";
const ISO: &str = r#"'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'"#;

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `getConfig().plugins`, the parts the marketplace reads.
#[derive(Debug, Clone)]
pub(crate) struct Plugins {
    pub(crate) marketplace: MarketplaceSettings,
    pub(crate) registries: Vec<Value>,
    pub(crate) revoked_keys: Vec<String>,
    pub(crate) trusted: Vec<TrustedPublisher>,
    /// `plugins.marketplace` and `plugins.trustedPublishers` as set, for the cache fingerprint.
    raw: (Value, Value),
}

impl Plugins {
    /// The `plugins.*` rows of the settings table.
    // ponytail: rows only (Node's getConfig() adds no defaults to these keys);
    // read per request, as Node reads getConfig() per call.
    pub(crate) async fn load(db: &PgPool) -> Res<Self> {
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT key, value, value_type FROM settings WHERE key = ANY($1)")
                .bind(&SETTING_KEYS[..])
                .fetch_all(db)
                .await?;
        let map: HashMap<String, Value> = rows
            .into_iter()
            .map(|(k, v, t)| (k, crate::pipeline::settings::deserialize(&v, &t)))
            .collect();
        Ok(Self::from_map(&map))
    }

    pub(crate) fn from_map(m: &HashMap<String, Value>) -> Self {
        let get = |k: &str| m.get(k).cloned().unwrap_or(Value::Null);
        let list = |k: &str| get(k).as_array().cloned().unwrap_or_default();
        Self {
            marketplace: mp::marketplace_settings(m.get("plugins.marketplace")),
            registries: list("plugins.registries"),
            revoked_keys: list("plugins.revokedKeys")
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            trusted: serde_json::from_value(get("plugins.trustedPublishers")).unwrap_or_default(),
            raw: (get("plugins.marketplace"), get("plugins.trustedPublishers")),
        }
    }

    pub(crate) fn roots(&self) -> HashSet<String> {
        self.marketplace.root_ids()
    }

    /// What a cached index read depends on (`trustFingerprint` without the source's own keys).
    pub(crate) fn fingerprint(&self) -> String {
        sha256_hex(
            json!([self.raw.1, self.revoked_keys, self.raw.0])
                .to_string()
                .as_bytes(),
        )
    }
}

/// What a request works with: the database, the settings, the package service.
pub(crate) struct Ctx {
    pub(crate) db: PgPool,
    pub(crate) p: Plugins,
    pub(crate) svc: Arc<Service>,
}

impl Ctx {
    pub(crate) async fn new(svc: Arc<Service>) -> Res<Self> {
        let db = svc.db().clone();
        Ok(Self {
            p: Plugins::load(&db).await?,
            db,
            svc,
        })
    }
}

/// An audit row of the host's (`auditRepository.log`), never failing the caller.
pub(crate) async fn audit(db: &PgPool, user: &str, action: &str, resource: &str, details: Value) {
    if let Err(err) = sqlx::query(
        "INSERT INTO audit_log (user_id, action, resource_type, resource_id, details) VALUES ($1, $2::audit_action, 'plugin_package', $3, $4::jsonb)",
    )
    .bind(user)
    .bind(action)
    .bind(resource)
    .bind(details.to_string())
    .execute(db)
    .await
    {
        tracing::error!(%err, "plugin marketplace: audit row could not be written");
    }
}

/// `notifyAdmins`: a notification for every active admin.
// ponytail: the row only; the live push of Node's notification service
// reaches the admin on their next notifications read.
pub(crate) async fn notify_admins(db: &PgPool, kind: &str, title: &str, body: &str, meta: Value) {
    let title: String = title.chars().take(200).collect();
    let body: String = body.chars().take(2000).collect();
    if let Err(err) = sqlx::query(
        "INSERT INTO notifications (user_id, workspace_id, type, title, body, metadata)
         SELECT id, NULL, $1, $2, $3, $4::jsonb FROM users WHERE is_admin AND is_active",
    )
    .bind(kind)
    .bind(title)
    .bind(body)
    .bind(meta.to_string())
    .execute(db)
    .await
    {
        tracing::warn!(%err, kind, "plugin marketplace: could not notify the admins");
    }
}

// ── Revocations ─────────────────────────────────────────────────────────────

/// A `plugin_revocations` row.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rev {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) key_id: Option<String>,
    pub(crate) reason: String,
    pub(crate) registry_url: String,
    pub(crate) signed_by_key: String,
    pub(crate) index_generated_at: String,
    pub(crate) first_seen_at: String,
    pub(crate) cleared_at: Option<String>,
    pub(crate) cleared_by: Option<String>,
    pub(crate) clear_reason: Option<String>,
}

impl Rev {
    fn row(&self) -> RevocationRow {
        RevocationRow {
            id: self.id.clone(),
            kind: self.kind.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
            key_id: self.key_id.clone(),
            reason: self.reason.clone(),
            signed_by_key: self.signed_by_key.clone(),
            cleared: self.cleared_at.is_some(),
        }
    }

    fn revocation(&self) -> Revocation {
        Revocation {
            reason: self.reason.clone(),
            since: self.first_seen_at.clone(),
        }
    }
}

fn rev_json() -> String {
    let t = |c: &str| format!("to_char({c} AT TIME ZONE 'UTC', {ISO})");
    format!(
        "jsonb_build_object('id', id::text, 'kind', kind, 'name', name, 'version', version, 'keyId', key_id,
           'reason', reason, 'registryUrl', registry_url, 'signedByKey', signed_by_key,
           'indexGeneratedAt', {}, 'firstSeenAt', {}, 'clearedAt', {}, 'clearedBy', cleared_by::text,
           'clearReason', clear_reason)::text",
        t("index_generated_at"),
        t("first_seen_at"),
        t("cleared_at")
    )
}

async fn revs(db: &PgPool, filter: &str, binds: &[&str]) -> Res<Vec<Rev>> {
    let sql = format!("SELECT {} FROM plugin_revocations {filter}", rev_json());
    let mut q = sqlx::query_scalar::<_, String>(AssertSqlSafe(sql));
    for b in binds {
        q = q.bind(*b);
    }
    let rows = q.fetch_all(db).await?;
    rows.iter()
        .map(|r| {
            serde_json::from_str(r).map_err(|e| PluginPackageError::new("internal", e.to_string()))
        })
        .collect()
}

async fn key_rows(db: &PgPool) -> Res<Vec<Rev>> {
    revs(db, "WHERE kind = 'key' AND cleared_at IS NULL", &[]).await
}

fn rows_of(revs: &[Rev]) -> Vec<RevocationRow> {
    revs.iter().map(Rev::row).collect()
}

/// `revokedKeyIds`: the key revocations in force.
pub(crate) async fn revoked_key_ids(db: &PgPool, p: &Plugins) -> Res<Vec<String>> {
    let rows = rows_of(&key_rows(db).await?);
    let roots = p.roots();
    Ok(rows
        .iter()
        .filter(|r| mp::state_of(r, &HashSet::new(), &rows, &p.revoked_keys, &roots).1)
        .filter_map(|r| r.key_id.clone())
        .collect())
}

/// `revokedNow`: `plugins.revokedKeys` and the marketplace's key revocations in force.
pub(crate) async fn revoked_now(db: &PgPool, p: &Plugins) -> Res<Vec<String>> {
    let mut out = p.revoked_keys.clone();
    out.extend(revoked_key_ids(db, p).await?);
    Ok(mp_dedup(out))
}

fn mp_dedup(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|k| seen.insert(k.clone()))
        .collect()
}

/// `revokedSigners` of the uncleared key rows.
fn signers(keys: &[RevocationRow], p: &Plugins) -> HashSet<String> {
    mp::revoked_signers(keys, &p.revoked_keys, &p.roots())
}

/// `packageRevocation`.
pub(crate) async fn package_revocation(
    db: &PgPool,
    p: &Plugins,
    name: &str,
    version: &str,
) -> Res<Option<Rev>> {
    let found = revs(
        db,
        "WHERE kind = 'package' AND name = $1 AND version = $2 AND cleared_at IS NULL LIMIT 1",
        &[name, version],
    )
    .await?;
    let Some(rev) = found.into_iter().next() else {
        return Ok(None);
    };
    let keys = rows_of(&key_rows(db).await?);
    let enforced = mp::state_of(
        &rev.row(),
        &signers(&keys, p),
        &[],
        &p.revoked_keys,
        &p.roots(),
    )
    .1;
    Ok(enforced.then_some(rev))
}

/// `keyRevocation`.
pub(crate) async fn key_revocation(db: &PgPool, p: &Plugins, key_id: &str) -> Res<Option<Rev>> {
    let revs = key_rows(db).await?;
    let rows = rows_of(&revs);
    let Some(i) = rows
        .iter()
        .position(|r| r.key_id.as_deref() == Some(key_id))
    else {
        return Ok(None);
    };
    let enforced = mp::state_of(
        &rows[i],
        &HashSet::new(),
        &rows,
        &p.revoked_keys,
        &p.roots(),
    )
    .1;
    Ok(enforced.then(|| revs[i].clone()))
}

/// `activeRevocations`.
pub(crate) async fn active_revocations(db: &PgPool, p: &Plugins) -> Res<Vec<Rev>> {
    let revs = revs(db, "WHERE cleared_at IS NULL", &[]).await?;
    let rows = rows_of(&revs);
    let s = signers(&rows, p);
    let roots = p.roots();
    Ok(revs
        .into_iter()
        .zip(&rows)
        .filter(|(_, r)| mp::state_of(r, &s, &rows, &p.revoked_keys, &roots).1)
        .map(|(v, _)| v)
        .collect())
}

/// `revokedVersions`: `name@version` → reason, of the package revocations in force.
pub(crate) async fn revoked_versions(db: &PgPool, p: &Plugins) -> Res<HashMap<String, String>> {
    Ok(active_revocations(db, p)
        .await?
        .into_iter()
        .filter(|r| r.kind == "package")
        .filter_map(|r| {
            let reason = if r.reason.is_empty() {
                "revoked".to_owned()
            } else {
                r.reason
            };
            Some((format!("{}@{}", r.name?, r.version?), reason))
        })
        .collect())
}

/// `GET /revocations`: every revocation, newest first, with its state.
pub(crate) async fn list_revocations(db: &PgPool, p: &Plugins) -> Res<Vec<Value>> {
    let revs = revs(db, "ORDER BY first_seen_at DESC", &[]).await?;
    let all = rows_of(&revs);
    let open: Vec<RevocationRow> = all.iter().filter(|r| !r.cleared).cloned().collect();
    let s = signers(&open, p);
    let roots = p.roots();
    Ok(revs
        .iter()
        .zip(&all)
        .map(|(r, row)| {
            let (signer_revoked, enforced) = mp::state_of(row, &s, &open, &p.revoked_keys, &roots);
            json!({
                "id": r.id, "kind": r.kind, "name": r.name, "version": r.version, "keyId": r.key_id,
                "reason": r.reason, "registryUrl": r.registry_url, "signedByKey": r.signed_by_key,
                "indexGeneratedAt": r.index_generated_at, "firstSeenAt": r.first_seen_at,
                "clearedAt": r.cleared_at, "clearedBy": r.cleared_by, "clearReason": r.clear_reason,
                "scope": "marketplace", "enforced": enforced, "signerRevoked": signer_revoked,
            })
        })
        .collect())
}

/// What `clearRevocation` did.
pub(crate) enum Cleared {
    /// No such revocation in force.
    Gone,
    /// `RevocationClearError`: a root key's revocation.
    Refused(String),
    Done(Box<Rev>),
}

/// `clearRevocation` (audited).
pub(crate) async fn clear_revocation(
    ctx: &Ctx,
    id: &str,
    actor: &str,
    reason: &str,
) -> Res<Cleared> {
    let current = revs(
        &ctx.db,
        "WHERE id::text = $1 AND cleared_at IS NULL LIMIT 1",
        &[id],
    )
    .await?;
    let Some(current) = current.into_iter().next() else {
        return Ok(Cleared::Gone);
    };
    if current.kind == "key"
        && let Some(k) = &current.key_id
        && ctx.p.roots().contains(k)
    {
        return Ok(Cleared::Refused(format!(
            "{k} is a root key of the marketplace; its revocation cannot be cleared"
        )));
    }
    let reason: String = reason.chars().take(500).collect();
    let row: Option<String> = sqlx::query_scalar(AssertSqlSafe(format!(
        "UPDATE plugin_revocations SET cleared_at = now(), cleared_by = $2::uuid, clear_reason = $3
         WHERE id::text = $1 AND cleared_at IS NULL RETURNING {}",
        rev_json()
    )))
    .bind(id)
    .bind(actor)
    .bind(&reason)
    .fetch_optional(&ctx.db)
    .await?;
    let Some(row) = row else {
        return Ok(Cleared::Gone);
    };
    let row: Rev = serde_json::from_str(&row)
        .map_err(|e| PluginPackageError::new("internal", e.to_string()))?;
    ctx.svc.host().sync().await;
    let resource = row
        .name
        .clone()
        .or_else(|| row.key_id.clone())
        .unwrap_or_else(|| row.id.clone());
    audit(&ctx.db, actor, "settings_changed", &resource, json!({
        "op": "revocation_cleared", "id": row.id, "kind": row.kind, "name": row.name, "version": row.version,
        "keyId": row.key_id, "revokedFor": row.reason, "reason": row.clear_reason,
    }))
    .await;
    Ok(Cleared::Done(Box::new(row)))
}

/// A revocation an index or keys.json lists (`RevocationInput`).
pub(crate) enum RevocationInput {
    Package {
        name: String,
        version: String,
        reason: String,
    },
    Key {
        key_id: String,
        reason: String,
    },
}

/// Where a revocation was learnt (`RevocationSource`).
pub(crate) struct RevSource<'a> {
    pub(crate) registry_url: &'a str,
    pub(crate) signed_by_key: &'a str,
    /// ms since the epoch.
    pub(crate) generated_at: i64,
}

/// `recordRevocations`: store what is new, re-assert lapsed ones signed by a
/// key revoked since; the rows added or re-asserted.
#[allow(clippy::too_many_lines)] // Node's steps, in Node's order
pub(crate) async fn record_revocations(
    db: &PgPool,
    p: &Plugins,
    items: &[RevocationInput],
    src: &RevSource<'_>,
) -> Res<Vec<Rev>> {
    let insert = format!(
        "INSERT INTO plugin_revocations (kind, name, version, key_id, reason, registry_url, signed_by_key, index_generated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, to_timestamp($8::float8 / 1000)) ON CONFLICT DO NOTHING RETURNING {}",
        rev_json()
    );
    let mut seen = HashSet::new();
    let mut keys = Vec::new();
    let mut packages = Vec::new();
    for item in items {
        match item {
            RevocationInput::Key { key_id, reason } if seen.insert(format!("k\n{key_id}")) => {
                keys.push((key_id.as_str(), reason.as_str()));
            }
            RevocationInput::Package {
                name,
                version,
                reason,
            } if seen.insert(format!("p\n{name}\n{version}")) => {
                packages.push((name.as_str(), version.as_str(), reason.as_str()));
            }
            _ => {}
        }
    }
    let mut added: Vec<String> = Vec::new();
    #[allow(clippy::cast_precision_loss)] // ms timestamps are far below 2^53
    let at = src.generated_at as f64;
    // ponytail: one INSERT per revocation; batch if an index lists thousands.
    let rows = keys
        .iter()
        .map(|(k, r)| ("key", None, None, Some(*k), *r))
        .chain(
            packages
                .iter()
                .map(|(n, v, r)| ("package", Some(*n), Some(*v), None, *r)),
        );
    for (kind, name, version, key, reason) in rows {
        let reason: String = reason.chars().take(500).collect();
        if let Some(r) = sqlx::query_scalar::<_, String>(AssertSqlSafe(insert.clone()))
            .bind(kind)
            .bind(name)
            .bind(version)
            .bind(key)
            .bind(reason)
            .bind(src.registry_url)
            .bind(src.signed_by_key)
            .bind(at)
            .fetch_optional(db)
            .await?
        {
            added.push(r);
        }
    }
    let reassert = |filter: &str| {
        format!(
            "UPDATE plugin_revocations SET signed_by_key = $1, registry_url = $2, index_generated_at = to_timestamp($3::float8 / 1000)
             WHERE cleared_at IS NULL AND {filter} RETURNING {}",
            rev_json()
        )
    };
    if !keys.is_empty() {
        let current = rows_of(&key_rows(db).await?);
        let any: HashSet<String> = p
            .revoked_keys
            .iter()
            .cloned()
            .chain(current.iter().filter_map(|r| r.key_id.clone()))
            .collect();
        let roots = p.roots();
        let listed: HashSet<&str> = keys.iter().map(|k| k.0).collect();
        let lapsed: Vec<String> = current
            .iter()
            .filter(|r| {
                r.key_id.as_deref().is_some_and(|k| listed.contains(k))
                    && r.signed_by_key != src.signed_by_key
                    && mp::key_signer_revoked(r, &any, &roots)
            })
            .map(|r| r.id.clone())
            .collect();
        if !lapsed.is_empty() {
            added.extend(
                sqlx::query_scalar::<_, String>(AssertSqlSafe(reassert(
                    "kind = 'key' AND id::text = ANY($4)",
                )))
                .bind(src.signed_by_key)
                .bind(src.registry_url)
                .bind(at)
                .bind(&lapsed)
                .fetch_all(db)
                .await?,
            );
        }
    }
    if !packages.is_empty() {
        let keys_now = rows_of(&key_rows(db).await?);
        let others: Vec<String> = signers(&keys_now, p)
            .into_iter()
            .filter(|k| k != src.signed_by_key)
            .collect();
        if !others.is_empty() {
            let names: Vec<&str> = packages.iter().map(|p| p.0).collect();
            let versions: Vec<&str> = packages.iter().map(|p| p.1).collect();
            added.extend(
                sqlx::query_scalar::<_, String>(AssertSqlSafe(reassert(
                    "kind = 'package' AND signed_by_key = ANY($4)
                     AND (name, version) IN (SELECT * FROM unnest($5::text[], $6::text[]))",
                )))
                .bind(src.signed_by_key)
                .bind(src.registry_url)
                .bind(at)
                .bind(&others)
                .bind(&names)
                .bind(&versions)
                .fetch_all(db)
                .await?,
            );
        }
    }
    let mut out = Vec::new();
    let mut ids = HashSet::new();
    for r in added {
        let r: Rev = serde_json::from_str(&r)
            .map_err(|e| PluginPackageError::new("internal", e.to_string()))?;
        // A fresh row re-asserted in the same call is reported once.
        if ids.insert(r.id.clone()) {
            out.push(r);
        }
    }
    Ok(out)
}

// ── What a new revocation does (revocation-effects.ts) ──────────────────────

const NOTIFY_LIST_MAX: usize = 10;

/// Revocations applied by this front (`appliedHere`).
static APPLIED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

/// `affectedBy`: the marketplace installs each revocation hits, `(name, version, enabled)`.
async fn affected_by(ctx: &Ctx, revs: &[Rev]) -> Res<Vec<Vec<(String, String, bool)>>> {
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT name, version, enabled FROM plugin_packages WHERE origin->>'source' = 'marketplace'",
    )
    .fetch_all(&ctx.db)
    .await?;
    let mut key_of = HashMap::new();
    if revs.iter().any(|r| r.kind == "key") {
        for (name, ..) in &rows {
            let key = octipus_plugins::trust::signature_on_disk(&ctx.svc.package_dir(name))
                .ok()
                .flatten()
                .map(|(f, _)| f.key_id);
            key_of.insert(name.clone(), key);
        }
    }
    Ok(revs
        .iter()
        .map(|r| {
            rows.iter()
                .filter(|(name, version, _)| {
                    if r.kind == "package" {
                        r.name.as_ref() == Some(name) && r.version.as_ref() == Some(version)
                    } else {
                        key_of
                            .get(name)
                            .is_some_and(|k| k.is_some() && k == &r.key_id)
                    }
                })
                .cloned()
                .collect()
        })
        .collect())
}

/// `applyNewRevocations`: audit and stop what they hit here, tell the admins.
// ponytail: stopping is the registry's re-check on sync (it refuses a revoked
// package); revoking the package's host tokens is P3r-c's (N1 item).
pub(crate) async fn apply_new_revocations(ctx: &Ctx, added: &[Rev]) -> Res<()> {
    if added.is_empty() {
        return Ok(());
    }
    super::index::clear_registry_cache();
    lock(&APPLIED).extend(added.iter().map(|r| r.id.clone()));
    let affected = affected_by(ctx, added).await?;
    for (r, rows) in added.iter().zip(&affected) {
        for (name, version, enabled) in rows {
            audit(
                &ctx.db,
                SYSTEM_USER_ID,
                "settings_changed",
                name,
                json!({
                    "op": "revoked_online", "version": version, "kind": r.kind, "keyId": r.key_id,
                    "reason": r.reason, "enabled": enabled, "signedByKey": r.signed_by_key,
                }),
            )
            .await;
        }
    }
    let what = |r: &Rev| {
        if r.kind == "package" {
            format!(
                "{} {}",
                r.name.as_deref().unwrap_or(""),
                r.version.as_deref().unwrap_or("")
            )
        } else {
            format!("the signing key {}", r.key_id.as_deref().unwrap_or(""))
        }
    };
    let mut names: Vec<String> = Vec::new();
    for (n, v, _) in affected.iter().flatten() {
        let s = format!("{n} {v}");
        if !names.contains(&s) {
            names.push(s);
        }
    }
    let listed: Vec<String> = added
        .iter()
        .take(NOTIFY_LIST_MAX)
        .map(|r| {
            if r.reason.is_empty() {
                what(r)
            } else {
                format!("{} ({})", what(r), r.reason)
            }
        })
        .collect();
    let more = if added.len() > NOTIFY_LIST_MAX {
        format!(", and {} more", added.len() - NOTIFY_LIST_MAX)
    } else {
        String::new()
    };
    let title = if added.len() == 1 {
        format!("Plugin revoked: {}", what(&added[0]))
    } else {
        format!("Plugin marketplace: {} revocations", added.len())
    };
    let tail = if names.is_empty() {
        "Nothing installed here is affected.".to_owned()
    } else {
        format!(
            "Installed here: {}. They do not start any more.",
            names.join(", ")
        )
    };
    let mut meta = json!({
        "count": added.len(), "affected": names,
        "revocations": added.iter().take(NOTIFY_LIST_MAX).map(|r| json!({ "kind": r.kind, "name": r.name, "version": r.version, "keyId": r.key_id })).collect::<Vec<_>>(),
    });
    if let ([r], Some(m)) = (added, meta.as_object_mut()) {
        m.insert("kind".into(), r.kind.clone().into());
        m.insert("name".into(), json!(r.name));
        m.insert("version".into(), json!(r.version));
        m.insert("keyId".into(), json!(r.key_id));
    }
    notify_admins(
        &ctx.db,
        "plugin_revoked",
        &title,
        &format!(
            "The Octipus marketplace revoked {}{more}. {tail}",
            listed.join("; ")
        ),
        meta,
    )
    .await;
    ctx.svc.host().sync().await;
    Ok(())
}

/// `catchUpRevocations`: apply here what another instance stored.
pub(crate) async fn catch_up_revocations(ctx: &Ctx) -> Res<usize> {
    let enforced = active_revocations(&ctx.db, &ctx.p).await?;
    let pending: Vec<Rev> = {
        let mut applied = lock(&APPLIED);
        let ids: HashSet<&str> = enforced.iter().map(|r| r.id.as_str()).collect();
        applied.retain(|id| ids.contains(id.as_str()));
        let pending: Vec<Rev> = enforced
            .iter()
            .filter(|r| !applied.contains(&r.id))
            .cloned()
            .collect();
        applied.extend(pending.iter().map(|r| r.id.clone()));
        pending
    };
    if pending.is_empty() {
        return Ok(0);
    }
    if affected_by(ctx, &pending)
        .await?
        .iter()
        .any(|a| !a.is_empty())
    {
        super::index::clear_registry_cache();
        tracing::info!(
            count = pending.len(),
            "plugin marketplace: revocations stored by another instance applied here"
        );
        ctx.svc.host().sync().await;
    }
    Ok(pending.len())
}

// ── keys.json (marketplace-keys-file.ts) ────────────────────────────────────

/// `MarketplaceSigningKeys`.
#[derive(Debug, Clone)]
pub(crate) struct SigningKeys {
    pub(crate) publishers: Vec<TrustedPublisher>,
}

type KeysCache = Option<(Instant, String, Result<SigningKeys, String>)>;
static KEYS: LazyLock<Mutex<KeysCache>> = LazyLock::new(Mutex::default);
static PERSISTED: LazyLock<Mutex<Persisted>> = LazyLock::new(Mutex::default);

/// `clearKeysCache`.
pub(crate) fn clear_keys_cache() {
    *lock(&KEYS) = None;
    *lock(&PERSISTED) = None;
}

/// `verifyKeysFile`: the keys file, and the root that signed it.
fn verify_keys_file(
    roots: &[mp::RootKey],
    bytes: &[u8],
    signature: Option<&str>,
    revoked: &[String],
) -> Result<(mk::KeysFile, String), String> {
    let check = mk::verify_marketplace_keys(bytes, signature, &mk::root_publishers(roots), revoked);
    let SignatureCheck::Valid { key_id, .. } = check else {
        return Err(mk::keys_shortfall(&check));
    };
    let ids = roots.iter().map(|r| r.key_id.clone()).collect();
    Ok((mk::parse_keys_file(bytes, &ids)?, key_id))
}

/// `marketplaceSigningKeys`: keys.json fetched, verified and accepted (cached 60 s).
pub(crate) async fn signing_keys(ctx: &Ctx) -> Res<Result<SigningKeys, String>> {
    let MarketplaceSettings::Ready {
        url,
        keys_url,
        roots,
        ..
    } = &ctx.p.marketplace
    else {
        return Ok(Err("The Octipus marketplace is not configured".into()));
    };
    let key = json!([
        url,
        roots.iter().map(|r| &r.key_id).collect::<Vec<_>>(),
        ctx.p.revoked_keys
    ])
    .to_string();
    if let Some((at, k, result)) = &*lock(&KEYS)
        && *k == key
        && at.elapsed() < KEYS_CACHE
    {
        return Ok(result.clone());
    }
    let result = match fetch_and_accept(ctx, url, keys_url, roots).await? {
        Ok(keys) => Ok(keys),
        Err(why) => {
            tracing::warn!(err = %why, "plugin marketplace: keys.json refused or unreachable; the marketplace is unavailable");
            Err(format!("The marketplace keys could not be verified: {why}"))
        }
    };
    *lock(&KEYS) = Some((Instant::now(), key, result.clone()));
    Ok(result)
}

macro_rules! refuse {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(why) => return Ok(Err(why)),
        }
    };
}

async fn fetch_and_accept(
    ctx: &Ctx,
    url: &str,
    keys_url: &str,
    roots: &[mp::RootKey],
) -> Res<Result<SigningKeys, String>> {
    let bytes = refuse!(
        download_https(
            &GuardedFetch,
            keys_url,
            MAX_KEYS_FILE_BYTES,
            FETCH_TIMEOUT,
            true
        )
        .await
    );
    let sig_url = format!("{keys_url}.sig");
    let signature = match download_https(
        &GuardedFetch,
        &sig_url,
        MAX_SIGNATURE_BYTES,
        FETCH_TIMEOUT,
        true,
    )
    .await
    {
        Ok(b) => Some(String::from_utf8_lossy(&b).into_owned()),
        Err(e) if is_404(&e) => None,
        Err(e) => return Ok(Err(e)),
    };
    let revoked = revoked_now(&ctx.db, &ctx.p).await?;
    let (file, signed_by) = refuse!(verify_keys_file(
        roots,
        &bytes,
        signature.as_deref(),
        &revoked
    ));
    if let Some(expired) = mk::keys_file_expired(&file, chrono::Utc::now().timestamp_millis()) {
        return Ok(Err(expired));
    }
    let file_revoked: Vec<String> = file.revoked_keys.iter().map(|k| k.0.clone()).collect();
    if let Some(problem) = mp::root_revocation_problem(&signed_by, roots, &file_revoked) {
        audit(&ctx.db, SYSTEM_USER_ID, "permission_denied", "marketplace", json!({
            "op": "marketplace_keys_refused", "signer": signed_by, "problem": problem, "version": file.version,
        }))
        .await;
        return Ok(Err(problem));
    }
    let mut distrusted = revoked.clone();
    distrusted.extend(file_revoked);
    let endorsed: HashSet<String> = refuse!(
        accept_version(
            &ctx.db,
            url,
            &file,
            &bytes,
            signature.as_deref().unwrap_or(""),
            &signed_by,
            &distrusted
        )
        .await?
    )
    .into_iter()
    .collect();
    let root_ids: HashSet<String> = roots.iter().map(|r| r.key_id.clone()).collect();
    let ignored: Vec<&str> = file
        .revoked_keys
        .iter()
        .filter(|k| !endorsed.contains(&k.0) && !root_ids.contains(&k.0))
        .map(|k| k.0.as_str())
        .take(20)
        .collect();
    if !ignored.is_empty() {
        tracing::warn!(
            ?ignored,
            version = file.version,
            "plugin marketplace: keys.json revokes keys it never endorsed; those revocations are ignored"
        );
    }
    let items: Vec<RevocationInput> = file
        .revoked_keys
        .iter()
        .filter(|k| endorsed.contains(&k.0) || root_ids.contains(&k.0))
        .map(|(k, r)| RevocationInput::Key {
            key_id: k.clone(),
            reason: r.clone(),
        })
        .collect();
    let src = RevSource {
        registry_url: keys_url,
        signed_by_key: &signed_by,
        generated_at: file.generated_at,
    };
    let added = record_revocations(&ctx.db, &ctx.p, &items, &src).await?;
    if !added.is_empty() {
        *lock(&KEYS) = None;
        apply_new_revocations(ctx, &added).await?;
    }
    let revoked = revoked_now(&ctx.db, &ctx.p).await?;
    Ok(Ok(SigningKeys {
        publishers: mk::signing_publishers(&file, &revoked),
    }))
}

pub(crate) fn is_404(err: &str) -> bool {
    err.split("answered HTTP 404")
        .nth(1)
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

/// `acceptVersion`: store keys.json unless an older or different same version;
/// every signing key any accepted keys.json listed.
pub(super) async fn accept_version(
    db: &PgPool,
    url: &str,
    file: &mk::KeysFile,
    bytes: &[u8],
    signature: &str,
    signed_by: &str,
    distrusted: &[String],
) -> Res<Result<Vec<String>, String>> {
    let sha = format!("sha256:{}", sha256_hex(bytes));
    let listed: Vec<&str> = file.signing_keys.iter().map(|k| k.0.as_str()).collect();
    #[allow(clippy::cast_precision_loss)]
    let generated = file.generated_at as f64;
    let accepted: Option<String> = sqlx::query_scalar(
        "INSERT INTO plugin_marketplace_keys AS t (registry_url, version, generated_at, body, signature, sha256, signed_by_root, endorsed_key_ids)
         VALUES ($1, $2, to_timestamp($3::float8 / 1000), $4, $5, $6, $7, $8::jsonb)
         ON CONFLICT (registry_url) DO UPDATE SET version = EXCLUDED.version, generated_at = EXCLUDED.generated_at,
           body = EXCLUDED.body, signature = EXCLUDED.signature, sha256 = EXCLUDED.sha256,
           signed_by_root = EXCLUDED.signed_by_root, accepted_at = now(),
           endorsed_key_ids = (SELECT COALESCE(jsonb_agg(DISTINCT v), '[]'::jsonb) FROM jsonb_array_elements_text(t.endorsed_key_ids || $8::jsonb) v)
         WHERE t.version < EXCLUDED.version OR (t.version = EXCLUDED.version AND t.sha256 = EXCLUDED.sha256)
           OR t.signed_by_root = ANY($9)
         RETURNING endorsed_key_ids::text",
    )
    .bind(url)
    .bind(i32::try_from(file.version).unwrap_or(i32::MAX))
    .bind(generated)
    .bind(String::from_utf8_lossy(bytes).into_owned())
    .bind(signature)
    .bind(&sha)
    .bind(signed_by)
    .bind(json!(listed).to_string())
    .bind(distrusted)
    .fetch_optional(db)
    .await?;
    if let Some(v) = accepted {
        return Ok(Ok(serde_json::from_str(&v).unwrap_or_default()));
    }
    let last: Option<i32> =
        sqlx::query_scalar("SELECT version FROM plugin_marketplace_keys WHERE registry_url = $1")
            .bind(url)
            .fetch_optional(db)
            .await?;
    let v = file.version;
    Ok(Err(if last.map(i64::from) == Some(v) {
        format!(
            "keys.json version {v} has other content than the version {v} accepted before; refused"
        )
    } else {
        format!(
            "keys.json version {v} is not newer than the last one accepted ({}); an older keys file is never accepted again",
            last.map_or_else(|| "?".to_owned(), |l| l.to_string())
        )
    }))
}

/// `persistedSigningPublishers`: the stored keys.json, re-verified against the roots.
pub(crate) async fn persisted_publishers(db: &PgPool, p: &Plugins) -> Res<Vec<TrustedPublisher>> {
    let MarketplaceSettings::Ready { url, roots, .. } = &p.marketplace else {
        return Ok(Vec::new());
    };
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT body, signature, sha256 FROM plugin_marketplace_keys WHERE registry_url = $1",
    )
    .bind(url)
    .fetch_optional(db)
    .await?;
    let Some((body, signature, sha)) = row else {
        return Ok(Vec::new());
    };
    let revoked = revoked_now(db, p).await?;
    let key = json!([
        sha,
        revoked,
        roots.iter().map(|r| &r.key_id).collect::<Vec<_>>()
    ])
    .to_string();
    if let Some((k, publishers)) = &*lock(&PERSISTED)
        && *k == key
    {
        return Ok(publishers.clone());
    }
    match verify_keys_file(roots, body.as_bytes(), Some(&signature), &revoked) {
        Ok((file, _)) => {
            let publishers = mk::signing_publishers(&file, &revoked);
            *lock(&PERSISTED) = Some((key, publishers.clone()));
            Ok(publishers)
        }
        Err(why) => {
            tracing::warn!(err = %why, "plugin marketplace: the stored keys.json no longer verifies; its keys trust nothing");
            Ok(Vec::new())
        }
    }
}

// ── The package service's view ──────────────────────────────────────────────

/// The marketplace's trust as the package service sees it: signing keys
/// accepted from keys.json, revocations in force. Contribution last runs stay
/// the default (no run history until contributions bind: N1 item).
pub(crate) struct Trust {
    db: PgPool,
}

impl Trust {
    pub(crate) const fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl HostState for Trust {
    async fn package_revocation(&self, name: &str, version: &str) -> Res<Option<Revocation>> {
        let p = Plugins::load(&self.db).await?;
        Ok(package_revocation(&self.db, &p, name, version)
            .await?
            .map(|r| r.revocation()))
    }

    async fn key_revocation(&self, key_id: &str) -> Res<Option<Revocation>> {
        let p = Plugins::load(&self.db).await?;
        Ok(key_revocation(&self.db, &p, key_id)
            .await?
            .map(|r| r.revocation()))
    }

    async fn revoked_key_ids(&self) -> Res<Vec<String>> {
        let p = Plugins::load(&self.db).await?;
        revoked_key_ids(&self.db, &p).await
    }

    async fn marketplace_publishers(&self) -> Res<Vec<TrustedPublisher>> {
        let p = Plugins::load(&self.db).await?;
        persisted_publishers(&self.db, &p).await
    }
}
